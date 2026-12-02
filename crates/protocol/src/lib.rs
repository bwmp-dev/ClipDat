use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const PIPE_NAME: &str = r"\\.\pipe\clipdat";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub replay_seconds: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Encoded height; `None` keeps the monitor's native resolution.
    pub output_height: Option<u32>,
    pub monitor: u32,
    pub codec: VideoCodec,
    /// Games and apps recorded automatically while they run; the monitor is recorded otherwise.
    /// The focused one wins when several run, then the first in this order.
    #[serde(alias = "window", deserialize_with = "games_or_legacy_window")]
    pub games: Vec<WindowTarget>,
    pub capture_system_audio: bool,
    pub capture_mic: bool,
    /// Endpoint ID of the microphone to record; `None` follows the Windows default.
    pub mic_device: Option<String>,
    pub mic_volume: f32,
    /// Adds the desktop audio and the microphone as their own tracks after the mixed one.
    pub separate_audio_tracks: bool,
    pub hotkey: String,
    /// Save a clip when one of `voice_phrases` is heard.
    pub voice_clip: bool,
    pub voice_phrases: Vec<VoicePhrase>,
    /// Endpoint ID of the microphone voice phrases are heard on; `None` uses `mic_device`.
    pub voice_device: Option<String>,
    pub notify_on_save: bool,
    /// Delete the oldest clips that aren't favorites once the folder passes this size, in GB.
    pub cleanup_max_gb: Option<u32>,
    /// Delete clips that aren't favorites once they are older than this many days.
    pub cleanup_max_days: Option<u32>,
    pub clips_dir: PathBuf,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub const ALL: [VideoCodec; 3] = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];

    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Av1 => "AV1",
        }
    }
}

/// A spoken phrase that saves a clip; `seconds` overrides the replay length for that phrase.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct VoicePhrase {
    pub phrase: String,
    pub seconds: Option<u32>,
}

impl VoicePhrase {
    pub fn new(phrase: &str) -> Self {
        Self {
            phrase: phrase.into(),
            seconds: None,
        }
    }
}

// Configs written before phrases had lengths store them as plain strings; both forms are accepted
// so those files keep loading.
impl<'de> Deserialize<'de> for VoicePhrase {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Text(String),
            Full {
                phrase: String,
                #[serde(default)]
                seconds: Option<u32>,
            },
        }
        Ok(match Stored::deserialize(deserializer)? {
            Stored::Text(phrase) => Self {
                phrase,
                seconds: None,
            },
            Stored::Full { phrase, seconds } => Self { phrase, seconds },
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            replay_seconds: 30,
            fps: 60,
            bitrate_kbps: 20_000,
            output_height: None,
            monitor: 0,
            codec: VideoCodec::H264,
            games: Vec::new(),
            capture_system_audio: true,
            capture_mic: false,
            mic_device: None,
            mic_volume: 1.0,
            separate_audio_tracks: false,
            hotkey: "Alt+F10".into(),
            voice_clip: false,
            voice_phrases: vec![VoicePhrase::new("clip that"), VoicePhrase::new("clip it")],
            voice_device: None,
            notify_on_save: true,
            cleanup_max_gb: None,
            cleanup_max_days: None,
            clips_dir: default_clips_dir(),
        }
    }
}

pub const REPLAY_SECONDS: RangeInclusive<u32> = 5..=600;
pub const FPS: RangeInclusive<u32> = 10..=240;
pub const BITRATE_KBPS: RangeInclusive<u32> = 1_000..=150_000;
pub const OUTPUT_HEIGHT: RangeInclusive<u32> = 240..=4320;
pub const MIC_VOLUME: RangeInclusive<f32> = 0.0..=2.0;
pub const MAX_VOICE_PHRASE_CHARS: usize = 60;
pub const CLEANUP_MAX_GB: RangeInclusive<u32> = 1..=100_000;
/// Names of the tracks holding one audio source alone; the clip manager mutes sources by them.
pub const DESKTOP_AUDIO_TRACK: &str = "Desktop audio";
pub const MIC_TRACK: &str = "Microphone";
pub const CLEANUP_MAX_DAYS: RangeInclusive<u32> = 1..=3650;

impl Config {
    /// Checks ranges shared by the UI and recorder. The recorder additionally validates the hotkey's keys.
    pub fn validate(&self) -> Result<(), String> {
        fn check<T: PartialOrd + std::fmt::Display>(
            name: &str,
            value: T,
            range: RangeInclusive<T>,
        ) -> Result<(), String> {
            if range.contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "{name} must be between {} and {}",
                    range.start(),
                    range.end()
                ))
            }
        }
        check("Replay length", self.replay_seconds, REPLAY_SECONDS)?;
        check("Frame rate", self.fps, FPS)?;
        check("Bitrate", self.bitrate_kbps, BITRATE_KBPS)?;
        if let Some(height) = self.output_height {
            check("Output height", height, OUTPUT_HEIGHT)?;
        }
        check("Mic volume", self.mic_volume, MIC_VOLUME)?;
        for game in &self.games {
            if game.executable.trim().is_empty() {
                return Err("Games need an executable name".into());
            }
            if let Some(quality) = &game.quality {
                let title = &game.title;
                check(&format!("Game frame rate for {title}"), quality.fps, FPS)?;
                check(
                    &format!("Game bitrate for {title}"),
                    quality.bitrate_kbps,
                    BITRATE_KBPS,
                )?;
                if let Some(height) = quality.output_height {
                    check(
                        &format!("Game output height for {title}"),
                        height,
                        OUTPUT_HEIGHT,
                    )?;
                }
            }
        }
        if self.hotkey.trim().is_empty() {
            return Err("Hotkey can't be empty".into());
        }
        if self.voice_clip
            && self
                .voice_phrases
                .iter()
                .all(|p| p.phrase.trim().is_empty())
        {
            return Err("Add at least one voice phrase".into());
        }
        for phrase in &self.voice_phrases {
            let text = phrase.phrase.trim();
            if text.chars().count() > MAX_VOICE_PHRASE_CHARS {
                return Err(format!(
                    "Voice phrase \"{text}\" is longer than {MAX_VOICE_PHRASE_CHARS} characters"
                ));
            }
            if let Some(seconds) = phrase.seconds
                && !(1..=self.replay_seconds).contains(&seconds)
            {
                return Err(format!(
                    "\"{text}\" can save between 1 and {} seconds, the replay length",
                    self.replay_seconds
                ));
            }
        }
        if let Some(gb) = self.cleanup_max_gb {
            check("Folder size limit", gb, CLEANUP_MAX_GB)?;
        }
        if let Some(days) = self.cleanup_max_days {
            check("Age limit", days, CLEANUP_MAX_DAYS)?;
        }
        if self.clips_dir.as_os_str().is_empty() {
            return Err("Clips folder can't be empty".into());
        }
        Ok(())
    }

    /// The listed game with this executable, matched case-insensitively.
    pub fn game(&self, executable: &str) -> Option<&WindowTarget> {
        self.games
            .iter()
            .find(|g| g.executable.eq_ignore_ascii_case(executable))
    }
}

// Configs written before the games list stored one optional `window`; it becomes a one-game list.
fn games_or_legacy_window<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<WindowTarget>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Stored {
        List(Vec<WindowTarget>),
        Single(Option<WindowTarget>),
    }
    Ok(match Stored::deserialize(deserializer)? {
        Stored::List(games) => games,
        Stored::Single(game) => game.into_iter().collect(),
    })
}

/// What the recorder captures. `Auto` follows [`Config::games`]; the others override it until
/// changed or the recorder restarts.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub enum SourceChoice {
    #[default]
    Auto,
    Monitor,
    /// The largest window of this executable, or the monitor while it isn't running.
    Window(WindowTarget),
}

/// Identifies a game or app by its executable, so the target survives it restarting.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WindowTarget {
    /// File name such as `cs2.exe`, matched case-insensitively.
    pub executable: String,
    /// Window title when the target was chosen; for display only.
    pub title: String,
    /// Used instead of the main frame rate, bitrate and resolution while this game is recorded.
    #[serde(default)]
    pub quality: Option<Quality>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quality {
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub output_height: Option<u32>,
}

/// Name prefix of clips recorded while no game was being captured.
pub const DEFAULT_CLIP_PREFIX: &str = "ClipDat";

/// File stem for a new clip: `<game or ClipDat>_YYYY-MM-DD_HH-MM-SS`.
pub fn clip_stem(game: Option<&str>, date: [u16; 3], time: [u16; 3]) -> String {
    let prefix = game
        .map(file_safe)
        .filter(|g| !g.is_empty())
        .unwrap_or_else(|| DEFAULT_CLIP_PREFIX.to_string());
    format!(
        "{prefix}_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        date[0], date[1], date[2], time[0], time[1], time[2]
    )
}

/// Keeps a game title usable in a file name: drops characters Windows forbids and trims.
fn file_safe(title: &str) -> String {
    let kept: String = title
        .chars()
        .filter(|c| !"\\/:*?\"<>|".contains(*c) && !c.is_control())
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A clip name that ClipDat generated, as opposed to one the user typed.
#[derive(Debug, PartialEq, Eq)]
pub struct AutoName {
    /// The recorded game, or `None` for monitor recordings.
    pub game: Option<String>,
    pub hour: u16,
    pub minute: u16,
}

/// Recognises stems made by [`clip_stem`], including the `_2`, `_3` suffixes added for duplicates.
pub fn parse_clip_stem(stem: &str) -> Option<AutoName> {
    let stem = match stem.rsplit_once('_') {
        Some((head, n))
            if !n.is_empty() && n.len() <= 3 && n.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => stem,
    };
    let (rest, time) = stem.rsplit_once('_')?;
    let (prefix, date) = rest.rsplit_once('_')?;
    let digits = |part: &str, lengths: &[usize]| -> Option<Vec<u16>> {
        let pieces: Vec<&str> = part.split('-').collect();
        (pieces.len() == lengths.len()
            && pieces
                .iter()
                .zip(lengths)
                .all(|(p, &n)| p.len() == n && p.bytes().all(|b| b.is_ascii_digit())))
        .then(|| pieces.iter().map(|p| p.parse().unwrap_or(0)).collect())
    };
    digits(date, &[4, 2, 2])?;
    let time = digits(time, &[2, 2, 2])?;
    if prefix.is_empty() {
        return None;
    }
    Some(AutoName {
        game: (prefix != DEFAULT_CLIP_PREFIX).then(|| prefix.to_string()),
        hour: time[0],
        minute: time[1],
    })
}

const FAVORITES_FILE: &str = ".clipdat-favorites.json";

#[derive(Serialize, Deserialize, Default)]
struct FavoritesFile {
    favorites: Vec<String>,
}

/// File names of favorite clips in `dir`. Favorites are never removed by automatic cleanup.
pub fn load_favorites(dir: &Path) -> io::Result<HashSet<String>> {
    match fs::read_to_string(dir.join(FAVORITES_FILE)) {
        Ok(text) => serde_json::from_str::<FavoritesFile>(&text)
            .map(|file| file.favorites.into_iter().collect())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
        Err(e) => Err(e),
    }
}

pub fn save_favorites(dir: &Path, favorites: &HashSet<String>) -> io::Result<()> {
    let mut names: Vec<String> = favorites.iter().cloned().collect();
    names.sort();
    let text = serde_json::to_string_pretty(&FavoritesFile { favorites: names })
        .map_err(io::Error::other)?;
    fs::write(dir.join(FAVORITES_FILE), text)
}

const MUTED_AUDIO_DIR: &str = ".clipdat-muted";

/// Where a clip's original audio tracks are kept while some are muted (removed from the clip
/// file), so they can be put back. It travels with the clip on renames and deletes.
pub fn muted_audio_path(clip: &Path) -> PathBuf {
    clip.with_file_name(MUTED_AUDIO_DIR)
        .join(clip.file_name().unwrap_or_default())
}

fn default_clips_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Videos").join("ClipDat")
}

pub fn config_path() -> PathBuf {
    let appdata = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_default();
    appdata.join("ClipDat").join("config.json")
}

/// Missing config yields defaults; a malformed one is reported so the user's file is never silently replaced.
pub fn load_config() -> io::Result<Config> {
    match fs::read_to_string(config_path()) {
        Ok(text) => {
            serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e),
    }
}

pub fn save_config(config: &Config) -> io::Result<()> {
    let path = config_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(config).map_err(io::Error::other)?;
    fs::write(path, text)
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Request {
    Status,
    SaveClip,
    GetConfig,
    SetConfig(Box<Config>),
    /// Visible top-level windows that can be chosen as a capture target.
    ListWindows,
    /// Overrides what is recorded until changed or the recorder restarts.
    SetSource(SourceChoice),
    /// Names of the connected monitors, in the order `Config::monitor` indexes them.
    ListMonitors,
    /// Active recording devices, for choosing `mic_device` and `voice_device`.
    ListMicrophones,
    /// Checks that recording, the encoder, the microphone and voice clipping can work.
    Diagnostics,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum Response {
    Status(Status),
    ClipSaved(PathBuf),
    Config(Config),
    Windows(Vec<WindowTarget>),
    Monitors(Vec<String>),
    Microphones(Vec<AudioDevice>),
    Diagnostics(Vec<Check>),
    Ok,
    Error(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Status {
    pub recording: bool,
    /// What is being recorded right now, e.g. `cs2.exe` or `Monitor 1`.
    pub source: String,
    /// Name of the game or app being recorded; `None` while recording the monitor.
    pub game: Option<String>,
    pub choice: SourceChoice,
    pub buffered_seconds: f32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub last_clip: Option<PathBuf>,
    pub error: Option<String>,
    /// The most recent phrase the voice recognizer heard, for checking the microphone setup.
    pub last_heard: Option<HeardPhrase>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HeardPhrase {
    pub text: String,
    /// Whether it was confident enough to save a clip.
    pub accepted: bool,
    /// Local time it was heard, `HH:MM:SS`.
    pub at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    /// Windows endpoint ID, stable across restarts and reconnects.
    pub id: String,
    pub name: String,
}

impl Config {
    /// The microphone voice phrases are heard on: its own choice, else the recording microphone.
    pub fn voice_device(&self) -> Option<&str> {
        self.voice_device.as_deref().or(self.mic_device.as_deref())
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    /// What was found, or what to do about a failure.
    pub detail: String,
}

pub fn write_message<T: Serialize>(writer: &mut impl Write, message: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(message).map_err(io::Error::other)?;
    line.push(b'\n');
    writer.write_all(&line)?;
    writer.flush()
}

/// Returns `Ok(None)` when the peer closed the connection.
pub fn read_message<T: for<'de> Deserialize<'de>>(
    reader: &mut impl BufRead,
) -> io::Result<Option<T>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

const ERROR_PIPE_BUSY: i32 = 231;

fn connect() -> io::Result<File> {
    let mut attempts = 0;
    loop {
        match OpenOptions::new().read(true).write(true).open(PIPE_NAME) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 20 => {
                attempts += 1;
                thread::sleep(Duration::from_millis(25));
            }
            result => return result,
        }
    }
}

/// Sends one request to the running recorder. Fails with `NotFound` when the recorder is not running.
pub fn send(request: &Request) -> io::Result<Response> {
    let pipe = connect()?;
    let mut writer = pipe.try_clone()?;
    write_message(&mut writer, request)?;
    read_message(&mut BufReader::new(pipe))?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "recorder closed the connection",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_names_round_trip_with_game_titles() {
        let stem = clip_stem(Some("Counter-Strike: 2"), [2026, 11, 30], [21, 14, 2]);
        assert_eq!(stem, "Counter-Strike 2_2026-11-30_21-14-02");
        let parsed = parse_clip_stem(&stem).unwrap();
        assert_eq!(parsed.game.as_deref(), Some("Counter-Strike 2"));
        assert_eq!((parsed.hour, parsed.minute), (21, 14));
        let monitor = parse_clip_stem("ClipDat_2026-11-30_21-14-02_2").unwrap();
        assert_eq!(monitor.game, None);
        assert!(parse_clip_stem("Clutch 1v3").is_none());
        assert!(parse_clip_stem("my_clip_2026").is_none());
        assert_eq!(
            clip_stem(Some(" :: "), [2026, 1, 2], [3, 4, 5]),
            "ClipDat_2026-01-02_03-04-05"
        );
    }

    #[test]
    fn favorites_round_trip() {
        let dir = std::env::temp_dir().join(format!("clipdat-fav-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(load_favorites(&dir).unwrap().is_empty());
        let favorites: HashSet<String> = ["b.mp4".to_string(), "a.mp4".to_string()].into();
        save_favorites(&dir, &favorites).unwrap();
        assert_eq!(load_favorites(&dir).unwrap(), favorites);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn default_config_is_valid() {
        assert_eq!(Config::default().validate(), Ok(()));
    }

    #[test]
    fn out_of_range_values_are_rejected() {
        let bitrate = Config {
            bitrate_kbps: 200_000,
            ..Config::default()
        };
        assert!(bitrate.validate().unwrap_err().contains("Bitrate"));
        let height = Config {
            output_height: Some(100),
            ..Config::default()
        };
        assert!(height.validate().is_err());
        let window = Config {
            games: vec![WindowTarget {
                executable: " ".into(),
                title: String::new(),
                quality: None,
            }],
            ..Config::default()
        };
        assert!(window.validate().is_err());
        let hotkey = Config {
            hotkey: "  ".into(),
            ..Config::default()
        };
        assert!(hotkey.validate().is_err());
        let no_phrases = Config {
            voice_clip: true,
            voice_phrases: vec![VoicePhrase::new(" ")],
            ..Config::default()
        };
        assert!(no_phrases.validate().is_err());
        let long_phrase = Config {
            voice_phrases: vec![VoicePhrase::new(&"a".repeat(MAX_VOICE_PHRASE_CHARS + 1))],
            ..Config::default()
        };
        assert!(long_phrase.validate().is_err());
        let too_long_clip = Config {
            voice_phrases: vec![VoicePhrase {
                phrase: "clip the last minute".into(),
                seconds: Some(60),
            }],
            ..Config::default()
        };
        assert!(too_long_clip.validate().is_err());
        let game_fps = Config {
            games: vec![WindowTarget {
                executable: "game.exe".into(),
                title: "Game".into(),
                quality: Some(Quality {
                    fps: 500,
                    bitrate_kbps: 20_000,
                    output_height: None,
                }),
            }],
            ..Config::default()
        };
        assert_eq!(
            game_fps.validate(),
            Err("Game frame rate for Game must be between 10 and 240".into())
        );
    }

    #[test]
    fn voice_phrases_saved_as_plain_strings_still_load() {
        let config: Config = serde_json::from_str(
            r#"{"voice_phrases": ["clip that", {"phrase": "big clip", "seconds": 20}]}"#,
        )
        .unwrap();
        assert_eq!(config.voice_phrases[0], VoicePhrase::new("clip that"));
        assert_eq!(config.voice_phrases[1].seconds, Some(20));
    }

    #[test]
    fn single_window_target_becomes_a_games_list() {
        let config: Config =
            serde_json::from_str(r#"{"window": {"executable": "cs2.exe", "title": "CS2"}}"#)
                .unwrap();
        assert_eq!(config.games.len(), 1);
        assert_eq!(config.game("CS2.EXE").unwrap().title, "CS2");
        let none: Config = serde_json::from_str(r#"{"window": null}"#).unwrap();
        assert!(none.games.is_empty());
        let round_trip: Config =
            serde_json::from_str(&serde_json::to_string(&config).unwrap()).unwrap();
        assert_eq!(round_trip, config);
    }

    #[test]
    fn partial_config_file_falls_back_to_defaults() {
        let config: Config = serde_json::from_str(r#"{"fps": 30}"#).unwrap();
        assert_eq!(config.fps, 30);
        assert_eq!(config.replay_seconds, Config::default().replay_seconds);
    }
}
