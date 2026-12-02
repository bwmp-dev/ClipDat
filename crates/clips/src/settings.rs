use std::io;
use std::path::PathBuf;

use std::time::Duration;

use gpui::{
    AnyElement, App, AppContext, Context, ElementId, Entity, EventEmitter, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, Keystroke, ParentElement, Render, SharedString,
    Styled, Subscription, Task, Window, div, prelude::FluentBuilder as _, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable, StyledExt,
    button::{Button, ButtonGroup, ButtonVariants},
    h_flex,
    input::{Input, InputState},
    scroll::ScrollableElement,
    select::{SearchableVec, Select, SelectEvent, SelectItem, SelectState},
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName;
use protocol::{
    AudioDevice, Check, Config, HeardPhrase, Quality, Request, Response, VideoCodec, VoicePhrase,
    WindowTarget,
};

use crate::clips;
use crate::meter;

/// How often the microphone level meters refresh while visible.
const METER_INTERVAL: Duration = Duration::from_millis(100);

const OUTPUT_HEIGHTS: [(Option<u32>, &str); 3] =
    [(None, "Native"), (Some(1080), "1080p"), (Some(720), "720p")];

/// An open window in the "Add a game or app" picker; `value` is its lowercased executable.
#[derive(Clone)]
struct CaptureChoice {
    value: String,
    title: SharedString,
}

impl SelectItem for CaptureChoice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &String {
        &self.value
    }
}

/// A recording device choice; `value` is the endpoint ID, or `None` for the fallback option.
#[derive(Clone)]
struct DeviceChoice {
    value: Option<String>,
    title: SharedString,
}

impl SelectItem for DeviceChoice {
    type Value = Option<String>;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &Option<String> {
        &self.value
    }
}

/// The fallback option first, then connected devices; a saved device that is unplugged stays
/// selectable so the setting isn't silently lost.
fn device_choices(
    fallback: &str,
    devices: &[AudioDevice],
    current: Option<&str>,
) -> Vec<DeviceChoice> {
    let mut choices = vec![DeviceChoice {
        value: None,
        title: fallback.to_string().into(),
    }];
    choices.extend(devices.iter().map(|d| DeviceChoice {
        value: Some(d.id.clone()),
        title: d.name.clone().into(),
    }));
    if let Some(current) = current
        && !devices.iter().any(|d| d.id.eq_ignore_ascii_case(current))
    {
        choices.push(DeviceChoice {
            value: Some(current.to_string()),
            title: "Saved microphone – not connected".into(),
        });
    }
    choices
}

#[derive(Clone)]
struct MonitorChoice {
    index: u32,
    title: SharedString,
}

impl SelectItem for MonitorChoice {
    type Value = u32;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &u32 {
        &self.index
    }
}

/// Open windows that aren't in the games list yet.
fn capture_choices(windows: &[WindowTarget], listed: &[GameRow]) -> Vec<CaptureChoice> {
    windows
        .iter()
        .filter(|w| {
            !listed
                .iter()
                .any(|g| g.target.executable.eq_ignore_ascii_case(&w.executable))
        })
        .map(|w| CaptureChoice {
            value: w.executable.to_lowercase(),
            title: format!("{} ({})", w.title, w.executable).into(),
        })
        .collect()
}

/// The saved monitor stays selectable even when it's unplugged or the recorder isn't running.
fn monitor_choices(names: &[String], current: u32) -> Vec<MonitorChoice> {
    let mut choices: Vec<MonitorChoice> = (0u32..)
        .zip(names)
        .map(|(index, name)| MonitorChoice {
            index,
            title: name.clone().into(),
        })
        .collect();
    if current as usize >= names.len() {
        choices.push(MonitorChoice {
            index: current,
            title: format!("Monitor {}", current + 1).into(),
        });
    }
    choices
}

/// A level bar for a microphone; square-root scaling makes speech visible, not just shouts.
fn level_meter(level: f32, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_2()
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Input level"),
        )
        .child(
            div()
                .flex_1()
                .h(px(6.))
                .rounded_full()
                .bg(cx.theme().muted)
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(relative(level.clamp(0.0, 1.0).sqrt()))
                        .bg(cx.theme().success),
                ),
        )
}

/// The hotkey text for a key press, in the form the recorder parses (e.g. `Ctrl+Shift+F9`).
fn hotkey_text(stroke: &Keystroke) -> Option<String> {
    let key = match stroke.key.as_str() {
        f if f.len() > 1
            && f.starts_with('f')
            && f[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)) =>
        {
            f.to_uppercase()
        }
        k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => k.to_uppercase(),
        "space" => "Space".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "insert" => "Insert".into(),
        "delete" => "Delete".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        "pause" => "Pause".into(),
        _ => return None,
    };
    let modifiers = &stroke.modifiers;
    let mut parts = Vec::new();
    if modifiers.control {
        parts.push("Ctrl".to_string());
    }
    if modifiers.alt {
        parts.push("Alt".to_string());
    }
    if modifiers.shift {
        parts.push("Shift".to_string());
    }
    if modifiers.platform {
        parts.push("Win".to_string());
    }
    parts.push(key);
    Some(parts.join("+"))
}

fn codec_hint(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "Plays everywhere, including Discord embeds and older phones.",
        VideoCodec::Hevc => {
            "About 40% smaller. Needs HEVC support to play; Discord may not embed it."
        }
        VideoCodec::Av1 => "About 50% smaller. Plays in browsers and Discord; older devices can't.",
    }
}

/// One entry of the games list. `target.quality` is ignored; the fields below replace it.
struct GameRow {
    target: WindowTarget,
    custom_quality: bool,
    fps: Entity<InputState>,
    bitrate_kbps: Entity<InputState>,
    output_height: Option<u32>,
}

/// Text fields of one voice phrase row.
struct PhraseRow {
    phrase: Entity<InputState>,
    seconds: Entity<InputState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsSection {
    Capture,
    Audio,
    Saving,
    Voice,
    Startup,
    System,
}

impl SettingsSection {
    const ALL: [SettingsSection; 6] = [
        SettingsSection::Capture,
        SettingsSection::Audio,
        SettingsSection::Saving,
        SettingsSection::Voice,
        SettingsSection::Startup,
        SettingsSection::System,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsSection::Capture => "Capture",
            SettingsSection::Audio => "Audio",
            SettingsSection::Saving => "Saving",
            SettingsSection::Voice => "Voice",
            SettingsSection::Startup => "Startup",
            SettingsSection::System => "System check",
        }
    }

    fn description(self) -> &'static str {
        match self {
            SettingsSection::Capture => "What gets recorded, and at what quality.",
            SettingsSection::Audio => "Which sounds end up in your clips.",
            SettingsSection::Saving => "How much is kept, and how you save it.",
            SettingsSection::Voice => "Save clips hands-free by saying a phrase.",
            SettingsSection::Startup => "How ClipDat starts with Windows.",
            SettingsSection::System => "Make sure recording works on this PC.",
        }
    }

    fn icon(self) -> IconName {
        match self {
            SettingsSection::Capture => IconName::Monitor,
            SettingsSection::Audio => IconName::Volume2,
            SettingsSection::Saving => IconName::HardDrive,
            SettingsSection::Voice => IconName::Mic,
            SettingsSection::Startup => IconName::Power,
            SettingsSection::System => IconName::ShieldCheck,
        }
    }
}

pub enum SettingsEvent {
    ConfigChanged(Box<Config>),
    ChecksChanged {
        failed: usize,
    },
    /// No config file existed yet, so this is the first time ClipDat runs.
    FirstRun,
    /// The user asked to go back to the clip library.
    Close,
}

enum Message {
    Success(SharedString),
    Error(SharedString),
}

pub struct SettingsPanel {
    base: Option<Config>,
    replay_seconds: Entity<InputState>,
    fps: Entity<InputState>,
    bitrate_kbps: Entity<InputState>,
    mic_volume: Entity<InputState>,
    hotkey: Entity<InputState>,
    clips_dir: Entity<InputState>,
    output_height: Option<u32>,
    codec: VideoCodec,
    monitor: u32,
    monitors: Vec<String>,
    games: Vec<GameRow>,
    windows: Vec<WindowTarget>,
    windows_note: Option<SharedString>,
    capture: Entity<SelectState<SearchableVec<CaptureChoice>>>,
    monitor_select: Entity<SelectState<SearchableVec<MonitorChoice>>>,
    microphones: Vec<AudioDevice>,
    mic_device: Option<String>,
    voice_device: Option<String>,
    mic_select: Entity<SelectState<SearchableVec<DeviceChoice>>>,
    voice_select: Entity<SelectState<SearchableVec<DeviceChoice>>>,
    capture_system_audio: bool,
    capture_mic: bool,
    separate_audio_tracks: bool,
    notify_on_save: bool,
    voice_clip: bool,
    cleanup_size: bool,
    cleanup_age: bool,
    cleanup_gb: Entity<InputState>,
    cleanup_days: Entity<InputState>,
    /// Waiting for a key combination to use as the save hotkey.
    recording_hotkey: bool,
    hotkey_focus: FocusHandle,
    mic_level: f32,
    voice_level: f32,
    visible: bool,
    last_heard: Option<HeardPhrase>,
    /// The field the last validation error was about, shown under that row.
    invalid: Option<(&'static str, SharedString)>,
    _meter: Task<()>,
    phrases: Vec<PhraseRow>,
    autostart: bool,
    checks: Option<Vec<Check>>,
    checks_note: Option<SharedString>,
    checking: bool,
    applying: bool,
    message: Option<Message>,
    section: SettingsSection,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsEvent> for SettingsPanel {}

impl SettingsPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.spawn_in(window, async move |this, cx| {
            let first_run = !protocol::config_path().exists();
            let (config, warning) = cx.background_spawn(async { load_current_config() }).await;
            this.update_in(cx, |panel, window, cx| {
                panel.load(config, warning, window, cx);
                if first_run {
                    cx.emit(SettingsEvent::FirstRun);
                }
            })
        })
        .detach();

        let input =
            |window: &mut Window, cx: &mut Context<Self>| cx.new(|cx| InputState::new(window, cx));
        let capture = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
        });
        let monitor_select =
            cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx));
        let device_select = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
            })
        };
        let mic_select = device_select(window, cx);
        let voice_select = device_select(window, cx);
        let subscriptions = vec![
            cx.subscribe(
                &mic_select,
                |this, _, event: &SelectEvent<SearchableVec<DeviceChoice>>, cx| {
                    if let SelectEvent::Confirm(Some(value)) = event {
                        this.mic_device = value.clone();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe(
                &voice_select,
                |this, _, event: &SelectEvent<SearchableVec<DeviceChoice>>, cx| {
                    if let SelectEvent::Confirm(Some(value)) = event {
                        this.voice_device = value.clone();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &capture,
                window,
                |this, _, event: &SelectEvent<SearchableVec<CaptureChoice>>, window, cx| {
                    let SelectEvent::Confirm(Some(key)) = event else {
                        return;
                    };
                    let picked = this
                        .windows
                        .iter()
                        .find(|t| t.executable.eq_ignore_ascii_case(key))
                        .cloned();
                    if let Some(target) = picked {
                        let defaults = this.base_quality(cx);
                        this.add_game(target, defaults, window, cx);
                    }
                    this.rebuild_capture_choices(window, cx);
                    cx.notify();
                },
            ),
            cx.subscribe(
                &monitor_select,
                |this, _, event: &SelectEvent<SearchableVec<MonitorChoice>>, cx| {
                    if let SelectEvent::Confirm(Some(index)) = event {
                        this.monitor = *index;
                        cx.notify();
                    }
                },
            ),
        ];
        Self {
            base: None,
            replay_seconds: input(window, cx),
            fps: input(window, cx),
            bitrate_kbps: input(window, cx),
            mic_volume: input(window, cx),
            hotkey: input(window, cx),
            clips_dir: input(window, cx),
            output_height: None,
            codec: VideoCodec::H264,
            monitor: 0,
            monitors: Vec::new(),
            games: Vec::new(),
            windows: Vec::new(),
            windows_note: None,
            capture,
            monitor_select,
            microphones: Vec::new(),
            mic_device: None,
            voice_device: None,
            mic_select,
            voice_select,
            capture_system_audio: false,
            capture_mic: false,
            separate_audio_tracks: false,
            notify_on_save: true,
            voice_clip: false,
            cleanup_size: false,
            cleanup_age: false,
            cleanup_gb: input(window, cx),
            cleanup_days: input(window, cx),
            recording_hotkey: false,
            hotkey_focus: cx.focus_handle(),
            mic_level: 0.0,
            voice_level: 0.0,
            visible: false,
            last_heard: None,
            invalid: None,
            _meter: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(METER_INTERVAL).await;
                    let devices = this.update(cx, |panel, _| panel.metered_devices()).ok();
                    let Some(devices) = devices else {
                        break;
                    };
                    let Some((mic, voice)) = devices else {
                        continue;
                    };
                    let levels = cx
                        .background_spawn(async move {
                            let mic_level = meter::peak(mic.as_deref()).unwrap_or(0.0);
                            let voice_level = match voice {
                                Some(voice) => meter::peak(voice.as_deref()).unwrap_or(0.0),
                                None => mic_level,
                            };
                            (mic_level, voice_level)
                        })
                        .await;
                    let shown = this.update(cx, |panel, cx| {
                        (panel.mic_level, panel.voice_level) = levels;
                        cx.notify();
                    });
                    if shown.is_err() {
                        break;
                    }
                }
            }),
            phrases: Vec::new(),
            autostart: clips::autostart_enabled(),
            checks: None,
            checks_note: None,
            checking: false,
            applying: false,
            message: None,
            section: SettingsSection::Capture,
            _subscriptions: subscriptions,
        }
    }

    /// Called when the settings page is shown or hidden, so level meters only poll while visible.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    pub fn set_last_heard(&mut self, heard: Option<HeardPhrase>, cx: &mut Context<Self>) {
        if self.last_heard != heard {
            self.last_heard = heard;
            cx.notify();
        }
    }

    /// The devices to meter right now: the recording mic, and the voice mic when it differs.
    /// `None` when no meter is on screen.
    fn metered_devices(&self) -> Option<(Option<String>, Option<Option<String>>)> {
        if !self.visible {
            return None;
        }
        match self.section {
            SettingsSection::Audio => Some((self.mic_device.clone(), None)),
            SettingsSection::Voice if self.voice_clip => {
                let voice = self
                    .voice_device
                    .clone()
                    .or_else(|| self.mic_device.clone());
                Some((self.mic_device.clone(), Some(voice)))
            }
            _ => None,
        }
    }

    fn start_hotkey_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.recording_hotkey = !self.recording_hotkey;
        if self.recording_hotkey {
            window.focus(&self.hotkey_focus, cx);
        }
        cx.notify();
    }

    fn capture_hotkey(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.recording_hotkey {
            return;
        }
        cx.stop_propagation();
        let stroke = &event.keystroke;
        if stroke.key == "escape" {
            self.recording_hotkey = false;
            cx.notify();
            return;
        }
        // Modifier keys alone arrive first; wait for the key they go with.
        if matches!(
            stroke.key.as_str(),
            "shift" | "control" | "alt" | "platform" | "function"
        ) {
            return;
        }
        match hotkey_text(stroke) {
            Some(text) => {
                self.hotkey
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                self.invalid = None;
            }
            None => {
                self.invalid = Some((
                    "Save hotkey",
                    format!("{} can't be used in a hotkey.", stroke.key).into(),
                ))
            }
        }
        self.recording_hotkey = false;
        cx.notify();
    }

    pub fn show_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        self.section = section;
        cx.notify();
    }

    /// Whether the form differs from the applied config; an unparsable field counts as a change.
    pub fn is_dirty(&self, cx: &App) -> bool {
        match (&self.base, self.read_form(cx)) {
            (Some(base), Ok(form)) => *base != form,
            (Some(_), Err(_)) => true,
            (None, _) => false,
        }
    }

    fn revert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(base) = self.base.clone() {
            self.load(base, None, window, cx);
        }
    }

    fn rebuild_capture_choices(&self, window: &mut Window, cx: &mut Context<Self>) {
        let choices = capture_choices(&self.windows, &self.games);
        self.capture.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(choices), window, cx);
            state.set_selected_index(None, window, cx);
        });
        let monitors = monitor_choices(&self.monitors, self.monitor);
        let monitor = self.monitor;
        self.monitor_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(monitors), window, cx);
            state.set_selected_value(&monitor, window, cx);
        });
        for (select, fallback, current) in [
            (&self.mic_select, "Windows default", self.mic_device.clone()),
            (
                &self.voice_select,
                "Same as recording microphone",
                self.voice_device.clone(),
            ),
        ] {
            let choices = device_choices(fallback, &self.microphones, current.as_deref());
            select.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(choices), window, cx);
                state.set_selected_value(&current, window, cx);
            });
        }
    }

    /// Asks the recorder for open windows, monitors and microphones.
    fn refresh_sources(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let (windows, monitors, microphones) = cx
                .background_spawn(async {
                    (
                        protocol::send(&Request::ListWindows),
                        protocol::send(&Request::ListMonitors),
                        protocol::send(&Request::ListMicrophones),
                    )
                })
                .await;
            this.update_in(cx, |panel, window, cx| {
                (panel.windows, panel.windows_note) = match windows {
                    Ok(Response::Windows(windows)) => (windows, None),
                    Ok(Response::Error(e)) => (Vec::new(), Some(e.into())),
                    Ok(other) => (
                        Vec::new(),
                        Some(format!("Unexpected response {other:?}").into()),
                    ),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (
                        Vec::new(),
                        Some("Start the recorder to list open windows and monitors.".into()),
                    ),
                    Err(e) => (
                        Vec::new(),
                        Some(format!("Couldn't list windows: {e}").into()),
                    ),
                };
                if let Ok(Response::Monitors(monitors)) = monitors {
                    panel.monitors = monitors;
                }
                if let Ok(Response::Microphones(microphones)) = microphones {
                    panel.microphones = microphones;
                }
                panel.rebuild_capture_choices(window, cx);
                cx.notify();
            })
        })
        .detach();
    }

    fn run_checks(&mut self, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async { protocol::send(&Request::Diagnostics) })
                .await;
            this.update(cx, |panel, cx| {
                panel.checking = false;
                (panel.checks, panel.checks_note) = match result {
                    Ok(Response::Diagnostics(checks)) => (Some(checks), None),
                    Ok(Response::Error(e)) => (None, Some(e.into())),
                    Ok(other) => (None, Some(format!("Unexpected response {other:?}").into())),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        (None, Some("Start the recorder to check your setup.".into()))
                    }
                    Err(e) => (
                        None,
                        Some(format!("Couldn't reach the recorder: {e}").into()),
                    ),
                };
                let failed = panel
                    .checks
                    .as_ref()
                    .map_or(0, |checks| checks.iter().filter(|c| !c.ok).count());
                cx.emit(SettingsEvent::ChecksChanged { failed });
                cx.notify();
            })
        })
        .detach();
    }

    /// The main frame rate, bitrate and resolution as typed, which a game's custom quality starts from.
    fn base_quality(&self, cx: &App) -> Quality {
        let number = |state: &Entity<InputState>, fallback: u32| {
            state.read(cx).value().trim().parse().unwrap_or(fallback)
        };
        let defaults = Config::default();
        Quality {
            fps: number(&self.fps, defaults.fps),
            bitrate_kbps: number(&self.bitrate_kbps, defaults.bitrate_kbps),
            output_height: self.output_height,
        }
    }

    /// `defaults` fills the quality fields when the game has no quality of its own.
    fn add_game(
        &mut self,
        target: WindowTarget,
        defaults: Quality,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let quality = target.quality.unwrap_or(defaults);
        let number = |value: u32, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).default_value(value.to_string()))
        };
        self.games.push(GameRow {
            custom_quality: target.quality.is_some(),
            fps: number(quality.fps, window, cx),
            bitrate_kbps: number(quality.bitrate_kbps, window, cx),
            output_height: quality.output_height,
            target,
        });
    }

    fn add_phrase(&mut self, phrase: &VoicePhrase, window: &mut Window, cx: &mut Context<Self>) {
        let text = phrase.phrase.clone();
        let seconds = phrase.seconds.map(|s| s.to_string()).unwrap_or_default();
        self.phrases.push(PhraseRow {
            phrase: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("clip that")
                    .default_value(text)
            }),
            seconds: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Full")
                    .default_value(seconds)
            }),
        });
    }

    fn load(
        &mut self,
        config: Config,
        warning: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let set = |state: &Entity<InputState>,
                   value: String,
                   window: &mut Window,
                   cx: &mut Context<Self>| {
            state.update(cx, |state, cx| state.set_value(value, window, cx));
        };
        set(
            &self.replay_seconds,
            config.replay_seconds.to_string(),
            window,
            cx,
        );
        set(&self.fps, config.fps.to_string(), window, cx);
        set(
            &self.bitrate_kbps,
            config.bitrate_kbps.to_string(),
            window,
            cx,
        );
        set(
            &self.mic_volume,
            format!("{:.0}", config.mic_volume * 100.0),
            window,
            cx,
        );
        set(&self.hotkey, config.hotkey.clone(), window, cx);
        set(
            &self.clips_dir,
            config.clips_dir.display().to_string(),
            window,
            cx,
        );
        let game_defaults = Quality {
            fps: config.fps,
            bitrate_kbps: config.bitrate_kbps,
            output_height: config.output_height,
        };
        self.games.clear();
        for game in &config.games {
            self.add_game(game.clone(), game_defaults, window, cx);
        }
        self.output_height = config.output_height;
        self.codec = config.codec;
        self.monitor = config.monitor;
        self.mic_device = config.mic_device.clone();
        self.voice_device = config.voice_device.clone();
        self.rebuild_capture_choices(window, cx);
        self.refresh_sources(window, cx);
        self.capture_system_audio = config.capture_system_audio;
        self.capture_mic = config.capture_mic;
        self.separate_audio_tracks = config.separate_audio_tracks;
        self.notify_on_save = config.notify_on_save;
        self.voice_clip = config.voice_clip;
        self.cleanup_size = config.cleanup_max_gb.is_some();
        self.cleanup_age = config.cleanup_max_days.is_some();
        set(
            &self.cleanup_gb,
            config.cleanup_max_gb.unwrap_or(100).to_string(),
            window,
            cx,
        );
        set(
            &self.cleanup_days,
            config.cleanup_max_days.unwrap_or(30).to_string(),
            window,
            cx,
        );
        self.invalid = None;
        self.phrases.clear();
        for phrase in &config.voice_phrases {
            self.add_phrase(phrase, window, cx);
        }
        self.message = warning.map(|warning| Message::Error(warning.into()));
        self.base = Some(config.clone());
        self.run_checks(cx);
        cx.emit(SettingsEvent::ConfigChanged(Box::new(config)));
        cx.notify();
    }

    fn read_form(&self, cx: &App) -> Result<Config, String> {
        if self.base.is_none() {
            return Err("Settings are still loading.".into());
        }
        let text = |state: &Entity<InputState>| state.read(cx).value().trim().to_string();
        let number = |state: &Entity<InputState>, name: &str| {
            text(state)
                .parse::<u32>()
                .map_err(|_| format!("{name} must be a whole number."))
        };

        let mut games = Vec::new();
        for row in &self.games {
            let title = &row.target.title;
            let quality = if row.custom_quality {
                Some(Quality {
                    fps: number(&row.fps, &format!("Game frame rate for {title}"))?,
                    bitrate_kbps: number(&row.bitrate_kbps, &format!("Game bitrate for {title}"))?,
                    output_height: row.output_height,
                })
            } else {
                None
            };
            games.push(WindowTarget {
                quality,
                ..row.target.clone()
            });
        }
        let mut voice_phrases = Vec::new();
        for row in &self.phrases {
            let phrase = text(&row.phrase);
            if phrase.is_empty() {
                continue;
            }
            let seconds = text(&row.seconds);
            let seconds = if seconds.is_empty() {
                None
            } else {
                Some(seconds.parse::<u32>().map_err(|_| {
                    format!("The length for \"{phrase}\" must be a whole number of seconds.")
                })?)
            };
            voice_phrases.push(VoicePhrase { phrase, seconds });
        }

        let config = Config {
            replay_seconds: number(&self.replay_seconds, "Replay length")?,
            fps: number(&self.fps, "Frame rate")?,
            bitrate_kbps: number(&self.bitrate_kbps, "Bitrate")?,
            output_height: self.output_height,
            monitor: self.monitor,
            codec: self.codec,
            games,
            capture_system_audio: self.capture_system_audio,
            capture_mic: self.capture_mic,
            mic_device: self.mic_device.clone(),
            mic_volume: number(&self.mic_volume, "Mic volume")? as f32 / 100.0,
            separate_audio_tracks: self.separate_audio_tracks,
            hotkey: text(&self.hotkey),
            voice_clip: self.voice_clip,
            voice_phrases,
            voice_device: self.voice_device.clone(),
            notify_on_save: self.notify_on_save,
            cleanup_max_gb: if self.cleanup_size {
                Some(number(&self.cleanup_gb, "Folder size limit")?)
            } else {
                None
            },
            cleanup_max_days: if self.cleanup_age {
                Some(number(&self.cleanup_days, "Age limit")?)
            } else {
                None
            },
            clips_dir: PathBuf::from(text(&self.clips_dir)),
        };
        config.validate()?;
        Ok(config)
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        let config = match self.read_form(cx) {
            Ok(config) => config,
            Err(e) => {
                // Show the section holding the bad field, so the error isn't about something off screen.
                if let Some(section) = section_for_error(&e) {
                    self.section = section;
                }
                self.invalid = field_for_error(&e).map(|field| (field, e.clone().into()));
                self.message = Some(Message::Error(e.into()));
                cx.notify();
                return;
            }
        };
        self.applying = true;
        self.message = None;
        self.invalid = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move { apply_config(config) })
                .await;
            this.update(cx, |panel, cx| {
                panel.applying = false;
                match outcome {
                    Ok((config, note)) => {
                        panel.message = Some(Message::Success(note.into()));
                        panel.base = Some(config.clone());
                        cx.emit(SettingsEvent::ConfigChanged(Box::new(config)));
                        panel.run_checks(cx);
                    }
                    Err(e) => {
                        if let Some(section) = section_for_error(&e) {
                            panel.section = section;
                        }
                        panel.invalid = field_for_error(&e).map(|field| (field, e.clone().into()));
                        panel.message = Some(Message::Error(e.into()));
                    }
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn set_autostart(&mut self, enabled: bool, cx: &mut Context<Self>) {
        match clips::set_autostart(enabled) {
            Ok(()) => self.autostart = enabled,
            Err(e) => {
                self.message = Some(Message::Error(
                    format!("Couldn't change start with Windows: {e}").into(),
                ))
            }
        }
        cx.notify();
    }
}

/// Prefers the running recorder's live config; otherwise the saved file. The second value
/// is a warning for anything that went wrong along the way.
fn load_current_config() -> (Config, Option<String>) {
    let recorder_error = match protocol::send(&Request::GetConfig) {
        Ok(Response::Config(config)) => return (config, None),
        Ok(Response::Error(e)) => Some(e),
        Ok(other) => Some(format!("unexpected response {other:?}")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(e.to_string()),
    };
    match (protocol::load_config(), recorder_error) {
        (Ok(config), None) => (config, None),
        (Ok(config), Some(e)) => (
            config,
            Some(format!(
                "Couldn't read settings from the recorder ({e}). Showing the saved config file."
            )),
        ),
        (Err(e), _) => (
            Config::default(),
            Some(format!(
                "Couldn't read the config file ({e}). Showing defaults."
            )),
        ),
    }
}

fn apply_config(config: Config) -> Result<(Config, &'static str), String> {
    match protocol::send(&Request::SetConfig(Box::new(config.clone()))) {
        Ok(Response::Ok) => Ok((config, "Applied to the running recorder.")),
        Ok(Response::Config(applied)) => Ok((applied, "Applied to the running recorder.")),
        Ok(Response::Error(e)) => Err(e),
        Ok(other) => Err(format!("Unexpected response from the recorder: {other:?}")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => protocol::save_config(&config)
            .map(|()| (config, "Saved. The recorder will use it on its next start."))
            .map_err(|e| format!("Couldn't save the config file: {e}")),
        Err(e) => Err(format!("Couldn't reach the recorder: {e}")),
    }
}

/// The settings row a validation message is about; messages start with the field's name.
fn field_for_error(message: &str) -> Option<&'static str> {
    let message = message.to_lowercase();
    let starts = |prefix: &str| message.starts_with(prefix);
    Some(if starts("game") {
        "Games"
    } else if starts("replay length") {
        "Replay length"
    } else if starts("frame rate") {
        "Frame rate"
    } else if starts("bitrate") {
        "Bitrate"
    } else if starts("output height") {
        "Resolution"
    } else if starts("mic volume") {
        "Mic volume"
    } else if message.contains("hotkey") {
        "Save hotkey"
    } else if starts("clips folder") {
        "Clips folder"
    } else if starts("folder size limit") {
        "Limit folder size"
    } else if starts("age limit") {
        "Delete old clips"
    } else if message.contains("voice phrase")
        || starts("the length for")
        || message.starts_with('"')
    {
        "Phrases"
    } else {
        return None;
    })
}

/// The section holding the field a validation message names (messages start with the field label).
fn section_for_error(message: &str) -> Option<SettingsSection> {
    let message = message.to_lowercase();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| message.starts_with(p));
    if starts(&["replay length", "hotkey", "save hotkey", "clips folder"]) {
        Some(SettingsSection::Saving)
    } else if starts(&["mic volume"]) {
        Some(SettingsSection::Audio)
    } else if message.contains("voice phrase")
        || message.starts_with("the length for")
        || message.starts_with('"')
    {
        Some(SettingsSection::Voice)
    } else if starts(&["frame rate", "bitrate", "output height", "game"]) {
        Some(SettingsSection::Capture)
    } else {
        None
    }
}

fn label_block(
    label: impl Into<SharedString>,
    description: Option<SharedString>,
    cx: &App,
) -> impl IntoElement {
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(div().text_sm().font_medium().child(label.into()))
        .when_some(description, |this, description| {
            this.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(description),
            )
        })
}

impl SettingsPanel {
    /// A setting with its label and explanation on the left and the control on the right.
    fn row(
        &self,
        label: impl Into<SharedString>,
        description: Option<SharedString>,
        control: impl IntoElement,
        cx: &App,
    ) -> impl IntoElement {
        let label = label.into();
        v_flex()
            .py_3()
            .gap_1()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_6()
                    .justify_between()
                    .child(label_block(label.clone(), description, cx))
                    .child(div().flex_none().child(control)),
            )
            .children(self.field_error(&label, cx))
    }

    /// A setting whose control needs the full width, such as a picker or a list.
    fn stacked_row(
        &self,
        label: impl Into<SharedString>,
        description: Option<SharedString>,
        control: impl IntoElement,
        cx: &App,
    ) -> impl IntoElement {
        let label = label.into();
        v_flex()
            .py_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(label_block(label.clone(), description, cx))
            .child(control)
            .children(self.field_error(&label, cx))
    }

    /// The last validation error, shown under the row it's about.
    fn field_error(&self, label: &str, cx: &App) -> Option<impl IntoElement> {
        let (field, message) = self.invalid.as_ref()?;
        (*field == label).then(|| {
            div()
                .text_xs()
                .text_color(cx.theme().danger)
                .child(message.clone())
        })
    }

    fn resolution_group<F: Fn(&mut Self, Option<u32>) + 'static>(
        &self,
        id: ElementId,
        selected: Option<u32>,
        update: F,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<F> {
        let loading = self.base.is_none();
        let selected = OUTPUT_HEIGHTS
            .iter()
            .position(|(height, _)| *height == selected);
        ButtonGroup::new(id)
            .small()
            .outline()
            .children(OUTPUT_HEIGHTS.iter().enumerate().map(|(ix, (_, label))| {
                Button::new(ix)
                    .label(*label)
                    .selected(selected == Some(ix))
                    .disabled(loading)
            }))
            .on_click(cx.listener(move |this, selected: &Vec<usize>, _, cx| {
                if let Some((height, _)) = selected.first().and_then(|ix| OUTPUT_HEIGHTS.get(*ix)) {
                    update(this, *height);
                    cx.notify();
                }
            }))
    }

    fn number_input(
        &self,
        state: &Entity<InputState>,
        suffix: &'static str,
        cx: &App,
    ) -> impl IntoElement + use<> {
        div().w(px(132.)).child(
            Input::new(state)
                .small()
                .disabled(self.base.is_none())
                .suffix(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(suffix),
                ),
        )
    }

    fn switch(
        &self,
        id: &'static str,
        label: &'static str,
        checked: bool,
        update: fn(&mut Self, bool),
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        Switch::new(id)
            .checked(checked)
            .disabled(self.base.is_none())
            .accessibility_label(label)
            .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                update(this, *checked);
                cx.notify();
            }))
    }

    fn render_capture(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let loading = self.base.is_none();
        let codec_index = VideoCodec::ALL.iter().position(|c| *c == self.codec);
        let codec = ButtonGroup::new("codec")
            .small()
            .outline()
            .children(VideoCodec::ALL.iter().enumerate().map(|(ix, codec)| {
                Button::new(ix)
                    .label(codec.label())
                    .selected(codec_index == Some(ix))
                    .disabled(loading)
            }))
            .on_click(cx.listener(|this, selected: &Vec<usize>, _, cx| {
                if let Some(codec) = selected.first().and_then(|ix| VideoCodec::ALL.get(*ix)) {
                    this.codec = *codec;
                    cx.notify();
                }
            }));
        let picker = h_flex()
            .gap_2()
            .child(
                div().flex_1().min_w_0().child(
                    Select::new(&self.capture)
                        .small()
                        .disabled(loading)
                        .placeholder("Add a game or app")
                        .accessibility_label("Add a game or app"),
                ),
            )
            .child(
                Button::new("refresh-windows")
                    .outline()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh the list of open games and apps")
                    .accessibility_label("Refresh open games")
                    .disabled(loading)
                    .on_click(cx.listener(|this, _, window, cx| this.refresh_sources(window, cx))),
            );
        let games_hint: SharedString = self.windows_note.clone().unwrap_or_else(|| {
            "Recorded automatically while running; the one you're playing wins when several are open. Pick something else from the top bar for a while."
                .into()
        });

        let mut rows = vec![
            self.stacked_row(
                "Games",
                Some(games_hint),
                v_flex()
                    .gap_2()
                    .children(self.render_games(cx))
                    .child(picker),
                cx,
            )
            .into_any_element(),
        ];
        rows.push(
            self.stacked_row(
                "Monitor",
                Some("Recorded while none of your games are running.".into()),
                Select::new(&self.monitor_select)
                    .small()
                    .disabled(loading)
                    .accessibility_label("Monitor"),
                cx,
            )
            .into_any_element(),
        );
        rows.push(
            self.row(
                "Resolution",
                Some("Lower resolutions make smaller files.".into()),
                self.resolution_group(
                    "output-height".into(),
                    self.output_height,
                    |this, height| this.output_height = height,
                    cx,
                ),
                cx,
            )
            .into_any_element(),
        );
        rows.push(
            self.row(
                "Frame rate",
                None,
                self.number_input(&self.fps, "fps", cx),
                cx,
            )
            .into_any_element(),
        );
        rows.push(
            self.row(
                "Bitrate",
                Some("Higher looks better and makes bigger files. 20 000 kbps suits 1440p at 60 fps.".into()),
                self.number_input(&self.bitrate_kbps, "kbps", cx),
                cx,
            )
            .into_any_element(),
        );
        rows.push(
            self.row("Codec", Some(codec_hint(self.codec).into()), codec, cx)
                .into_any_element(),
        );
        rows
    }

    fn render_audio(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        vec![
            self.row(
                "System audio",
                Some("Game and app sound.".into()),
                self.switch(
                    "system-audio",
                    "System audio",
                    self.capture_system_audio,
                    |s, v| s.capture_system_audio = v,
                    cx,
                ),
                cx,
            )
            .into_any_element(),
            self.row(
                "Microphone",
                Some("Record your voice into clips.".into()),
                self.switch(
                    "microphone",
                    "Microphone",
                    self.capture_mic,
                    |s, v| s.capture_mic = v,
                    cx,
                ),
                cx,
            )
            .into_any_element(),
            self.stacked_row(
                "Microphone device",
                Some("The input that's recorded. With Voicemeeter, pick the output carrying your processed voice.".into()),
                                v_flex()
                    .gap_2()
                    .child(
                        Select::new(&self.mic_select)
                            .small()
                            .disabled(self.base.is_none())
                            .accessibility_label("Microphone device"),
                    )
                    .child(level_meter(self.mic_level, cx)),
                cx,
            )
            .into_any_element(),
            self.row(
                "Mic volume",
                None,
                self.number_input(&self.mic_volume, "%", cx),
                cx,
            )
            .into_any_element(),
            self.row(
                "Separate tracks",
                Some(
                    "Also store desktop audio and the mic as their own tracks, for editing.".into(),
                ),
                self.switch(
                    "separate-tracks",
                    "Separate tracks",
                    self.separate_audio_tracks,
                    |s, v| s.separate_audio_tracks = v,
                    cx,
                ),
                cx,
            )
            .into_any_element(),
        ]
    }

    fn render_saving(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let loading = self.base.is_none();
        vec![
            self.row(
                "Replay length",
                Some("How many seconds a clip keeps.".into()),
                self.number_input(&self.replay_seconds, "s", cx),
                cx,
            )
            .into_any_element(),
                        self.row(
                "Save hotkey",
                Some(if self.recording_hotkey {
                    "Press the keys you want, or Esc to cancel.".into()
                } else {
                    "Click Record and press the keys, or type one like Alt+F10.".into()
                }),
                h_flex()
                    .id("hotkey-capture")
                    .track_focus(&self.hotkey_focus)
                    .on_key_down(cx.listener(Self::capture_hotkey))
                    .gap_2()
                    .child(
                        div()
                            .w(px(150.))
                            .child(Input::new(&self.hotkey).small().disabled(loading)),
                    )
                    .child(
                        Button::new("record-hotkey")
                            .outline()
                            .small()
                            .icon(IconName::Keyboard)
                            .label(if self.recording_hotkey { "Press keys…" } else { "Record" })
                            .selected(self.recording_hotkey)
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_hotkey_capture(window, cx)
                            })),
                    ),
                cx,
            )
            .into_any_element(),
            self.row(
                "Notify when saved",
                Some("Shows a Windows notification for each clip.".into()),
                self.switch(
                    "notify",
                    "Notify when saved",
                    self.notify_on_save,
                    |s, v| s.notify_on_save = v,
                    cx,
                ),
                cx,
            )
            .into_any_element(),
                        self.stacked_row(
                "Clips folder",
                None,
                Input::new(&self.clips_dir).small().disabled(loading),
                cx,
            )
            .into_any_element(),
            self.row(
                "Limit folder size",
                Some("Deletes the oldest clips once the folder is bigger than this.".into()),
                h_flex()
                    .gap_3()
                    .when(self.cleanup_size, |this| {
                        this.child(self.number_input(&self.cleanup_gb, "GB", cx))
                    })
                    .child(self.switch(
                        "cleanup-size",
                        "Limit folder size",
                        self.cleanup_size,
                        |s, v| s.cleanup_size = v,
                        cx,
                    )),
                cx,
            )
            .into_any_element(),
            self.row(
                "Delete old clips",
                Some("Deletes clips older than this many days.".into()),
                h_flex()
                    .gap_3()
                    .when(self.cleanup_age, |this| {
                        this.child(self.number_input(&self.cleanup_days, "days", cx))
                    })
                    .child(self.switch(
                        "cleanup-age",
                        "Delete old clips",
                        self.cleanup_age,
                        |s, v| s.cleanup_age = v,
                        cx,
                    )),
                cx,
            )
            .into_any_element(),
            div()
                .pt_3()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Favorites are never deleted. Cleaned-up clips skip the Recycle Bin, so the space is freed right away.")
                .into_any_element(),
        ]
    }

    fn render_voice(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut rows = vec![
            self.row(
                "Save by voice",
                Some("Say a phrase to save a clip. Speech is recognised on this PC and never sent anywhere.".into()),
                self.switch("voice-clip", "Save by voice", self.voice_clip, |s, v| s.voice_clip = v, cx),
                cx,
            )
            .into_any_element(),
        ];
        if self.voice_clip {
            rows.push(
                self.stacked_row(
                    "Listen on",
                    Some("The input voice phrases are heard on. A dedicated mic that doesn't pick up game sound works best.".into()),
                                        v_flex()
                        .gap_2()
                        .child(
                            Select::new(&self.voice_select)
                                .small()
                                .disabled(self.base.is_none())
                                .accessibility_label("Listen on"),
                        )
                        .child(level_meter(self.voice_level, cx)),
                    cx,
                )
                .into_any_element(),
            );
            rows.push(
                self.stacked_row(
                    "Phrases",
                    Some("Set a length in seconds, or leave it empty for the full replay.".into()),
                    self.render_phrases(cx),
                    cx,
                )
                .into_any_element(),
            );
            let heard = match &self.last_heard {
                Some(heard) if heard.accepted => format!(
                    "Last heard \u{201c}{}\u{201d} at {}, and saved a clip.",
                    heard.text, heard.at
                ),
                Some(heard) => format!(
                    "Last heard \u{201c}{}\u{201d} at {}, but not clearly enough to save a clip.",
                    heard.text, heard.at
                ),
                None => "Say one of your phrases to test it; what's heard shows up here. Applied changes only.".into(),
            };
            rows.push(
                div()
                    .pt_3()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(heard)
                    .into_any_element(),
            );
        }
        rows
    }

    fn render_startup(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        vec![
            self.row(
                "Start with Windows",
                Some(
                    "Starts the recorder in the tray when you sign in. Applies right away.".into(),
                ),
                Switch::new("autostart")
                    .checked(self.autostart)
                    .accessibility_label("Start with Windows")
                    .on_change(
                        cx.listener(|this, checked: &bool, _, cx| this.set_autostart(*checked, cx)),
                    ),
                cx,
            )
            .into_any_element(),
        ]
    }

    fn render_games(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let loading = self.base.is_none();
        let (border, muted) = (cx.theme().border, cx.theme().muted_foreground);
        let mut rows = Vec::new();
        for (ix, row) in self.games.iter().enumerate() {
            let title = row.target.title.clone();
            let header = h_flex()
                .gap_3()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().truncate().child(title.clone()))
                        .child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(muted)
                                .child(row.target.executable.clone()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(muted)
                        .child("Custom quality"),
                )
                .child(
                    Switch::new(("game-quality", ix))
                        .checked(row.custom_quality)
                        .disabled(loading)
                        .accessibility_label(format!("Custom quality for {title}"))
                        .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                            if let Some(row) = this.games.get_mut(ix) {
                                row.custom_quality = *checked;
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(("remove-game", ix))
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .tooltip("Remove from games")
                        .accessibility_label(format!("Remove {title}"))
                        .disabled(loading)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if ix < this.games.len() {
                                this.games.remove(ix);
                            }
                            this.rebuild_capture_choices(window, cx);
                            cx.notify();
                        })),
                );
            let quality = row.custom_quality.then(|| {
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Recording it at a different quality than the monitor starts the replay buffer over when switching."),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .child(self.number_input(&row.fps, "fps", cx))
                            .child(self.number_input(&row.bitrate_kbps, "kbps", cx))
                            .child(self.resolution_group(
                                ("game-height", ix).into(),
                                row.output_height,
                                move |this, height| {
                                    if let Some(row) = this.games.get_mut(ix) {
                                        row.output_height = height;
                                    }
                                },
                                cx,
                            )),
                    )
            });
            rows.push(
                v_flex()
                    .pb_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(border)
                    .child(header)
                    .children(quality)
                    .into_any_element(),
            );
        }
        rows
    }

    fn render_phrases(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let loading = self.base.is_none();
        let rows = self.phrases.iter().enumerate().map(|(ix, row)| {
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(&row.phrase).small().disabled(loading)),
                )
                .child(
                    div().w(px(96.)).child(
                        Input::new(&row.seconds).small().disabled(loading).suffix(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("s"),
                        ),
                    ),
                )
                .child(
                    Button::new(("remove-phrase", ix))
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .tooltip("Remove phrase")
                        .accessibility_label("Remove phrase")
                        .disabled(loading)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if ix < this.phrases.len() {
                                this.phrases.remove(ix);
                            }
                            cx.notify();
                        })),
                )
        });
        v_flex().gap_2().children(rows).child(
            h_flex().child(
                Button::new("add-phrase")
                    .outline()
                    .small()
                    .icon(IconName::Plus)
                    .label("Add phrase")
                    .disabled(loading)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_phrase(&VoicePhrase::new(""), window, cx);
                        cx.notify();
                    })),
            ),
        )
    }

    fn render_checks(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let mut rows: Vec<AnyElement> = self
            .checks
            .iter()
            .flatten()
            .map(|check| {
                let (icon, color) = if check.ok {
                    (IconName::CircleCheck, theme.success)
                } else {
                    (IconName::TriangleAlert, theme.warning)
                };
                h_flex()
                    .items_start()
                    .gap_3()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().pt(px(1.)).child(Icon::new(icon).text_color(color)))
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_medium().child(check.name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(check.detail.clone()),
                            ),
                    )
                    .into_any_element()
            })
            .collect();
        if let Some(note) = self.checks_note.clone() {
            rows.push(
                div()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(note)
                    .into_any_element(),
            );
        }
        rows.push(
            h_flex()
                .pt_4()
                .child(
                    Button::new("run-checks")
                        .outline()
                        .small()
                        .icon(IconName::RefreshCw)
                        .label("Check again")
                        .loading(self.checking)
                        .disabled(self.checking)
                        .on_click(cx.listener(|this, _, _, cx| this.run_checks(cx))),
                )
                .into_any_element(),
        );
        rows
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let failed = self
            .checks
            .as_ref()
            .map_or(0, |checks| checks.iter().filter(|c| !c.ok).count());
        v_flex()
            .w(px(200.))
            .flex_none()
            .h_full()
            .p_3()
            .gap_0p5()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                Button::new("back-to-clips")
                    .ghost()
                    .w_full()
                    .accessibility_label("Back to clips")
                    .tooltip("Back to clips (Esc)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Close)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .text_color(theme.muted_foreground)
                            .child(Icon::new(IconName::ArrowLeft).small())
                            .child(div().flex_1().text_left().child("Back to clips")),
                    ),
            )
            .child(div().h(px(1.)).my_2().bg(theme.border))
            .children(SettingsSection::ALL.into_iter().map(|section| {
                let selected = self.section == section;
                // A full-width row inside the button keeps the icon and label left-aligned.
                Button::new(section.label())
                    .ghost()
                    .w_full()
                    .selected(selected)
                    .accessibility_label(section.label())
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(Icon::new(section.icon()).small())
                            .child(div().flex_1().text_left().child(section.label()))
                            .when(section == SettingsSection::System && failed > 0, |this| {
                                this.child(
                                    div()
                                        .px_1p5()
                                        .rounded_md()
                                        .bg(theme.warning.opacity(0.2))
                                        .text_xs()
                                        .text_color(theme.warning)
                                        .child(failed.to_string()),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.show_section(section, cx)))
            }))
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dirty = self.is_dirty(cx);
        let theme = cx.theme();
        let message = match (&self.message, dirty) {
            (Some(Message::Error(text)), _) => Some((theme.danger, text.clone())),
            (Some(Message::Success(text)), false) => Some((theme.success, text.clone())),
            _ => None,
        };
        if !dirty && message.is_none() {
            return None;
        }
        Some(
            h_flex()
                .flex_none()
                .px_8()
                .py_3()
                .gap_3()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.title_bar)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .when_some(message.clone(), |this, (color, text)| {
                            this.text_color(color).child(text)
                        })
                        .when(message.is_none(), |this| {
                            this.child("You have unsaved changes.")
                        }),
                )
                .when(dirty, |this| {
                    this.child(
                        Button::new("revert-settings")
                            .ghost()
                            .small()
                            .label("Revert")
                            .disabled(self.applying)
                            .on_click(cx.listener(|this, _, window, cx| this.revert(window, cx))),
                    )
                    .child(
                        Button::new("apply-settings")
                            .primary()
                            .small()
                            .label("Apply")
                            .loading(self.applying)
                            .disabled(self.applying)
                            .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                    )
                })
                .into_any_element(),
        )
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let section = self.section;
        let rows = match section {
            SettingsSection::Capture => self.render_capture(cx),
            SettingsSection::Audio => self.render_audio(cx),
            SettingsSection::Saving => self.render_saving(cx),
            SettingsSection::Voice => self.render_voice(cx),
            SettingsSection::Startup => self.render_startup(cx),
            SettingsSection::System => self.render_checks(cx),
        };
        let nav = self.render_nav(cx).into_any_element();
        let footer = self.render_footer(cx);
        let theme = cx.theme();

        h_flex().size_full().items_start().child(nav).child(
            v_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(
                    v_flex()
                        .id("settings-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scrollbar()
                        .px_8()
                        .py_6()
                        .child(
                            v_flex()
                                .max_w(px(680.))
                                .child(
                                    v_flex()
                                        .gap_1()
                                        .pb_3()
                                        .child(
                                            div().text_xl().font_semibold().child(section.label()),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(theme.muted_foreground)
                                                .child(section.description()),
                                        ),
                                )
                                .children(rows),
                        ),
                )
                .children(footer),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_errors_point_at_their_row() {
        assert_eq!(
            field_for_error("Game bitrate for Fortnite must be between 1000 and 150000"),
            Some("Games")
        );
        assert_eq!(
            field_for_error("Bitrate must be a whole number."),
            Some("Bitrate")
        );
        assert_eq!(
            field_for_error("unknown key \"Q2\" in hotkey"),
            Some("Save hotkey")
        );
        assert_eq!(
            field_for_error("Age limit must be between 1 and 3650"),
            Some("Delete old clips")
        );
        assert_eq!(field_for_error("Settings are still loading."), None);
    }

    #[test]
    fn key_presses_become_hotkey_text() {
        let stroke = |text: &'static str| Keystroke::parse(text).unwrap();
        assert_eq!(hotkey_text(&stroke("alt-f10")).as_deref(), Some("Alt+F10"));
        assert_eq!(
            hotkey_text(&stroke("ctrl-shift-s")).as_deref(),
            Some("Ctrl+Shift+S")
        );
        assert_eq!(hotkey_text(&stroke("tab")), None);
    }

    #[test]
    fn validation_errors_map_to_their_section() {
        let section = |message: &str| section_for_error(message);
        assert_eq!(
            section("Replay length must be between 5 and 600"),
            Some(SettingsSection::Saving)
        );
        assert_eq!(
            section("Mic volume must be a whole number."),
            Some(SettingsSection::Audio)
        );
        assert_eq!(
            section("Game bitrate for Fortnite must be between 1000 and 150000"),
            Some(SettingsSection::Capture)
        );
        assert_eq!(
            section("Games need an executable name"),
            Some(SettingsSection::Capture)
        );
        assert_eq!(
            section("The length for \"clip it\" must be a whole number of seconds."),
            Some(SettingsSection::Voice)
        );
        assert_eq!(section("Settings are still loading."), None);
    }

    #[test]
    fn device_choices_keep_an_unplugged_saved_device() {
        let devices = vec![AudioDevice {
            id: "{0.0.1}.{a}".into(),
            name: "Voicemeeter Out B1".into(),
        }];
        let choices = device_choices("Windows default", &devices, Some("{0.0.1}.{gone}"));
        assert_eq!(choices.len(), 3);
        assert_eq!(choices[0].value, None);
        assert_eq!(choices[1].title.as_ref(), "Voicemeeter Out B1");
        assert!(choices[2].title.ends_with("not connected"));
        assert_eq!(
            device_choices("Windows default", &devices, Some("{0.0.1}.{A}")).len(),
            2
        );
    }

    #[test]
    fn unplugged_monitor_stays_selectable() {
        let names = vec!["Monitor 1 · 2560×1440 (primary)".to_string()];
        assert_eq!(monitor_choices(&names, 0).len(), 1);
        let choices = monitor_choices(&names, 2);
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[1].title.as_ref(), "Monitor 3");
    }
}
