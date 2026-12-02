#![windows_subsystem = "windows"]

mod audio;
mod buffer;
mod cleanup;
mod com;
mod devices;
mod diagnostics;
mod engine;
mod hotkey;
mod ipc;
mod mux;
mod notify;
mod target;
mod util;
mod video;
mod voice;

use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Media::MediaFoundation::{
    MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MB_ICONERROR, MB_ICONHAND, MB_OK, MSG, MessageBoxW,
    PostQuitMessage, TranslateMessage, WM_HOTKEY,
};
use windows::core::HSTRING;

use crate::com::ComThread;
use crate::engine::Engine;
use crate::hotkey::Hotkey;
use crate::util::log;

const HOTKEY_ID: i32 = 1;
/// Saying a phrase twice in a row ("clip that, clip that") should save one clip.
const VOICE_COOLDOWN: Duration = Duration::from_secs(3);

fn main() {
    if let Err(e) = run() {
        let message = format!("{e:#}");
        log(&format!("fatal: {message}"));
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(message),
                &HSTRING::from("ClipDat recorder"),
                MB_ICONERROR,
            )
        };
    }
}

fn run() -> Result<()> {
    let _com = ComThread::sta()?;
    let listener = match ipc::bind()? {
        ipc::Bind::Listening(listener) => listener,
        ipc::Bind::AlreadyRunning => return Ok(()),
    };
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.context("starting Media Foundation")?;

    let config = protocol::load_config()
        .with_context(|| format!("reading {}", protocol::config_path().display()))?;
    if let Err(e) = notify::register() {
        log(&format!("notifications unavailable: {e:#}"));
    }
    let main_thread = unsafe { GetCurrentThreadId() };
    let engine = Arc::new(Engine::new(config, main_thread));
    engine.clean_up_async();
    {
        let engine = engine.clone();
        thread::Builder::new()
            .name("ipc".into())
            .spawn(move || listener.serve(engine, main_thread))?;
    }

    let tray = Tray::new()?;
    tray.update(&engine);
    register_hotkey(&engine.config().hotkey);

    let mut last_voice_clip: Option<Instant> = None;
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        match msg.message {
            WM_HOTKEY if msg.wParam.0 == HOTKEY_ID as usize => {
                save_clip_async(engine.clone(), None)
            }
            voice::WM_VOICE_CLIP => {
                if last_voice_clip.is_none_or(|at| at.elapsed() >= VOICE_COOLDOWN) {
                    last_voice_clip = Some(Instant::now());
                    let seconds = Some(msg.wParam.0 as u32).filter(|&s| s > 0);
                    save_clip_async(engine.clone(), seconds);
                }
            }
            ipc::WM_CONFIG_CHANGED => {
                unsafe { UnregisterHotKey(None, HOTKEY_ID).ok() };
                register_hotkey(&engine.config().hotkey);
                tray.update(&engine);
            }
            _ => unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            },
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == tray.save.id() {
                save_clip_async(engine.clone(), None);
            } else if event.id == tray.open.id() {
                open_clip_manager();
            } else if event.id == tray.quit.id() {
                unsafe { PostQuitMessage(0) };
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                open_clip_manager();
            }
        }
    }

    engine.shutdown();
    unsafe { MFShutdown() }.context("stopping Media Foundation")?;
    Ok(())
}

fn register_hotkey(text: &str) {
    let result = Hotkey::parse(text).and_then(|hotkey| {
        Ok(unsafe { RegisterHotKey(None, HOTKEY_ID, hotkey.modifiers | MOD_NOREPEAT, hotkey.vk) }?)
    });
    if let Err(e) = result {
        log(&format!("hotkey \"{text}\" could not be registered: {e:#}"));
    }
}

fn save_clip_async(engine: Arc<Engine>, seconds: Option<u32>) {
    thread::spawn(move || {
        let beep = match engine.save_clip(seconds) {
            Ok(saved) => {
                if engine.config().notify_on_save
                    && let Err(e) = notify::clip_saved(&saved.path, saved.seconds)
                {
                    log(&format!("notification failed: {e:#}"));
                }
                MB_OK
            }
            Err(e) => {
                log(&format!("save failed: {e:#}"));
                MB_ICONHAND
            }
        };
        let _ = unsafe { MessageBeep(beep) };
    });
}

fn open_clip_manager() {
    let result = std::env::current_exe()
        .context("locating recorder executable")
        .and_then(|exe| {
            let ui = exe.with_file_name("clipdat.exe");
            Command::new(&ui)
                .spawn()
                .with_context(|| format!("launching {}", ui.display()))
        });
    if let Err(e) = result {
        log(&format!("{e:#}"));
    }
}

struct Tray {
    icon: TrayIcon,
    save: MenuItem,
    open: MenuItem,
    quit: MenuItem,
}

impl Tray {
    fn new() -> Result<Self> {
        let save = MenuItem::new("Save clip", true, None);
        let open = MenuItem::new("Open ClipDat", true, None);
        let quit = MenuItem::new("Quit", true, None);
        let menu = Menu::new();
        menu.append_items(&[&save, &open, &PredefinedMenuItem::separator(), &quit])?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(tray_icon_image()?)
            .with_tooltip("ClipDat")
            .build()?;
        Ok(Self {
            icon,
            save,
            open,
            quit,
        })
    }

    fn update(&self, engine: &Engine) {
        let status = engine.status();
        let config = engine.config();
        let tooltip = match status.error {
            Some(error) => format!("ClipDat: {error}"),
            None => format!(
                "ClipDat: last {}s ready ({})",
                config.replay_seconds, config.hotkey
            ),
        };
        // Windows caps tray tooltips at 127 characters.
        let tooltip: String = tooltip.chars().take(127).collect();
        if let Err(e) = self.icon.set_tooltip(Some(tooltip)) {
            log(&format!("tray: setting tooltip failed: {e}"));
        }
    }
}

/// A red record dot, drawn at runtime so the binary needs no image assets.
fn tray_icon_image() -> Result<Icon> {
    const SIZE: u32 = 32;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let center = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let distance = ((x as f32 - center).powi(2) + (y as f32 - center).powi(2)).sqrt();
            let alpha = (11.5 - distance).clamp(0.0, 1.0);
            rgba.extend_from_slice(&[230, 57, 70, (alpha * 255.0) as u8]);
        }
    }
    Ok(Icon::from_rgba(rgba, SIZE, SIZE)?)
}
