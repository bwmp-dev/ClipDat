use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::GetLocalTime;

pub const HNS_PER_SEC: i64 = 10_000_000;

/// Current time in 100 ns units on the QPC clock, the same clock WASAPI uses for its packet positions.
pub fn now_hns() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0;
        unsafe {
            QueryPerformanceFrequency(&mut f)
                .expect("QueryPerformanceFrequency cannot fail on Windows XP+")
        };
        f
    });
    let mut counter = 0;
    unsafe {
        QueryPerformanceCounter(&mut counter)
            .expect("QueryPerformanceCounter cannot fail on Windows XP+")
    };
    (counter as i128 * HNS_PER_SEC as i128 / freq as i128) as i64
}

pub fn local_time() -> SYSTEMTIME {
    unsafe { GetLocalTime() }
}

fn log_path() -> PathBuf {
    protocol::config_path().with_file_name("recorder.log")
}

pub fn log(message: &str) {
    let t = local_time();
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {message}\n",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    let path = log_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Logging is best-effort; there is nowhere else to report a failure to write the log.
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}
