use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows::core::{BOOL, GUID, Interface, PCWSTR};

use media::bitstream::{Codec, Parser};
use protocol::{Quality, SourceChoice, WindowTarget};

use crate::buffer::{Packet, ReplayBuffer, VideoFormat};
use crate::com::ComThread;
use crate::target::{self, AppWindow};
use crate::util::{HNS_PER_SEC, log, now_hns};

const NVIDIA_VENDOR_ID: u32 = 0x10de;
/// NV12 surfaces cycled through the encoder; must exceed the encoder's in-flight depth.
const SURFACE_COUNT: usize = 8;
const KEYFRAME_INTERVAL_SECONDS: u32 = 1;
const TARGET_CHECK_INTERVAL: i64 = HNS_PER_SEC;

pub struct VideoSettings {
    pub monitor: u32,
    pub codec: Codec,
    pub quality: Quality,
    /// Recorded automatically while running; a game's own quality replaces `quality` while it is.
    pub games: Vec<WindowTarget>,
    /// Shared with the engine so overrides apply without restarting the pipeline.
    pub choice: Arc<Mutex<SourceChoice>>,
}

/// What is being recorded right now, for status display.
#[derive(Clone, Default)]
pub struct Live {
    pub source: String,
    /// Name of the recorded game or app; `None` while recording the monitor.
    pub game: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

pub fn spawn(
    settings: VideoSettings,
    buffer: Arc<Mutex<ReplayBuffer>>,
    live: Arc<Mutex<Live>>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
) -> Result<JoinHandle<()>> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let handle = thread::Builder::new().name("video".into()).spawn(move || {
        let _com = match ComThread::mta() {
            Ok(com) => com,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let mut pipeline = match VideoPipeline::new(settings, buffer, live) {
            Ok(p) => {
                let _ = ready_tx.send(Ok(()));
                p
            }
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        if let Err(e) = pipeline.run(&stop) {
            let message = format!("video pipeline stopped: {e:#}");
            log(&message);
            *error.lock().unwrap() = Some(message);
        }
    })?;
    ready_rx
        .recv()
        .context("video thread exited during startup")??;
    Ok(handle)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Monitor,
    Window(HWND),
}

/// What [`VideoPipeline::choose_source`] decided should be recorded.
enum Wanted {
    Current,
    Monitor,
    Window(AppWindow),
}

struct VideoPipeline {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    monitor: HMONITOR,
    monitor_label: String,
    monitor_width: u32,
    monitor_height: u32,
    games: Vec<WindowTarget>,
    choice: Arc<Mutex<SourceChoice>>,
    /// The choice `source` was last picked for; a different one triggers an immediate re-pick.
    applied_choice: SourceChoice,
    base_quality: Quality,
    quality: Quality,
    source: Source,
    /// Executable of the recorded window while `source` is a window.
    source_executable: String,
    live: Arc<Mutex<Live>>,
    /// A window whose capture failed (e.g. an elevated game); not retried until it closes.
    failed_window: Option<HWND>,
    next_target_check: i64,
    capture: Capture,
    converter: Converter,
    /// `None` only while being replaced: NVENC refuses a second encoder while one is alive.
    encoder: Option<Encoder>,
    codec: Codec,
    parser: Parser,
    buffer: Arc<Mutex<ReplayBuffer>>,
    width: u32,
    height: u32,
    fps: u32,
}

impl VideoPipeline {
    fn new(
        settings: VideoSettings,
        buffer: Arc<Mutex<ReplayBuffer>>,
        live: Arc<Mutex<Live>>,
    ) -> Result<Self> {
        let quality = settings.quality;
        let (device, context) = create_device()?;
        let dxgi: IDXGIDevice = device.cast()?;
        let winrt_device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;

        let monitors = monitors();
        let index = (settings.monitor as usize).min(monitors.len().saturating_sub(1));
        let monitor = *monitors
            .get(index)
            .ok_or_else(|| anyhow!("no monitors found"))?;
        let monitor_label = format!("Monitor {}", index + 1);

        // The encoded size follows the monitor, so switching to a game window only changes what is
        // scaled into the frame. The encoder restarts only when the game has its own quality.
        let capture = Capture::start(&winrt_device, monitor_item(monitor)?, quality.fps)?;
        let (monitor_width, monitor_height) = (capture.width, capture.height);
        let (converter, encoder, width, height) = build_encoder(
            &device,
            &context,
            settings.codec,
            monitor_width,
            monitor_height,
            quality,
        )?;
        let pipeline = Self {
            device,
            context,
            winrt_device,
            monitor,
            monitor_label: monitor_label.clone(),
            monitor_width,
            monitor_height,
            games: settings.games,
            choice: settings.choice,
            applied_choice: SourceChoice::Auto,
            base_quality: quality,
            quality,
            source: Source::Monitor,
            source_executable: String::new(),
            live,
            failed_window: None,
            next_target_check: 0,
            capture,
            converter,
            encoder: Some(encoder),
            codec: settings.codec,
            parser: Parser::default(),
            buffer,
            width,
            height,
            fps: quality.fps,
        };
        pipeline.publish(monitor_label, None);
        Ok(pipeline)
    }

    fn publish(&self, source: String, game: Option<String>) {
        *self.live.lock().unwrap() = Live {
            source,
            game,
            width: self.width,
            height: self.height,
            fps: self.fps,
        };
    }

    /// Restarts the encoder with different settings; the replay buffer starts over because frames
    /// of different sizes or rates can't share one clip.
    fn apply_quality(&mut self, quality: Quality) -> Result<()> {
        self.encoder = None;
        let (converter, encoder, width, height) = build_encoder(
            &self.device,
            &self.context,
            self.codec,
            self.monitor_width,
            self.monitor_height,
            quality,
        )?;
        self.converter = converter;
        self.encoder = Some(encoder);
        self.parser = Parser::default();
        (self.width, self.height, self.fps, self.quality) = (width, height, quality.fps, quality);
        self.buffer.lock().unwrap().restart_video();
        Ok(())
    }

    fn run(&mut self, stop: &AtomicBool) -> Result<()> {
        let timer = Timer::new()?;
        let mut next = now_hns();
        let mut slot = 0;

        // Frames are submitted on a fixed clock (repeating the last capture when the screen is
        // static), so the stream is constant frame rate and keyframes stay one second apart.
        while !stop.load(Ordering::Relaxed) {
            self.drain_events()?;
            let now = now_hns();
            let choice_changed = *self.choice.lock().unwrap() != self.applied_choice;
            if now >= self.next_target_check || choice_changed {
                self.next_target_check = now + TARGET_CHECK_INTERVAL;
                self.follow_target()?;
            }
            let interval = HNS_PER_SEC / self.fps as i64;
            if now >= next {
                if self.encoder.as_ref().is_some_and(|e| e.credits > 0)
                    && self.submit(next, slot)?
                {
                    slot = (slot + 1) % SURFACE_COUNT;
                }
                next += interval;
                if now - next > 4 * interval {
                    next = now + interval;
                }
            }
            timer.wait_until(next)?;
        }
        Ok(())
    }

    /// Records the chosen game or app's window while it exists, and the monitor otherwise.
    fn follow_target(&mut self) -> Result<()> {
        let choice = self.choice.lock().unwrap().clone();
        if self
            .failed_window
            .is_some_and(|hwnd| !unsafe { IsWindow(Some(hwnd)) }.as_bool())
        {
            self.failed_window = None;
        }

        let (source, label, game, item) = match self.choose_source(&choice) {
            Wanted::Current => {
                self.applied_choice = choice;
                return Ok(());
            }
            Wanted::Monitor => (
                Source::Monitor,
                self.monitor_label.clone(),
                None,
                monitor_item(self.monitor),
            ),
            Wanted::Window(window) => match window_item(window.hwnd) {
                Ok(item) => {
                    let game = self.game_name(&choice, &window);
                    (
                        Source::Window(window.hwnd),
                        window.executable,
                        Some(game),
                        Ok(item),
                    )
                }
                Err(e) => {
                    // Keep recording what we have; the next check picks something else.
                    log(&format!(
                        "video: cannot capture {}: {e:#}",
                        window.executable
                    ));
                    self.failed_window = Some(window.hwnd);
                    return Ok(());
                }
            },
        };
        self.applied_choice = choice;
        if source == self.source {
            return Ok(());
        }

        let quality = match source {
            Source::Window(_) => self
                .listed(&label)
                .and_then(|game| game.quality)
                .unwrap_or(self.base_quality),
            Source::Monitor => self.base_quality,
        };
        let fps = quality.fps;
        match item.and_then(|item| Capture::start(&self.winrt_device, item, fps)) {
            Ok(capture) => {
                if quality != self.quality {
                    self.apply_quality(quality)
                        .context("restarting the encoder with the game's quality")?;
                }
                log(&format!(
                    "video: now recording {label} at {}x{} @ {} fps, {} kbps",
                    self.width, self.height, self.fps, self.quality.bitrate_kbps
                ));
                self.capture = capture;
                self.source = source;
                if let Source::Window(_) = source {
                    self.source_executable = label.clone();
                }
                self.publish(label, game);
            }
            Err(e) => {
                log(&format!("video: switching to {label} failed: {e:#}"));
                if let Source::Window(hwnd) = source {
                    self.failed_window = Some(hwnd);
                }
            }
        }
        Ok(())
    }

    /// Automatically: the listed game in focus, else the one already recorded, else the first
    /// listed game that's running. An override names one app, or the monitor.
    fn choose_source(&self, choice: &SourceChoice) -> Wanted {
        let current = match self.source {
            Source::Window(hwnd) if unsafe { IsWindow(Some(hwnd)) }.as_bool() => {
                Some(self.source_executable.as_str())
            }
            _ => None,
        };
        let found = |window: Option<AppWindow>| window.map_or(Wanted::Monitor, Wanted::Window);
        match choice {
            SourceChoice::Monitor => Wanted::Monitor,
            SourceChoice::Window(target) => {
                if current.is_some_and(|exe| exe.eq_ignore_ascii_case(&target.executable)) {
                    Wanted::Current
                } else {
                    found(target::find(
                        [target.executable.as_str()],
                        self.failed_window,
                    ))
                }
            }
            SourceChoice::Auto => {
                if self.games.is_empty() {
                    return Wanted::Monitor;
                }
                let focused = target::foreground().filter(|w| {
                    Some(w.hwnd) != self.failed_window
                        && Source::Window(w.hwnd) != self.source
                        && self.listed(&w.executable).is_some()
                });
                if let Some(window) = focused {
                    Wanted::Window(window)
                } else if current.is_some_and(|exe| self.listed(exe).is_some()) {
                    Wanted::Current
                } else {
                    found(target::find(
                        self.games.iter().map(|g| g.executable.as_str()),
                        self.failed_window,
                    ))
                }
            }
        }
    }

    fn listed(&self, executable: &str) -> Option<&WindowTarget> {
        self.games
            .iter()
            .find(|g| g.executable.eq_ignore_ascii_case(executable))
    }

    /// Its name in the games list or the override, else its window title.
    fn game_name(&self, choice: &SourceChoice, window: &AppWindow) -> String {
        let overridden = match choice {
            SourceChoice::Window(target)
                if target.executable.eq_ignore_ascii_case(&window.executable) =>
            {
                Some(target)
            }
            _ => None,
        };
        self.listed(&window.executable)
            .or(overridden)
            .map_or_else(|| window.title.clone(), |game| game.title.clone())
    }

    fn submit(&mut self, pts: i64, slot: usize) -> Result<bool> {
        let Some(encoder) = self.encoder.as_mut() else {
            return Ok(false);
        };
        {
            let latest = self.capture.latest.lock().unwrap();
            let Some(frame) = latest.as_ref() else {
                return Ok(false);
            };
            let texture = frame_texture(frame)?;
            let content = frame.ContentSize()?;
            self.converter.convert(
                &texture,
                content.Width.max(1) as u32,
                content.Height.max(1) as u32,
                slot,
            )?;
        }
        let interval = HNS_PER_SEC / self.fps as i64;
        encoder.submit(&self.converter.surfaces[slot].0, pts, interval)?;
        Ok(true)
    }

    fn drain_events(&mut self) -> Result<()> {
        loop {
            let Some(encoder) = self.encoder.as_mut() else {
                return Ok(());
            };
            let event = match unsafe { encoder.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e).context("reading encoder events"),
            };
            unsafe { event.GetStatus()? }
                .ok()
                .context("encoder reported an error")?;
            let kind = MF_EVENT_TYPE(unsafe { event.GetType()? } as i32);
            if kind == METransformNeedInput {
                encoder.credits += 1;
            } else if kind == METransformHaveOutput
                && let Some((pts, data, clean_point)) = encoder.pull_output()?
            {
                self.store(pts, &data, clean_point);
            }
        }
    }

    fn store(&mut self, pts: i64, encoded: &[u8], clean_point: bool) {
        let unit = self.parser.parse(self.codec, encoded);
        let mut buffer = self.buffer.lock().unwrap();
        if !buffer.has_format()
            && let Some(codec) = unit.config
        {
            buffer.set_format(VideoFormat {
                width: self.width,
                height: self.height,
                fps: self.fps,
                codec,
            });
        }
        if buffer.has_format() {
            buffer.push_video(Packet {
                pts,
                data: Bytes::from(unit.data),
                keyframe: unit.keyframe || clean_point,
            });
        }
    }
}

fn build_encoder(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    codec: Codec,
    capture_width: u32,
    capture_height: u32,
    quality: Quality,
) -> Result<(Converter, Encoder, u32, u32)> {
    let (width, height) = output_size(capture_width, capture_height, quality.output_height);
    let converter = Converter::new(
        device,
        context,
        capture_width,
        capture_height,
        width,
        height,
        quality.fps,
    )?;
    let encoder = Encoder::new(
        device,
        codec,
        width,
        height,
        quality.fps,
        quality.bitrate_kbps,
    )?;
    log(&format!(
        "video: capturing {capture_width}x{capture_height} -> encoding {codec:?} {width}x{height} @ {} fps, {} kbps",
        quality.fps, quality.bitrate_kbps
    ));
    Ok((converter, encoder, width, height))
}

pub fn codec_subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

fn output_size(width: u32, height: u32, target_height: Option<u32>) -> (u32, u32) {
    match target_height {
        Some(h) if h < height => {
            let w = (width as u64 * h as u64 / height as u64) as u32;
            (w & !1, h & !1)
        }
        _ => (width & !1, height & !1),
    }
}

/// Largest centred rectangle inside the output with the source's aspect ratio, on even coordinates for NV12.
fn fit_rect(source_width: u32, source_height: u32, width: u32, height: u32) -> RECT {
    let (sw, sh) = (source_width.max(1) as u64, source_height.max(1) as u64);
    let (mut w, mut h) = (width as u64, height as u64);
    if sw * h > sh * w {
        h = sh * w / sw;
    } else {
        w = sw * h / sh;
    }
    let (w, h) = ((w as i32) & !1, (h as i32) & !1);
    let left = ((width as i32 - w) / 2) & !1;
    let top = ((height as i32 - h) / 2) & !1;
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut adapter: Option<IDXGIAdapter> = None;
    let mut index = 0;
    while let Ok(candidate) = unsafe { factory.EnumAdapters1(index) } {
        if unsafe { candidate.GetDesc1()? }.VendorId == NVIDIA_VENDOR_ID {
            adapter = Some(candidate.cast()?);
            break;
        }
        index += 1;
    }
    if adapter.is_none() {
        log("video: no NVIDIA adapter found, using the default adapter");
    }

    let driver_type = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter.as_ref(),
            driver_type,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("creating D3D11 device")?;
    }
    let device = device.ok_or_else(|| anyhow!("D3D11CreateDevice returned no device"))?;
    let context = context.ok_or_else(|| anyhow!("D3D11CreateDevice returned no context"))?;
    // The capture callback, converter and encoder all touch the immediate context from different threads.
    let _ = unsafe {
        device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true)
    };
    Ok((device, context))
}

fn monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        list.push(monitor);
        true.into()
    }
    let mut list: Vec<HMONITOR> = Vec::new();
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut list as *mut _ as isize),
        )
    };

    let is_primary = |m: &HMONITOR| {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetMonitorInfoW(*m, &mut info) }.as_bool() && info.dwFlags & 1 != 0
    };
    list.sort_by_key(|m| !is_primary(m));
    list
}

/// Names matching `Config::monitor` indexes, e.g. "Monitor 1 · 2560×1440 (primary)".
pub fn monitor_names() -> Vec<String> {
    monitors()
        .iter()
        .enumerate()
        .map(|(index, &monitor)| {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
                return format!("Monitor {}", index + 1);
            }
            let r = info.rcMonitor;
            let primary = if info.dwFlags & 1 != 0 {
                " (primary)"
            } else {
                ""
            };
            format!(
                "Monitor {} · {}×{}{primary}",
                index + 1,
                r.right - r.left,
                r.bottom - r.top
            )
        })
        .collect()
}

struct Capture {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    latest: Arc<Mutex<Option<Direct3D11CaptureFrame>>>,
    width: u32,
    height: u32,
}

fn monitor_item(monitor: HMONITOR) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe { interop.CreateForMonitor(monitor) }.context("creating monitor capture item")
}

fn window_item(hwnd: HWND) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe { interop.CreateForWindow(hwnd) }.context("creating window capture item")
}

impl Capture {
    fn start(winrt_device: &IDirect3DDevice, item: GraphicsCaptureItem, fps: u32) -> Result<Self> {
        let size = item.Size()?;
        let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(winrt_device, format, 2, size)?;

        let latest = Arc::new(Mutex::new(None::<Direct3D11CaptureFrame>));
        let handler_latest = latest.clone();
        let handler_device = AgileDevice(winrt_device.clone());
        let mut pool_size = size;
        pool.FrameArrived(&TypedEventHandler::new(
            move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
                let pool = pool.ok()?;
                let frame = pool.TryGetNextFrame()?;
                let content = frame.ContentSize()?;
                if content != pool_size {
                    pool.Recreate(handler_device.get(), format, 2, content)?;
                    pool_size = content;
                }
                // Holding only the newest frame keeps one pool buffer free for the compositor.
                if let Some(previous) = handler_latest.lock().unwrap().replace(frame) {
                    previous.Close()?;
                }
                Ok(())
            },
        ))?;

        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(true)?;
        if let Err(e) = session.SetIsBorderRequired(false) {
            log(&format!("video: could not hide capture border: {e}"));
        }
        // Lets Windows skip compositing captures faster than we encode, e.g. a 240 fps game recorded at 60.
        if let Err(e) = session.SetMinUpdateInterval(TimeSpan {
            Duration: HNS_PER_SEC / fps as i64,
        }) {
            log(&format!("video: MinUpdateInterval unsupported: {e}"));
        }
        session.StartCapture()?;

        Ok(Self {
            session,
            pool,
            latest,
            width: size.Width as u32,
            height: size.Height as u32,
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(frame) = self.latest.lock().unwrap().take() {
            let _ = frame.Close();
        }
    }
}

/// WinRT Direct3D devices are agile (usable from any thread), but the projection does not mark them `Send`.
struct AgileDevice(IDirect3DDevice);
unsafe impl Send for AgileDevice {}

impl AgileDevice {
    // A method call makes closures capture the whole wrapper rather than the non-Send field.
    fn get(&self) -> &IDirect3DDevice {
        &self.0
    }
}

fn frame_texture(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    Ok(unsafe { access.GetInterface()? })
}

/// GPU colour conversion and scaling from captured BGRA to the encoder's NV12 surfaces.
struct Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    surfaces: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    width: u32,
    height: u32,
}

impl Converter {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        in_width: u32,
        in_height: u32,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self> {
        let video_device: ID3D11VideoDevice = device.cast()?;
        let video_context: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_width,
            InputHeight: in_height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc)? };
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        // Input: full-range RGB. Output: BT.709 limited range, matching what the encoder signals.
        let input_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        let output_space = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4),
        };
        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &input_space);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &output_space);
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // Bars around a game window whose aspect differs from the monitor: video black.
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                        Y: 16.0 / 255.0,
                        Cb: 0.5,
                        Cr: 0.5,
                        A: 1.0,
                    },
                },
            };
            video_context.VideoProcessorSetOutputBackgroundColor(&processor, true, &black);
        }

        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut surfaces = Vec::with_capacity(SURFACE_COUNT);
        for _ in 0..SURFACE_COUNT {
            let mut texture = None;
            unsafe { device.CreateTexture2D(&texture_desc, None, Some(&mut texture))? };
            let texture = texture.ok_or_else(|| anyhow!("CreateTexture2D returned no texture"))?;
            let mut view = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &texture,
                    &enumerator,
                    &view_desc,
                    Some(&mut view),
                )?
            };
            surfaces.push((texture, view.ok_or_else(|| anyhow!("no output view"))?));
        }

        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            surfaces,
            width,
            height,
        })
    }

    /// `content_*` is the valid region of the capture texture, which is smaller while a window resizes.
    fn convert(
        &self,
        input: &ID3D11Texture2D,
        content_width: u32,
        content_height: u32,
        slot: usize,
    ) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { input.GetDesc(&mut desc) };
        let (source_width, source_height) = (
            content_width.min(desc.Width),
            content_height.min(desc.Height),
        );
        let source_rect = RECT {
            left: 0,
            top: 0,
            right: source_width as i32,
            bottom: source_height as i32,
        };
        let dest_rect = fit_rect(source_width, source_height, self.width, self.height);

        let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &view_desc,
                Some(&mut input_view),
            )?
        };

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(input_view),
            ..Default::default()
        };
        let result = unsafe {
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&source_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&dest_rect),
            );
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.surfaces[slot].1,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("video processor blit")
    }
}

/// The vendor's hardware encoder Media Foundation transform (NVENC on NVIDIA), fed D3D11 surfaces directly.
struct Encoder {
    /// Shut down on drop: releasing the transform alone keeps the hardware session alive, and
    /// NVENC then refuses to start another encoder in this process.
    activate: IMFActivate,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    _manager: IMFDXGIDeviceManager,
    credits: u32,
}

impl Encoder {
    fn new(
        device: &ID3D11Device,
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self> {
        let (activate, transform) = hardware_encoder(codec)?;

        unsafe {
            transform
                .GetAttributes()
                .and_then(|a| a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1))
                .context("unlocking the asynchronous encoder")?;
        }

        let mut token = 0;
        let mut manager = None;
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager)? };
        let manager = manager.ok_or_else(|| anyhow!("no DXGI device manager"))?;
        unsafe {
            manager
                .ResetDevice(device, token)
                .context("sharing the D3D11 device with the encoder")?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .context("encoder rejected the D3D11 device")?;
        }

        let bitrate = bitrate_kbps.saturating_mul(1000);
        if let Ok(codec) = transform.cast::<ICodecAPI>() {
            set_codec_value(
                &codec,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_CBR.0 as u32,
                "rate control",
            );
            set_codec_value(&codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate, "bitrate");
            set_codec_value(
                &codec,
                &CODECAPI_AVEncMPVGOPSize,
                fps * KEYFRAME_INTERVAL_SECONDS,
                "GOP size",
            );
            set_codec_value(
                &codec,
                &CODECAPI_AVEncMPVDefaultBPictureCount,
                0,
                "B-frames",
            );
            set_codec_value(
                &codec,
                &CODECAPI_AVEncCommonQualityVsSpeed,
                0,
                "speed preset",
            );
            if let Err(e) =
                unsafe { codec.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true)) }
            {
                log(&format!("video: encoder ignored low latency mode: {e}"));
            }
        }

        let frame_size = ((width as u64) << 32) | height as u64;
        let frame_rate = ((fps as u64) << 32) | 1;
        unsafe {
            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &codec_subtype(codec))?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            output.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
            output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            if codec == Codec::H264 {
                output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            }
            output.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            output.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            output.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            output.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            transform
                .SetOutputType(0, &output, 0)
                .context("encoder rejected output type")?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
            input.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
            input.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            transform
                .SetInputType(0, &input, 0)
                .context("encoder rejected NV12 input")?;

            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        let events = transform.cast()?;
        Ok(Self {
            activate,
            transform,
            events,
            _manager: manager,
            credits: 0,
        })
    }

    fn submit(&mut self, surface: &ID3D11Texture2D, pts: i64, duration: i64) -> Result<()> {
        unsafe {
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, surface, 0, false)?;
            if let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>() {
                buffer.SetCurrentLength(buffer_2d.GetContiguousLength()?)?;
            }
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(duration)?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("encoding frame")?;
        }
        self.credits -= 1;
        Ok(())
    }

    fn pull_output(&mut self) -> Result<Option<(i64, Vec<u8>, bool)>> {
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
        let sample = unsafe { ManuallyDrop::take(&mut buffers[0].pSample) };
        drop(unsafe { ManuallyDrop::take(&mut buffers[0].pEvents) });

        match result {
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe {
                    let output = self.transform.GetOutputAvailableType(0, 0)?;
                    self.transform.SetOutputType(0, &output, 0)?;
                }
                return Ok(None);
            }
            Err(e) => return Err(e).context("reading encoded frame"),
            Ok(()) => {}
        }
        let sample = sample.ok_or_else(|| anyhow!("encoder produced no sample"))?;
        unsafe {
            let pts = sample.GetSampleTime()?;
            let clean_point = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            Ok(Some((pts, copy_sample(&sample)?, clean_point)))
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

pub fn copy_sample(sample: &IMFSample) -> Result<Vec<u8>> {
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut data = std::ptr::null_mut();
        let mut length = 0;
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
        buffer.Unlock()?;
        Ok(bytes)
    }
}

fn set_codec_value(codec: &ICodecAPI, key: &GUID, value: u32, name: &str) {
    if let Err(e) = unsafe { codec.SetValue(key, &VARIANT::from(value)) } {
        log(&format!("video: encoder ignored {name}: {e}"));
    }
}

/// Hardware encoders for `codec`, NVIDIA's first.
pub fn hardware_encoders(codec: Codec) -> Result<Vec<(IMFActivate, Option<String>)>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_subtype(codec),
    };
    let activates = enum_transforms(
        MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        &input,
        Some(&output),
    )?;
    let mut encoders: Vec<(IMFActivate, Option<String>)> = activates
        .into_iter()
        .map(|activate| {
            let name = string_attribute(&activate, &MFT_FRIENDLY_NAME_Attribute);
            (activate, name)
        })
        .collect();
    encoders.sort_by_key(|(activate, _)| {
        !string_attribute(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)
            .is_some_and(|v| v.eq_ignore_ascii_case("VEN_10DE"))
    });
    Ok(encoders)
}

fn string_attribute(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut value = windows::core::PWSTR::null();
    let mut length = 0;
    unsafe {
        activate
            .GetAllocatedString(key, &mut value, &mut length)
            .ok()?;
        let text = value.to_string().ok();
        CoTaskMemFree(Some(value.0 as _));
        text
    }
}

fn hardware_encoder(codec: Codec) -> Result<(IMFActivate, IMFTransform)> {
    let encoders = hardware_encoders(codec)?;
    let (chosen, name) = encoders.first().ok_or_else(|| {
        anyhow!("no hardware {codec:?} encoder found; the GPU or its driver doesn't support it")
    })?;
    log(&format!(
        "video: using {}",
        name.as_deref().unwrap_or("an unnamed hardware encoder")
    ));
    // The driver releases a closed encoder's session asynchronously, so starting one right after
    // another closed (a quality switch, or a recorder restart) can briefly fail.
    let mut attempt = 0;
    let transform = loop {
        match unsafe { chosen.ActivateObject::<IMFTransform>() } {
            Ok(transform) => break transform,
            Err(e) if attempt < 20 => {
                if attempt == 0 {
                    log(&format!("video: encoder busy ({e}), retrying"));
                }
                attempt += 1;
                thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Err(e).context("starting the hardware encoder"),
        }
    };
    Ok((chosen.clone(), transform))
}

pub fn enum_transforms(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input: &MFT_REGISTER_TYPE_INFO,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Vec<IMFActivate>> {
    let mut array = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        MFTEnumEx(
            category,
            flags,
            Some(input),
            output.map(|o| o as *const _),
            &mut array,
            &mut count,
        )?
    };
    if array.is_null() {
        return Ok(Vec::new());
    }
    let activates = unsafe { std::slice::from_raw_parts_mut(array, count as usize) }
        .iter_mut()
        .filter_map(Option::take)
        .collect();
    unsafe { CoTaskMemFree(Some(array as _)) };
    Ok(activates)
}

struct Timer(HANDLE);

impl Timer {
    fn new() -> Result<Self> {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )?
        };
        Ok(Self(handle))
    }

    fn wait_until(&self, deadline: i64) -> Result<()> {
        let remaining = deadline - now_hns();
        if remaining <= 0 {
            return Ok(());
        }
        let due = -remaining;
        unsafe {
            SetWaitableTimer(self.0, &due, 0, None, None, false)?;
            WaitForSingleObject(self.0, INFINITE);
        }
        Ok(())
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::{fit_rect, output_size};

    #[test]
    fn downscale_keeps_aspect_and_even_dimensions() {
        assert_eq!(output_size(2560, 1440, Some(1080)), (1920, 1080));
        assert_eq!(output_size(3440, 1440, Some(720)), (1720, 720));
        assert_eq!(output_size(1366, 768, Some(720)), (1280, 720));
    }

    #[test]
    fn never_upscales() {
        assert_eq!(output_size(1920, 1080, Some(1440)), (1920, 1080));
        assert_eq!(output_size(1921, 1081, None), (1920, 1080));
    }

    fn edges(r: windows::Win32::Foundation::RECT) -> (i32, i32, i32, i32) {
        (r.left, r.top, r.right, r.bottom)
    }

    #[test]
    fn fit_rect_matching_aspect_fills_frame() {
        assert_eq!(edges(fit_rect(2560, 1440, 2560, 1440)), (0, 0, 2560, 1440));
        assert_eq!(edges(fit_rect(1280, 720, 2560, 1440)), (0, 0, 2560, 1440));
    }

    #[test]
    fn fit_rect_pillarboxes_narrow_windows() {
        assert_eq!(edges(fit_rect(1024, 768, 2560, 1440)), (320, 0, 2240, 1440));
    }

    #[test]
    fn fit_rect_letterboxes_wide_windows() {
        let r = fit_rect(3440, 1440, 1920, 1080);
        assert_eq!((r.left, r.right), (0, 1920));
        assert_eq!(r.top, 138);
        assert_eq!(r.bottom - r.top, 802);
    }
}
