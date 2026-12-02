use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use chrono::{DateTime, Datelike, Local, NaiveDate};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::UI::Shell::{
    DROPFILES, FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
    SHFILEOPSTRUCTW, SHFileOperationW,
};
use windows::core::{HSTRING, PCWSTR};

const RECORDER_EXE: &str = "clipdat-recorder.exe";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "ClipDat";
const INVALID_NAME_CHARS: &str = "\\/:*?\"<>|";

#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub path: PathBuf,
    pub name: String,
    pub modified: SystemTime,
    pub size: u64,
}

impl Clip {
    pub fn recorded_at(&self) -> String {
        DateTime::<Local>::from(self.modified)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    }

    pub fn size_label(&self) -> String {
        format_size(self.size)
    }

    pub fn day(&self) -> NaiveDate {
        DateTime::<Local>::from(self.modified).date_naive()
    }

    /// `21:14`, for cards that already sit under a day heading.
    pub fn time_label(&self) -> String {
        DateTime::<Local>::from(self.modified)
            .format("%H:%M")
            .to_string()
    }

    /// The name without `.mp4`, for display.
    pub fn title(&self) -> &str {
        self.name
            .strip_suffix(".mp4")
            .or_else(|| self.name.strip_suffix(".MP4"))
            .unwrap_or(&self.name)
    }

    /// What to show for the clip: "Fortnite · 21:14" for names ClipDat generated, otherwise the
    /// name the user gave it.
    pub fn display_title(&self) -> String {
        match protocol::parse_clip_stem(self.title()) {
            Some(auto) => format!(
                "{} · {:02}:{:02}",
                auto.game.as_deref().unwrap_or("Clip"),
                auto.hour,
                auto.minute
            ),
            None => self.title().to_string(),
        }
    }

    /// The game it was recorded from, when ClipDat named it.
    pub fn game(&self) -> Option<String> {
        protocol::parse_clip_stem(self.title()).and_then(|auto| auto.game)
    }

    /// Case-insensitive match on the file name or the displayed title; empty matches everything.
    pub fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        query.is_empty()
            || self.name.to_lowercase().contains(&query)
            || self.display_title().to_lowercase().contains(&query)
    }
}

/// Parses a time typed as `m:ss.s`, `h:mm:ss` or plain seconds.
pub fn parse_time(text: &str) -> Option<f64> {
    let mut total = 0.0;
    for part in text.trim().split(':') {
        let value: f64 = part.trim().parse().ok()?;
        if value < 0.0 || !value.is_finite() {
            return None;
        }
        total = total * 60.0 + value;
    }
    Some(total)
}

/// Updates the favorites file in the clip's folder; failures are reported, not hidden.
fn update_favorites(
    dir: &Path,
    change: impl FnOnce(&mut std::collections::HashSet<String>),
) -> io::Result<()> {
    let mut favorites = protocol::load_favorites(dir)?;
    let before = favorites.clone();
    change(&mut favorites);
    if favorites != before {
        protocol::save_favorites(dir, &favorites)?;
    }
    Ok(())
}

pub fn set_favorite(path: &Path, favorite: bool) -> io::Result<()> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(());
    };
    let name = name.to_string_lossy().into_owned();
    update_favorites(dir, |favorites| {
        if favorite {
            favorites.insert(name);
        } else {
            favorites.remove(&name);
        }
    })
}

/// Heading for a group of clips: "Today", "Yesterday", a weekday within the last week, else a date.
pub fn day_label(day: NaiveDate, today: NaiveDate) -> String {
    match (today - day).num_days() {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        2..=6 => day.format("%A").to_string(),
        _ if day.year() == today.year() => day.format("%B %-d").to_string(),
        _ => day.format("%B %-d, %Y").to_string(),
    }
}

/// `m:ss` for duration badges, e.g. `0:22` or `10:05`.
pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Track names written by other tools are often generic ("SoundHandler"); number those instead.
pub fn track_label(name: &str, index: usize) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.ends_with("Handler") || trimmed.contains("Media Audio") {
        format!("Audio {}", index + 1)
    } else {
        trimmed.to_string()
    }
}

/// Newest first. Files that disappear mid-scan (e.g. deleted by another process) are skipped.
pub fn scan(dir: &Path) -> io::Result<Vec<Clip>> {
    let mut clips = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
        {
            continue;
        }
        let metadata = match entry.metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        if !metadata.is_file() {
            continue;
        }
        clips.push(Clip {
            name: entry.file_name().to_string_lossy().into_owned(),
            modified: metadata.modified()?,
            size: metadata.len(),
            path,
        });
    }
    clips.sort_by_key(|clip| std::cmp::Reverse(clip.modified));
    Ok(clips)
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `m:ss.s`, e.g. `1:05.3`.
pub fn format_time(seconds: f64) -> String {
    let tenths = (seconds.max(0.0) * 10.0).round() as u64;
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

/// Explorer resolves the file's default association, so no ShellExecute binding is needed.
pub fn open_with_default_app(path: &Path) -> io::Result<()> {
    Command::new("explorer").arg(path).spawn().map(drop)
}

/// Explorer's `/select,` parser needs the path quoted inside the same argument, which
/// std's argument escaping would mangle.
pub fn show_in_explorer(path: &Path) -> io::Result<()> {
    Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .map(drop)
}

fn recorder_path() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("current executable has no parent directory"))?;
    let recorder = dir.join(RECORDER_EXE);
    if !recorder.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{RECORDER_EXE} not found in {}", dir.display()),
        ));
    }
    Ok(recorder)
}

pub fn start_recorder() -> io::Result<()> {
    let recorder = recorder_path()?;
    let dir = recorder.parent().map(Path::to_path_buf).unwrap_or_default();
    Command::new(recorder).current_dir(dir).spawn().map(drop)
}

fn wide(path: &Path, terminators: usize) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::repeat_n(0, terminators))
        .collect()
}

/// Moves the clip, and any muted audio saved for it, to the Recycle Bin, so a mistaken delete
/// can be undone.
pub fn move_to_recycle_bin(path: &Path) -> io::Result<()> {
    recycle(path)?;
    let muted = protocol::muted_audio_path(path);
    if muted.exists() {
        recycle(&muted)?;
    }
    set_favorite(path, false)
}

fn recycle(path: &Path) -> io::Result<()> {
    // pFrom is a list of paths ending with an empty string, hence two terminators.
    let from = wide(path, 2);
    let mut operation = SHFILEOPSTRUCTW {
        hwnd: HWND::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    let result = unsafe { SHFileOperationW(&mut operation) };
    if result != 0 || operation.fAnyOperationsAborted.as_bool() {
        return Err(io::Error::other(format!(
            "Windows couldn't move it to the Recycle Bin (error {result:#x})"
        )));
    }
    Ok(())
}

/// Renames the clip in place, keeping the `.mp4` extension; returns the new path.
pub fn rename(path: &Path, new_name: &str) -> io::Result<PathBuf> {
    let name = new_name.trim();
    let stem = match name.len().checked_sub(4) {
        Some(split)
            if name.is_char_boundary(split) && name[split..].eq_ignore_ascii_case(".mp4") =>
        {
            name[..split].trim()
        }
        _ => name,
    };
    if stem.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The name can't be empty.",
        ));
    }
    if let Some(bad) = stem
        .chars()
        .find(|c| INVALID_NAME_CHARS.contains(*c) || c.is_control())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Names can't contain {bad}"),
        ));
    }
    let target = path.with_file_name(format!("{stem}.mp4"));
    if target == path {
        return Ok(target);
    }
    if target.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{stem}.mp4 already exists."),
        ));
    }
    fs::rename(path, &target)?;
    let muted = protocol::muted_audio_path(path);
    if muted.exists() {
        fs::rename(&muted, protocol::muted_audio_path(&target))?;
    }
    // A favorite stays a favorite under its new name.
    if let (Some(dir), Some(old), Some(new)) = (path.parent(), path.file_name(), target.file_name())
    {
        let (old, new) = (
            old.to_string_lossy().into_owned(),
            new.to_string_lossy().into_owned(),
        );
        update_favorites(dir, |favorites| {
            if favorites.remove(&old) {
                favorites.insert(new);
            }
        })?;
    }
    Ok(target)
}

/// A free name next to the clip for a copy made from it, e.g. `clip_trim.mp4`, `clip_trim2.mp4`.
pub fn sibling_path(path: &Path, suffix: &str) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut candidate = path.with_file_name(format!("{stem}_{suffix}.mp4"));
    let mut n = 2;
    while candidate.exists() {
        candidate = path.with_file_name(format!("{stem}_{suffix}{n}.mp4"));
        n += 1;
    }
    candidate
}

/// Puts the file on the clipboard the way Explorer's Copy does, so it pastes into Discord,
/// chat apps and folders.
pub fn copy_to_clipboard(path: &Path) -> io::Result<()> {
    let list = wide(path, 2);
    let header = size_of::<DROPFILES>();
    let size = header + list.len() * 2;
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size)?;
        let data = GlobalLock(memory).cast::<u8>();
        if data.is_null() {
            let error = io::Error::last_os_error();
            let _ = GlobalFree(Some(memory));
            return Err(error);
        }
        data.cast::<DROPFILES>().write_unaligned(DROPFILES {
            pFiles: header as u32,
            pt: POINT::default(),
            fNC: false.into(),
            fWide: true.into(),
        });
        std::ptr::copy_nonoverlapping(list.as_ptr().cast::<u8>(), data.add(header), list.len() * 2);
        // Reports an "error" once the lock count reaches zero, which is the expected outcome.
        let _ = GlobalUnlock(memory);

        // Another app may hold the clipboard for a moment.
        let mut opened = OpenClipboard(None);
        for _ in 0..10 {
            if opened.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            opened = OpenClipboard(None);
        }
        if let Err(e) = opened {
            let _ = GlobalFree(Some(memory));
            return Err(e.into());
        }
        let result = EmptyClipboard()
            .and_then(|()| SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(memory.0))));
        let _ = CloseClipboard();
        if let Err(e) = result {
            // The clipboard only takes ownership of the memory on success.
            let _ = GlobalFree(Some(memory));
            return Err(e.into());
        }
    }
    Ok(())
}

/// Whether Windows starts the recorder at sign-in.
pub fn autostart_enabled() -> bool {
    let mut size = 0u32;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            &HSTRING::from(RUN_VALUE),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    }
    .is_ok()
}

pub fn set_autostart(enabled: bool) -> io::Result<()> {
    let key = HSTRING::from(RUN_KEY);
    let name = HSTRING::from(RUN_VALUE);
    let result = if enabled {
        let command = format!("\"{}\"", recorder_path()?.display());
        let data: Vec<u16> = command.encode_utf16().chain([0]).collect();
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &key,
                &name,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            )
        }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key, &name) }
    };
    result.ok().map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(25 * 1024 * 1024), "25.0 MB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn labels_days_relative_to_today() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let day = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
        assert_eq!(day_label(today, today), "Today");
        assert_eq!(day_label(day(11, 30), today), "Yesterday");
        assert_eq!(day_label(day(11, 28), today), "Saturday");
        assert_eq!(day_label(day(11, 2), today), "November 2");
        assert_eq!(
            day_label(NaiveDate::from_ymd_opt(2025, 7, 4).unwrap(), today),
            "July 4, 2025"
        );
    }

    #[test]
    fn formats_durations_and_track_names() {
        assert_eq!(format_duration(22.4), "0:22");
        assert_eq!(format_duration(605.0), "10:05");
        assert_eq!(track_label("SoundHandler", 0), "Audio 1");
        assert_eq!(track_label("Microphone", 2), "Microphone");
    }

    #[test]
    fn search_matches_names_case_insensitively() {
        let clip = Clip {
            path: PathBuf::from("Clutch 1v3.mp4"),
            name: "Clutch 1v3.mp4".into(),
            modified: SystemTime::UNIX_EPOCH,
            size: 0,
        };
        assert!(clip.matches(""));
        assert!(clip.matches("CLUTCH"));
        assert!(!clip.matches("ragdoll"));
        assert_eq!(clip.title(), "Clutch 1v3");
    }

    #[test]
    fn generated_names_show_game_and_time() {
        let clip = |name: &str| Clip {
            path: PathBuf::from(name),
            name: name.into(),
            modified: SystemTime::UNIX_EPOCH,
            size: 0,
        };
        let game = clip("Fortnite_2026-11-30_21-14-02.mp4");
        assert_eq!(game.display_title(), "Fortnite · 21:14");
        assert_eq!(game.game().as_deref(), Some("Fortnite"));
        assert!(game.matches("fortnite"));
        assert_eq!(
            clip("ClipDat_2026-11-30_09-05-59_2.mp4").display_title(),
            "Clip · 09:05"
        );
        assert_eq!(clip("Clutch 1v3.mp4").display_title(), "Clutch 1v3");
        assert_eq!(clip("Clutch 1v3.mp4").game(), None);
    }

    #[test]
    fn parses_typed_times() {
        assert_eq!(parse_time("1:05.5"), Some(65.5));
        assert_eq!(parse_time(" 12.25 "), Some(12.25));
        assert_eq!(parse_time("1:00:01"), Some(3601.0));
        assert_eq!(parse_time("abc"), None);
        assert_eq!(parse_time("-3"), None);
    }

    #[test]
    fn favorites_follow_renames_and_deletes() {
        let dir = std::env::temp_dir().join(format!("clipdat-favorites-ui-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("a.mp4");
        fs::write(&clip, b"x").unwrap();
        set_favorite(&clip, true).unwrap();
        let renamed = rename(&clip, "b").unwrap();
        let favorites = protocol::load_favorites(&dir).unwrap();
        assert!(favorites.contains("b.mp4") && !favorites.contains("a.mp4"));
        set_favorite(&renamed, false).unwrap();
        assert!(protocol::load_favorites(&dir).unwrap().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn formats_times() {
        assert_eq!(format_time(0.0), "0:00.0");
        assert_eq!(format_time(65.34), "1:05.3");
    }

    #[test]
    fn rename_keeps_extension_and_rejects_bad_names() {
        let dir = std::env::temp_dir().join(format!("clipdat-rename-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let original = dir.join("ClipDat_1.mp4");
        fs::write(&original, b"x").unwrap();
        fs::write(dir.join("taken.mp4"), b"y").unwrap();

        assert!(rename(&original, "  ").is_err());
        assert!(rename(&original, "a/b").is_err());
        assert_eq!(
            rename(&original, "taken").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let renamed = rename(&original, "Big play.MP4").unwrap();
        assert_eq!(renamed, dir.join("Big play.mp4"));
        assert!(renamed.exists() && !original.exists());
        assert_eq!(
            sibling_path(&renamed, "trim"),
            dir.join("Big play_trim.mp4")
        );
        fs::write(dir.join("Big play_trim.mp4"), b"z").unwrap();
        assert_eq!(
            sibling_path(&renamed, "trim"),
            dir.join("Big play_trim2.mp4")
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
