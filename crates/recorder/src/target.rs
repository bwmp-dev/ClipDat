use std::path::Path;

use protocol::WindowTarget;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetForegroundWindow, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PWSTR};

#[derive(Clone)]
pub struct AppWindow {
    pub hwnd: HWND,
    pub executable: String,
    pub title: String,
    area: i64,
}

/// Visible, uncloaked, unowned top-level windows of other processes: what a user would call "app windows".
fn app_windows() -> Vec<AppWindow> {
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        let list = unsafe { &mut *(data.0 as *mut Vec<HWND>) };
        list.push(hwnd);
        true.into()
    }
    let mut handles: Vec<HWND> = Vec::new();
    // EnumWindows only fails if the callback asks it to stop, which ours never does.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut handles as *mut _ as isize)) };

    let own_pid = unsafe { GetCurrentProcessId() };
    handles
        .into_iter()
        .filter_map(|hwnd| describe(hwnd, own_pid))
        .collect()
}

fn describe(hwnd: HWND, own_pid: u32) -> Option<AppWindow> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool()
            || GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.is_invalid())
        {
            return None;
        }
        if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        let mut cloaked = 0u32;
        let cloaked_ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        );
        if cloaked_ok.is_ok() && cloaked != 0 {
            return None;
        }

        let length = GetWindowTextLengthW(hwnd);
        if length == 0 {
            return None;
        }
        let mut title = vec![0u16; length as usize + 1];
        let copied = GetWindowTextW(hwnd, &mut title);
        let title = String::from_utf16_lossy(&title[..copied as usize]);
        if title == "Program Manager" {
            return None;
        }

        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == own_pid {
            return None;
        }
        let executable = process_executable(pid)?;

        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).ok()?;
        let area = (rect.right - rect.left) as i64 * (rect.bottom - rect.top) as i64;
        Some(AppWindow {
            hwnd,
            executable,
            title,
            area,
        })
    }
}

fn process_executable(pid: u32) -> Option<String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(process);
        result.ok()?;
        let path = String::from_utf16_lossy(&buffer[..length as usize]);
        Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
}

/// The largest window of the first running executable in `executables`, skipping `exclude`.
/// Taking the largest skips launchers' and games' small helper windows.
pub fn find<'a>(
    executables: impl IntoIterator<Item = &'a str>,
    exclude: Option<HWND>,
) -> Option<AppWindow> {
    let windows: Vec<AppWindow> = app_windows()
        .into_iter()
        .filter(|w| Some(w.hwnd) != exclude)
        .collect();
    executables.into_iter().find_map(|executable| {
        windows
            .iter()
            .filter(|w| w.executable.eq_ignore_ascii_case(executable))
            .max_by_key(|w| w.area)
            .cloned()
    })
}

/// The window, if it still is an app window.
pub fn window(hwnd: HWND) -> Option<AppWindow> {
    describe(hwnd, unsafe { GetCurrentProcessId() })
}

/// The app window the user is currently using.
pub fn foreground() -> Option<AppWindow> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return None;
    }
    window(hwnd)
}

/// One entry per executable, for the target picker; ClipDat's own clip manager is left out.
pub fn list() -> Vec<WindowTarget> {
    let mut windows = app_windows();
    windows.retain(|w| !w.executable.eq_ignore_ascii_case("clipdat.exe"));
    windows.sort_by_key(|w| std::cmp::Reverse(w.area));
    let mut targets: Vec<WindowTarget> = Vec::new();
    for window in windows {
        if !targets
            .iter()
            .any(|t| t.executable.eq_ignore_ascii_case(&window.executable))
        {
            targets.push(WindowTarget {
                executable: window.executable,
                title: window.title,
                quality: None,
            });
        }
    }
    targets.sort_by_key(|t| t.title.to_lowercase());
    targets
}
