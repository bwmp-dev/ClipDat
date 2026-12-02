use std::fs::File;
use std::io::BufReader;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::sync::Arc;
use std::thread;

use anyhow::{Result, anyhow};
use protocol::{Request, Response, read_message, write_message};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, LPARAM,
    WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::*;
use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
use windows::core::HSTRING;

use crate::engine::Engine;
use crate::util::log;

pub const WM_CONFIG_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

pub enum Bind {
    Listening(Listener),
    AlreadyRunning,
}

pub struct Listener {
    first: HANDLE,
}

// A pipe HANDLE is a process-wide kernel handle; it is only ever used by one thread at a time.
unsafe impl Send for Listener {}

fn create_instance(first: bool) -> windows::core::Result<HANDLE> {
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let handle = unsafe {
        CreateNamedPipeW(
            &HSTRING::from(protocol::PIPE_NAME),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(windows::core::Error::from_win32());
    }
    Ok(handle)
}

/// Claims the pipe name; a second recorder instance finds it taken and exits.
pub fn bind() -> Result<Bind> {
    match create_instance(true) {
        Ok(first) => Ok(Bind::Listening(Listener { first })),
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(Bind::AlreadyRunning),
        Err(e) => Err(anyhow!("creating IPC pipe: {e}")),
    }
}

impl Listener {
    pub fn serve(self, engine: Arc<Engine>, main_thread: u32) {
        let mut next = Some(self.first);
        loop {
            let handle = match next.take().map_or_else(|| create_instance(false), Ok) {
                Ok(handle) => handle,
                Err(e) => {
                    log(&format!("ipc: creating pipe instance failed: {e}"));
                    return;
                }
            };
            match unsafe { ConnectNamedPipe(handle, None) } {
                Err(e) if e.code() != ERROR_PIPE_CONNECTED.to_hresult() => {
                    log(&format!("ipc: connect failed: {e}"));
                    let _ = unsafe { CloseHandle(handle) };
                    continue;
                }
                _ => {}
            }
            let engine = engine.clone();
            // The File takes ownership of the handle and closes it when the client is done.
            let pipe = unsafe { File::from_raw_handle(handle.0 as RawHandle) };
            thread::spawn(move || {
                if let Err(e) = handle_client(pipe, &engine, main_thread) {
                    log(&format!("ipc: client error: {e}"));
                }
            });
        }
    }
}

fn handle_client(pipe: File, engine: &Engine, main_thread: u32) -> std::io::Result<()> {
    let mut writer = pipe.try_clone()?;
    let mut reader = BufReader::new(pipe);
    while let Some(request) = read_message::<Request>(&mut reader)? {
        let response = match request {
            Request::Status => Response::Status(engine.status()),
            Request::GetConfig => Response::Config(engine.config()),
            Request::ListWindows => Response::Windows(crate::target::list()),
            Request::SetSource(choice) => match engine.set_source(choice) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error(format!("{e:#}")),
            },
            Request::ListMonitors => Response::Monitors(crate::video::monitor_names()),
            Request::ListMicrophones => match crate::devices::microphones() {
                Ok(devices) => Response::Microphones(devices),
                Err(e) => Response::Error(format!("{e:#}")),
            },
            Request::Diagnostics => Response::Diagnostics(engine.diagnostics()),
            Request::SaveClip => match engine.save_clip(None) {
                Ok(saved) => Response::ClipSaved(saved.path),
                Err(e) => Response::Error(format!("{e:#}")),
            },
            Request::SetConfig(config) => match engine.set_config(*config) {
                Ok(()) => {
                    let _ = unsafe {
                        PostThreadMessageW(main_thread, WM_CONFIG_CHANGED, WPARAM(0), LPARAM(0))
                    };
                    Response::Ok
                }
                Err(e) => Response::Error(format!("{e:#}")),
            },
        };
        write_message(&mut writer, &response)?;
    }
    Ok(())
}
