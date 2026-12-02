//! In-app playback with sound, using the Windows Media Engine. The engine decodes, keeps audio
//! and video in sync and plays the audio itself; video frames are copied out at preview size.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::{BSTR, Interface, implement};

use crate::frame::{ComScope, Frame, media_foundation, mp4_stream};

/// How often position and play state are reported while nothing else changes.
const STATUS_INTERVAL: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub enum PlayerEvent {
    Frame(Frame),
    Status {
        time: f64,
        duration: f64,
        playing: bool,
    },
    Error(String),
}

enum Command {
    Play,
    Pause,
    Seek(f64),
    Stop,
}

/// Plays one file until dropped; events arrive on the channel given to [`Player::open`].
pub struct Player {
    commands: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Player {
    /// Opens `path` paused; frames are scaled to at most `max_width` pixels wide.
    /// `audio_tracks` are the file's audio track positions, from `ClipInfo::audio_indices`.
    pub fn open(
        path: PathBuf,
        max_width: u32,
        audio_tracks: Vec<u32>,
        events: SyncSender<PlayerEvent>,
    ) -> Result<Self> {
        let (commands, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("player".into())
            .spawn(move || {
                if let Err(e) = run(&path, max_width, &audio_tracks, &receiver, &events) {
                    let _ = events.send(PlayerEvent::Error(format!("{e:#}")));
                }
            })?;
        Ok(Self {
            commands,
            thread: Some(thread),
        })
    }

    pub fn play(&self) {
        let _ = self.commands.send(Command::Play);
    }

    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }

    pub fn seek(&self, seconds: f64) {
        let _ = self.commands.send(Command::Seek(seconds));
    }
}

/// Plays the first of `audio_tracks` (file positions, see `ClipInfo::audio_indices`). Media
/// Foundation would otherwise play the file's last audio track (see [`mp4_stream`]), which in a
/// ClipDat clip with separate tracks is the microphone alone.
fn select_first_audio(engine: &IMFMediaEngine, audio_tracks: &[u32]) -> Result<()> {
    let Some(&first) = audio_tracks.first() else {
        return Ok(());
    };
    unsafe {
        let engine: IMFMediaEngineEx = engine.cast()?;
        let stream_count = engine.GetNumberOfStreams()?;
        for &track in audio_tracks {
            if let Some(stream) = mp4_stream(stream_count, track) {
                engine.SetStreamSelection(stream, track == first)?;
            }
        }
        engine
            .ApplyStreamSelections()
            .context("choosing the audio track")?;
    }
    Ok(())
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Receives Media Engine events; only loading and errors matter here.
#[implement(IMFMediaEngineNotify)]
struct Notify {
    loaded: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
}

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _param1: usize, param2: u32) -> windows::core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 as u32 {
            self.loaded.store(true, Ordering::Release);
        } else if event == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
            *self.error.lock().unwrap() = Some(format!(
                "playback failed ({})",
                windows::core::HRESULT(param2 as i32)
            ));
        }
        Ok(())
    }
}

/// The engine's output texture and a CPU-readable copy of it, sized once the video is known.
struct Target {
    texture: ID3D11Texture2D,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
}

fn run(
    path: &Path,
    max_width: u32,
    audio_tracks: &[u32],
    commands: &Receiver<Command>,
    events: &SyncSender<PlayerEvent>,
) -> Result<()> {
    let _com = ComScope::enter()?;
    media_foundation()?;
    let (device, context) = create_device()?;
    let loaded = Arc::new(AtomicBool::new(false));
    let error = Arc::new(Mutex::new(None));
    let engine = unsafe {
        let mut token = 0;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or_else(|| anyhow!("no DXGI device manager"))?;
        manager.ResetDevice(&device, token)?;

        let notify: IMFMediaEngineNotify = Notify {
            loaded: loaded.clone(),
            error: error.clone(),
        }
        .into();
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 3)?;
        let attributes = attributes.ok_or_else(|| anyhow!("no attribute store"))?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
        attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attributes.SetUINT32(
            &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
            DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
        )?;
        let factory: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_ALL)?;
        let engine = factory
            .CreateInstance(0, &attributes)
            .context("starting the Windows media engine")?;
        engine
            .SetSource(&BSTR::from(path.to_string_lossy().as_ref()))
            .context("opening the clip for playback")?;
        engine
    };

    let mut target: Option<Target> = None;
    let mut last_frame = -1i64;
    let mut last_status = Instant::now() - STATUS_INTERVAL;
    let mut last_playing = false;
    let result = loop {
        match commands.try_recv() {
            Ok(Command::Play) => unsafe {
                if engine.IsEnded().as_bool() {
                    engine.SetCurrentTime(0.0)?;
                }
                engine.Play()?;
            },
            Ok(Command::Pause) => unsafe { engine.Pause()? },
            Ok(Command::Seek(seconds)) => unsafe { engine.SetCurrentTime(seconds.max(0.0))? },
            Ok(Command::Stop) | Err(TryRecvError::Disconnected) => break Ok(()),
            Err(TryRecvError::Empty) => {}
        }
        if let Some(message) = error.lock().unwrap().take() {
            break Err(anyhow!(message));
        }
        if target.is_none() && loaded.load(Ordering::Acquire) {
            target = Some(create_target(&device, &engine, max_width)?);
            select_first_audio(&engine, audio_tracks)?;
        }
        if let Some(target) = &target {
            // S_FALSE (no new frame) is also a success, so new frames are told apart by time.
            if let Ok(pts) = unsafe { engine.OnVideoStreamTick() }
                && pts != last_frame
            {
                last_frame = pts;
                let frame = copy_frame(&engine, &context, target)?;
                match events.try_send(PlayerEvent::Frame(frame)) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => break Ok(()),
                }
            }
        }
        let playing = unsafe { !engine.IsPaused().as_bool() && !engine.IsEnded().as_bool() };
        if playing != last_playing || last_status.elapsed() >= STATUS_INTERVAL {
            last_playing = playing;
            last_status = Instant::now();
            let status = unsafe {
                PlayerEvent::Status {
                    time: engine.GetCurrentTime(),
                    duration: engine.GetDuration(),
                    playing,
                }
            };
            if let Err(TrySendError::Disconnected(_)) = events.try_send(status) {
                break Ok(());
            }
        }
        thread::sleep(POLL_INTERVAL);
    };
    let _ = unsafe { engine.Shutdown() };
    result
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("creating a Direct3D device for playback")?;
    }
    let device = device.ok_or_else(|| anyhow!("no Direct3D device"))?;
    let context = context.ok_or_else(|| anyhow!("no Direct3D context"))?;
    // The media engine uses the device from its own threads too.
    unsafe {
        let _ = device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
    }
    Ok((device, context))
}

fn create_target(device: &ID3D11Device, engine: &IMFMediaEngine, max_width: u32) -> Result<Target> {
    let (mut native_width, mut native_height) = (0u32, 0u32);
    unsafe { engine.GetNativeVideoSize(Some(&mut native_width), Some(&mut native_height))? };
    let (width, height) = fit(native_width, native_height, max_width);
    let mut description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut texture))? };
    description.Usage = D3D11_USAGE_STAGING;
    description.BindFlags = 0;
    description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    let mut staging = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut staging))? };
    Ok(Target {
        texture: texture.ok_or_else(|| anyhow!("no output texture"))?,
        staging: staging.ok_or_else(|| anyhow!("no staging texture"))?,
        width,
        height,
    })
}

/// Scales a video size down to `max_width`, keeping the aspect ratio and even dimensions.
fn fit(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return ((max_width & !1).max(2), ((max_width * 9 / 16) & !1).max(2));
    }
    let scaled_width = width.min(max_width);
    let scaled_height = (height as u64 * scaled_width as u64 / width as u64) as u32;
    ((scaled_width & !1).max(2), (scaled_height & !1).max(2))
}

fn copy_frame(
    engine: &IMFMediaEngine,
    context: &ID3D11DeviceContext,
    target: &Target,
) -> Result<Frame> {
    let rect = RECT {
        left: 0,
        top: 0,
        right: target.width as i32,
        bottom: target.height as i32,
    };
    let black = MFARGB {
        rgbBlue: 0,
        rgbGreen: 0,
        rgbRed: 0,
        rgbAlpha: 255,
    };
    unsafe {
        engine.TransferVideoFrame(&target.texture, None, &rect, Some(&black))?;
        context.CopyResource(&target.staging, &target.texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context.Map(&target.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let row = target.width as usize * 4;
        let mut bgra = Vec::with_capacity(row * target.height as usize);
        for y in 0..target.height as usize {
            let source = std::slice::from_raw_parts(
                (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                row,
            );
            bgra.extend_from_slice(source);
        }
        context.Unmap(&target.staging, 0);
        Ok(Frame {
            width: target.width,
            height: target.height,
            bgra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_aspect_and_never_upscales() {
        assert_eq!(fit(2560, 1440, 720), (720, 404));
        assert_eq!(fit(640, 360, 720), (640, 360));
        assert_eq!(fit(0, 0, 720), (720, 404));
    }
}
