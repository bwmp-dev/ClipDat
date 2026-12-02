use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, Focusable, ImageSource,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, Render, RenderImage, SharedString,
    Styled, StyledImage, Subscription, Task, Window, actions, div, img,
    prelude::FluentBuilder as _, px, relative,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Selectable, Sizable, StyledExt, WindowExt,
    button::{Button, ButtonVariant, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    notification::Notification,
    scroll::ScrollableElement,
    slider::{Slider, SliderEvent, SliderState},
    v_flex,
};
use gpui_kit_assets::IconName;
use media::trim::ClipInfo;

use crate::clips::{self, Clip, format_duration, format_time, parse_time, track_label};
use crate::preview::{FILMSTRIP_WIDTH, PREVIEW_WIDTH, to_image};
use media::player::{Player, PlayerEvent};

actions!(clipdat, [CancelRename]);

/// Key context around the rename field, so Escape cancels the rename instead of closing the clip.
pub const RENAME_CONTEXT: &str = "ClipRename";
const FILMSTRIP_FRAMES: usize = 8;

pub enum DetailsEvent {
    /// Files changed on disk; select `path` once the library has been rescanned.
    LibraryChanged(Option<PathBuf>),
    /// The user closed the inspector.
    Close,
    /// The user starred or unstarred the clip.
    ToggleFavorite,
}

pub struct ClipDetails {
    clip: Clip,
    info: Option<Result<ClipInfo, String>>,
    preview: Option<Arc<RenderImage>>,
    preview_error: Option<SharedString>,
    filmstrip: Vec<Option<Arc<RenderImage>>>,
    /// Replaced frames, released from the GPU atlas on the next render.
    stale_images: Vec<Arc<RenderImage>>,
    preview_loading: bool,
    queued_preview: Option<f64>,
    trim: Option<Entity<SliderState>>,
    range: (f64, f64),
    released: (f64, f64),
    trimming: bool,
    /// Size limit in MB of the Discord copy being made.
    exporting: Option<u64>,
    /// In-app playback, started the first time Play is pressed.
    playback: Option<Playback>,
    /// Original audio track names while some are muted (left out of the file itself).
    saved_audio: Option<Vec<String>>,
    /// The file is being rewritten with different audio.
    muting: bool,
    rename: Option<Entity<InputState>>,
    rename_error: Option<SharedString>,
    favorite: bool,
    /// Typed Start and End times, created on first render (inputs need a window).
    trim_inputs: Option<(Entity<InputState>, Entity<InputState>)>,
    /// The slider moved; the typed times are rewritten on the next render.
    resync_trim_inputs: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DetailsEvent> for ClipDetails {}

impl ClipDetails {
    pub fn new(clip: Clip, cx: &mut Context<Self>) -> Self {
        let path = clip.path.clone();
        cx.spawn(async move |this, cx| {
            let (info, saved) = cx
                .background_spawn(async move {
                    let info = media::trim::probe(&path).map_err(|e| format!("{e:#}"));
                    (info, saved_audio_names(&path))
                })
                .await;
            this.update(cx, |this, cx| {
                this.saved_audio = saved;
                this.set_info(info, cx)
            })
        })
        .detach();
        let mut details = Self {
            clip,
            info: None,
            preview: None,
            preview_error: None,
            filmstrip: Vec::new(),
            stale_images: Vec::new(),
            preview_loading: false,
            queued_preview: None,
            trim: None,
            range: (0.0, 0.0),
            released: (0.0, 0.0),
            trimming: false,
            exporting: None,
            playback: None,
            saved_audio: None,
            muting: false,
            rename: None,
            rename_error: None,
            favorite: false,
            trim_inputs: None,
            resync_trim_inputs: false,
            _subscriptions: Vec::new(),
        };
        details.request_preview(0.0, cx);
        details
    }

    pub fn path(&self) -> &PathBuf {
        &self.clip.path
    }

    pub fn set_favorite(&mut self, favorite: bool, cx: &mut Context<Self>) {
        if self.favorite != favorite {
            self.favorite = favorite;
            cx.notify();
        }
    }

    fn duration(&self) -> f64 {
        match &self.info {
            Some(Ok(info)) => info.duration,
            _ => 0.0,
        }
    }

    fn audio_indices(&self) -> Vec<u32> {
        match &self.info {
            Some(Ok(info)) => info.audio_indices.clone(),
            _ => Vec::new(),
        }
    }

    fn sources(&self) -> Option<Sources> {
        match &self.info {
            Some(Ok(info)) => Some(Sources::of(&info.audio_tracks, self.saved_audio.as_deref())),
            _ => None,
        }
    }

    /// Takes the game's (or else the mic's) track out of the clip file, or puts it back.
    fn toggle_mute(&mut self, game: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sources) = self.sources() else {
            return;
        };
        if self.muting {
            return;
        }
        let keep = sources.keep_after_toggle(game);
        // The player holds the file open, and the file is about to be replaced.
        self.playback = None;
        self.muting = true;
        cx.notify();
        let path = self.clip.path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let originals = protocol::muted_audio_path(&path);
                    media::trim::set_audio(&path, &originals, keep.as_deref())?;
                    let info = media::trim::probe(&path)?;
                    let size = std::fs::metadata(&path)?.len();
                    anyhow::Ok((info, saved_audio_names(&path), size))
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.muting = false;
                match result {
                    Ok((info, saved, size)) => {
                        if let Some(Ok(current)) = &mut this.info {
                            current.audio_tracks = info.audio_tracks;
                            current.audio_indices = info.audio_indices;
                        }
                        this.saved_audio = saved;
                        this.clip.size = size;
                        cx.emit(DetailsEvent::LibraryChanged(Some(this.clip.path.clone())));
                    }
                    Err(e) => window.push_notification(
                        Notification::error(format!("Couldn't change the clip's audio: {e:#}")),
                        cx,
                    ),
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn ensure_trim_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.trim_inputs.is_some() || self.trim.is_none() {
            return;
        }
        let (start, end) = self.range;
        let make = |value: f64, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).default_value(format_time(value)))
        };
        let start_input = make(start, window, cx);
        let end_input = make(end, window, cx);
        for (input, is_start) in [(&start_input, true), (&end_input, false)] {
            self._subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        this.commit_trim_input(is_start, window, cx);
                    }
                },
            ));
        }
        self.trim_inputs = Some((start_input, end_input));
    }

    /// Applies a typed Start or End time to the trim range; unreadable text snaps back.
    fn commit_trim_input(&mut self, is_start: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (Some((start_input, end_input)), Some(slider)) = (&self.trim_inputs, &self.trim) else {
            return;
        };
        let input = if is_start { start_input } else { end_input };
        let duration = self.duration();
        let (mut start, mut end) = self.range;
        if let Some(seconds) = parse_time(&input.read(cx).value()) {
            if is_start {
                start = seconds.clamp(0.0, (end - MIN_TRIM).max(0.0));
            } else {
                end = seconds.clamp((start + MIN_TRIM).min(duration), duration);
            }
        }
        let changed = (start, end) != self.range;
        slider.update(cx, |slider, cx| {
            slider.set_value((start as f32, end as f32), window, cx)
        });
        self.range = (start, end);
        self.released = self.range;
        self.resync_trim_inputs = true;
        if changed {
            self.show_time(if is_start { start } else { end }, cx);
        }
        cx.notify();
    }

    fn sync_trim_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.resync_trim_inputs) {
            return;
        }
        let Some((start_input, end_input)) = &self.trim_inputs else {
            return;
        };
        let (start, end) = self.range;
        for (input, value) in [(start_input, start), (end_input, end)] {
            // Don't overwrite a time the user is in the middle of typing.
            if !input.read(cx).focus_handle(cx).is_focused(window) {
                input.update(cx, |input, cx| {
                    input.set_value(format_time(value), window, cx)
                });
            }
        }
    }

    /// Hands over every GPU image this panel holds, for the owner to release.
    pub fn take_images(&mut self) -> Vec<Arc<RenderImage>> {
        let mut images = std::mem::take(&mut self.stale_images);
        images.extend(self.preview.take());
        images.extend(self.filmstrip.drain(..).flatten());
        images
    }

    fn set_info(&mut self, info: Result<ClipInfo, String>, cx: &mut Context<Self>) {
        if let Ok(info) = &info {
            let duration = info.duration;
            let slider = cx.new(|_| {
                SliderState::new()
                    .min(0.0)
                    .max(duration as f32)
                    .step(0.1)
                    .default_value((0.0, duration as f32))
            });
            self._subscriptions
                .push(cx.subscribe(&slider, |this, _, event: &SliderEvent, cx| {
                    match event {
                        SliderEvent::Change(value) => {
                            this.range = (value.start() as f64, value.end() as f64);
                            this.resync_trim_inputs = true;
                        }
                        SliderEvent::Release(value) => {
                            let (start, end) = (value.start() as f64, value.end() as f64);
                            this.range = (start, end);
                            // Show whichever handle moved.
                            let moved = if (start - this.released.0).abs() > f64::EPSILON {
                                start
                            } else {
                                end
                            };
                            this.released = (start, end);
                            this.resync_trim_inputs = true;
                            this.show_time(moved, cx);
                        }
                    }
                    cx.notify();
                }));
            self.trim = Some(slider);
            self.range = (0.0, duration);
            self.released = self.range;
            self.load_filmstrip(filmstrip_times(duration, &info.keyframes), cx);
        }
        self.info = Some(info);
        cx.notify();
    }

    /// Decodes evenly spaced frames for the trim strip, one at a time so the preview stays responsive.
    fn load_filmstrip(&mut self, times: Vec<f64>, cx: &mut Context<Self>) {
        self.filmstrip = vec![None; times.len()];
        let path = self.clip.path.clone();
        cx.spawn(async move |this, cx| {
            for (index, seconds) in times.into_iter().enumerate() {
                let path = path.clone();
                let frame = cx
                    .background_spawn(async move {
                        media::frame::frame_at(&path, seconds, FILMSTRIP_WIDTH)
                    })
                    .await;
                let Ok(frame) = frame else {
                    continue;
                };
                let alive = this.update(cx, |this, cx| {
                    if let Some(slot) = this.filmstrip.get_mut(index) {
                        *slot = Some(to_image(frame));
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn request_preview(&mut self, seconds: f64, cx: &mut Context<Self>) {
        if self.preview_loading {
            self.queued_preview = Some(seconds);
            return;
        }
        self.preview_loading = true;
        let path = self.clip.path.clone();
        cx.spawn(async move |this, cx| {
            let frame = cx
                .background_spawn(
                    async move { media::frame::frame_at(&path, seconds, PREVIEW_WIDTH) },
                )
                .await;
            this.update(cx, |this, cx| {
                this.preview_loading = false;
                match frame {
                    Ok(frame) => {
                        this.stale_images
                            .extend(this.preview.replace(to_image(frame)));
                        this.preview_error = None;
                    }
                    Err(e) => this.preview_error = Some(format!("{e:#}").into()),
                }
                if let Some(next) = this.queued_preview.take() {
                    this.request_preview(next, cx);
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn save_trim(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (start, end) = self.range;
        let source = self.clip.path.clone();
        let destination = clips::sibling_path(&source, "trim");
        self.trimming = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    media::trim::trim(&source, &destination, start, end)
                        .map(|cut| (destination, cut))
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.trimming = false;
                match result {
                    Ok((path, cut)) => {
                        let name = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        window.push_notification(
                            Notification::success(format!("Saved {name} ({:.1} s)", end - cut)),
                            cx,
                        );
                        cx.emit(DetailsEvent::LibraryChanged(Some(path)));
                    }
                    Err(e) => window.push_notification(
                        Notification::error(format!("Couldn't trim the clip: {e:#}")),
                        cx,
                    ),
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Re-encodes the trim range under `megabytes` and copies the result for pasting into Discord.
    fn export(&mut self, megabytes: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.exporting.is_some() {
            return;
        }
        let (start, end) = self.range;
        let source = self.clip.path.clone();
        let destination = clips::sibling_path(&source, &format!("{megabytes}MB"));
        // The first audio track has everything left in the file, mixed.
        let audio = self.audio_indices().first().copied();
        self.exporting = Some(megabytes);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    media::export::export(
                        &source,
                        &destination,
                        start,
                        end,
                        megabytes * 1_000_000,
                        audio,
                        |_| {},
                    )
                    .map(|bytes| (destination, bytes))
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.exporting = None;
                match result {
                    Ok((path, bytes)) => {
                        let size = bytes as f64 / 1_000_000.0;
                        let copied = clips::copy_to_clipboard(&path).is_ok();
                        window.push_notification(
                            Notification::success(if copied {
                                format!(
                                    "Made a {size:.1} MB copy and copied it. Paste it into Discord."
                                )
                            } else {
                                format!("Made a {size:.1} MB copy next to the clip.")
                            }),
                            cx,
                        );
                        cx.emit(DetailsEvent::LibraryChanged(Some(this.clip.path.clone())));
                    }
                    Err(e) => window.push_notification(
                        Notification::error(format!("Couldn't make a smaller copy: {e:#}")),
                        cx,
                    ),
                }
                cx.notify();
            })
        })
        .detach();
    }

    /// Plays or pauses the clip in the panel, with sound.
    pub fn toggle_playback(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.playback.is_none() {
            match Playback::start(
                self.clip.path.clone(),
                self.duration(),
                self.audio_indices(),
                window,
                cx,
            ) {
                Ok(playback) => self.playback = Some(playback),
                Err(e) => {
                    window.push_notification(
                        Notification::error(format!("Couldn't play the clip: {e:#}")),
                        cx,
                    );
                    return;
                }
            }
        }
        if let Some(playback) = &mut self.playback {
            if playback.playing {
                playback.player.pause();
            } else {
                playback.player.play();
            }
            // Shown straight away; the player's next status report confirms it.
            playback.playing = !playback.playing;
        }
        cx.notify();
    }

    /// Shows the frame at `seconds`: through the player when it's open, else by decoding it.
    fn show_time(&mut self, seconds: f64, cx: &mut Context<Self>) {
        match &mut self.playback {
            Some(playback) => {
                playback.player.pause();
                playback.player.seek(seconds);
                playback.playing = false;
            }
            None => self.request_preview(seconds, cx),
        }
    }

    fn on_player_event(&mut self, event: PlayerEvent, cx: &mut Context<Self>) {
        match event {
            PlayerEvent::Frame(frame) => {
                self.stale_images
                    .extend(self.preview.replace(to_image(frame)));
                self.preview_error = None;
            }
            PlayerEvent::Status {
                time,
                duration,
                playing,
            } => {
                if let Some(playback) = &mut self.playback {
                    playback.time = time;
                    playback.duration = duration;
                    playback.playing = playing;
                    playback.resync_seek = true;
                }
            }
            PlayerEvent::Error(error) => {
                self.playback = None;
                self.preview_error = Some(error.into());
            }
        }
        cx.notify();
    }

    pub fn play(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = clips::open_with_default_app(&self.clip.path) {
            window.push_notification(Notification::error(format!("Couldn't open clip: {e}")), cx);
        }
    }

    fn show_in_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = clips::show_in_explorer(&self.clip.path) {
            window.push_notification(
                Notification::error(format!("Couldn't open Explorer: {e}")),
                cx,
            );
        }
    }

    pub fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename.is_some() {
            return;
        }
        let title = self.clip.title().to_string();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(title));
        // Selected, so typing replaces the generated name.
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        self._subscriptions.push(cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.commit_rename(window, cx);
                }
            },
        ));
        self.rename = Some(input);
        self.rename_error = None;
        cx.notify();
    }

    fn cancel_rename(&mut self, _: &CancelRename, _: &mut Window, cx: &mut Context<Self>) {
        self.rename = None;
        self.rename_error = None;
        cx.notify();
    }

    fn commit_rename(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = &self.rename else {
            return;
        };
        let name = input.read(cx).value().to_string();
        match clips::rename(&self.clip.path, &name) {
            Ok(path) => {
                self.rename = None;
                cx.emit(DetailsEvent::LibraryChanged(Some(path)));
            }
            Err(e) => self.rename_error = Some(e.to_string().into()),
        }
        cx.notify();
    }

    pub fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match clips::copy_to_clipboard(&self.clip.path) {
            Ok(()) => window.push_notification(
                Notification::success(format!(
                    "Copied {}. Paste it into Discord or a folder.",
                    self.clip.name
                )),
                cx,
            ),
            Err(e) => window.push_notification(
                Notification::error(format!("Couldn't copy the clip: {e}")),
                cx,
            ),
        }
    }

    pub fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let details = cx.entity().downgrade();
        let path = self.clip.path.clone();
        let name = self.clip.name.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let details = details.clone();
            let path = path.clone();
            alert
                .title("Delete clip?")
                .description(format!("{name} will be moved to the Recycle Bin."))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    match clips::move_to_recycle_bin(&path) {
                        Ok(()) => {
                            let _ = details.update(cx, |_, cx| {
                                cx.emit(DetailsEvent::LibraryChanged(None));
                            });
                        }
                        Err(e) => window.push_notification(
                            Notification::error(format!("Couldn't delete the clip: {e}")),
                            cx,
                        ),
                    }
                    true
                })
        });
    }

    fn render_player_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (playing, time, duration) = match &self.playback {
            Some(playback) => (playback.playing, playback.time, playback.duration),
            None => (false, 0.0, self.duration()),
        };
        h_flex()
            .gap_2()
            .child(
                Button::new("toggle-playback")
                    .ghost()
                    .small()
                    .icon(if playing {
                        IconName::Pause
                    } else {
                        IconName::Play
                    })
                    .tooltip(if playing {
                        "Pause (Space)"
                    } else {
                        "Play here with sound (Space)"
                    })
                    .accessibility_label(if playing { "Pause" } else { "Play" })
                    .disabled(self.info.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_playback(window, cx))),
            )
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} / {}",
                        format_duration(time),
                        format_duration(duration)
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .px_2()
                    .children(self.playback.as_ref().map(|playback| {
                        Slider::new(&playback.seek).accessibility_label("Playback position")
                    })),
            )
    }

    /// Mute buttons for the game and the mic, when the clip has them on their own tracks.
    fn render_audio(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let sources = self.sources()?;
        let muted_foreground = cx.theme().muted_foreground;
        if sources.game.is_none() && sources.mic.is_none() {
            if self.audio_indices().is_empty() {
                return None;
            }
            return Some(
                div()
                    .text_xs()
                    .text_color(muted_foreground)
                    .child(
                        "Game and mic share one track in this clip. Turn on Settings → Audio → \
                         Separate tracks to mute them one at a time in new clips.",
                    )
                    .into_any_element(),
            );
        }
        let toggle = |game: bool, cx: &mut Context<Self>| {
            let (id, label, state, icon, muted_icon) = if game {
                (
                    "mute-game",
                    "Game",
                    sources.game,
                    IconName::Volume2,
                    IconName::VolumeX,
                )
            } else {
                (
                    "mute-mic",
                    "Mic",
                    sources.mic,
                    IconName::Mic,
                    IconName::MicOff,
                )
            };
            let muted = state == Some(false);
            let what = if game { "game audio" } else { "your mic" };
            let (tooltip, accessible) = if muted {
                (
                    format!("Put {what} back into this file"),
                    format!("Unmute {what}"),
                )
            } else {
                (
                    format!("Remove {what} from this file. You can put it back later."),
                    format!("Mute {what}"),
                )
            };
            Button::new(id)
                .ghost()
                .xsmall()
                .icon(if muted { muted_icon } else { icon })
                .label(label)
                .selected(muted)
                .disabled(self.muting)
                .tooltip(tooltip)
                .accessibility_label(accessible)
                .on_click(
                    cx.listener(move |this, _, window, cx| this.toggle_mute(game, window, cx)),
                )
        };
        Some(
            h_flex()
                .gap_1()
                .child(div().flex_1().text_xs().text_color(muted_foreground).child(
                    if self.muting {
                        "Saving the clip…"
                    } else {
                        "Audio in this file"
                    },
                ))
                .when(sources.game.is_some(), |this| this.child(toggle(true, cx)))
                .when(sources.mic.is_some(), |this| this.child(toggle(false, cx)))
                .into_any_element(),
        )
    }

    fn render_preview(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let message = match (&self.preview, &self.preview_error) {
            (Some(_), _) => None,
            (None, Some(error)) => Some(error.clone()),
            (None, None) => Some("Loading preview…".into()),
        };
        div()
            .w_full()
            .h(px(196.))
            .rounded_lg()
            .overflow_hidden()
            .bg(gpui::black())
            .flex()
            .items_center()
            .justify_center()
            .when_some(self.preview.clone(), |this, image| {
                this.child(
                    img(ImageSource::Render(image))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
            })
            .when_some(message, |this, message| {
                this.child(
                    div()
                        .p_3()
                        .text_xs()
                        .text_center()
                        .text_color(theme.muted_foreground)
                        .child(message),
                )
            })
    }

    fn render_title(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        match &self.rename {
            Some(input) => v_flex()
                .key_context(RENAME_CONTEXT)
                .on_action(cx.listener(Self::cancel_rename))
                .gap_1()
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            div().flex_1().child(
                                Input::new(input).small().suffix(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(".mp4"),
                                ),
                            ),
                        )
                        .child(
                            Button::new("rename-save")
                                .primary()
                                .small()
                                .label("Save")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.commit_rename(window, cx)
                                })),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(match self.rename_error {
                            Some(_) => theme.danger,
                            None => theme.muted_foreground,
                        })
                        .child(
                            self.rename_error
                                .clone()
                                .unwrap_or_else(|| "Enter to save, Esc to cancel".into()),
                        ),
                )
                .into_any_element(),
            None => h_flex()
                .items_start()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .pt(px(2.))
                        .text_lg()
                        .font_semibold()
                        .line_height(relative(1.3))
                        .child(self.clip.display_title()),
                )
                .child(
                    Button::new("favorite-clip")
                        .ghost()
                        .small()
                        .icon(Icon::new(IconName::Star).text_color(if self.favorite {
                            theme.warning
                        } else {
                            theme.muted_foreground
                        }))
                        .selected(self.favorite)
                        .tooltip(if self.favorite {
                            "Remove from favorites"
                        } else {
                            "Add to favorites (never auto-deleted)"
                        })
                        .accessibility_label(if self.favorite {
                            "Remove from favorites"
                        } else {
                            "Add to favorites"
                        })
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DetailsEvent::ToggleFavorite))),
                )
                .child(
                    Button::new("rename-clip")
                        .ghost()
                        .small()
                        .icon(IconName::Pencil)
                        .tooltip("Rename (F2)")
                        .accessibility_label("Rename clip")
                        .on_click(cx.listener(|this, _, window, cx| this.start_rename(window, cx))),
                )
                .child(
                    Button::new("close-clip")
                        .ghost()
                        .small()
                        .icon(IconName::X)
                        .tooltip("Close (Esc)")
                        .accessibility_label("Close clip details")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DetailsEvent::Close))),
                )
                .into_any_element(),
        }
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let whole = self.range.0 <= 0.05 && self.range.1 >= self.duration() - 0.05;
        let export_button = |megabytes: u64, cx: &mut Context<Self>| {
            Button::new(("export", megabytes as usize))
                .outline()
                .xsmall()
                .label(format!("{megabytes} MB"))
                .loading(self.exporting == Some(megabytes))
                .disabled(self.exporting.is_some() || self.info.is_none())
                .tooltip(format!("Re-encode under {megabytes} MB and copy it"))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.export(megabytes, window, cx)),
                )
        };
        let export_row = h_flex()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if whole {
                        "Smaller copy for Discord"
                    } else {
                        "Smaller copy of the trimmed part"
                    }),
            )
            .child(export_button(10, cx))
            .child(export_button(50, cx));
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("copy-clip")
                            .primary()
                            .flex_1()
                            .icon(IconName::Copy)
                            .label("Copy file")
                            .tooltip("Copy the file to paste into Discord or a folder (Ctrl+C)")
                            .on_click(cx.listener(|this, _, window, cx| this.copy(window, cx))),
                    )
                    .child(
                        Button::new("play-clip")
                            .outline()
                            .icon(IconName::ExternalLink)
                            .label("Open")
                            .tooltip("Open in your video player (Enter)")
                            .on_click(cx.listener(|this, _, window, cx| this.play(window, cx))),
                    )
                    .child(
                        Button::new("reveal-clip")
                            .outline()
                            .icon(IconName::FolderOpen)
                            .tooltip("Show in Explorer")
                            .accessibility_label("Show in Explorer")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.show_in_folder(window, cx)),
                            ),
                    ),
            )
            .child(export_row)
    }

    fn render_trim(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let Some(slider) = &self.trim else {
            return div().into_any_element();
        };
        let duration = match &self.info {
            Some(Ok(info)) => info.duration,
            _ => 0.0,
        };
        let (start, end) = self.range;
        let whole = start <= 0.05 && end >= duration - 0.05;
        let fraction = |t: f64| {
            if duration > 0.0 {
                (t / duration) as f32
            } else {
                0.0
            }
        };
        let readout = |label: &'static str, value: String| {
            v_flex()
                .gap_0p5()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(div().text_sm().font_medium().child(value))
        };
        let frames = self.filmstrip.iter().map(|frame| {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .border_r_1()
                .border_color(gpui::black())
                .bg(theme.secondary)
                .when_some(frame.clone(), |this, image| {
                    this.child(
                        img(ImageSource::Render(image))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    )
                })
        });

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .child(div().text_sm().font_semibold().child("Trim"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Drag the handles to choose what to keep"),
                    ),
            )
            .child(
                // Inset so the slider's handles stay inside the panel at either end.
                v_flex()
                    .px_2()
                    .gap_2()
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .h(px(44.))
                            .rounded_md()
                            .overflow_hidden()
                            .child(h_flex().size_full().children(frames))
                            // Dim what will be cut, so the kept range stands out.
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left_0()
                                    .w(relative(fraction(start)))
                                    .bg(gpui::black().opacity(0.65)),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .right_0()
                                    .w(relative(1.0 - fraction(end)))
                                    .bg(gpui::black().opacity(0.65)),
                            ),
                    )
                    .child(Slider::new(slider).accessibility_label("Trim range")),
            )
            .child(
                h_flex()
                    .justify_between()
                    .child(time_field(
                        "Start",
                        self.trim_inputs.as_ref().map(|(s, _)| s),
                        start,
                        theme,
                    ))
                    .child(readout(
                        "Length",
                        format!("{:.1} s", (end - start).max(0.0)),
                    ))
                    .child(time_field(
                        "End",
                        self.trim_inputs.as_ref().map(|(_, e)| e),
                        end,
                        theme,
                    )),
            )
            .child(
                Button::new("save-trim")
                    .outline()
                    .small()
                    .w_full()
                    .icon(IconName::Scissors)
                    .label("Save trimmed copy")
                    .loading(self.trimming)
                    .disabled(whole || self.trimming || end - start < 0.1)
                    .on_click(cx.listener(|this, _, window, cx| this.save_trim(window, cx))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if whole {
                        "Move a handle to trim. The original clip is always kept."
                    } else {
                        "The copy starts at the nearest keyframe, up to a second before Start."
                    }),
            )
            .into_any_element()
    }
}

/// Seeking lands on the keyframe before the requested time, and players' timestamps can sit a
/// little after the container's (B-frame delay), so asking for exactly a keyframe's time can
/// decode a whole extra second. Asking slightly later decodes only a few frames.
const KEYFRAME_MARGIN: f64 = 0.1;

/// A running player and what the panel shows about it.
struct Playback {
    player: Player,
    playing: bool,
    time: f64,
    duration: f64,
    seek: Entity<SliderState>,
    /// The user is dragging the seek bar, so position reports mustn't move it.
    dragging: bool,
    resync_seek: bool,
    _subscription: Subscription,
    _events: Task<()>,
}

impl Playback {
    fn start(
        path: PathBuf,
        duration: f64,
        audio_tracks: Vec<u32>,
        window: &mut Window,
        cx: &mut Context<ClipDetails>,
    ) -> anyhow::Result<Self> {
        let (sender, mut receiver) = std::sync::mpsc::sync_channel::<PlayerEvent>(4);
        let player = Player::open(path, PREVIEW_WIDTH, audio_tracks, sender)?;
        let seek = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(duration.max(0.1) as f32)
                .step(0.05)
                .default_value(0.0)
        });
        let subscription = cx.subscribe_in(&seek, window, |this, _, event: &SliderEvent, _, _| {
            let Some(playback) = &mut this.playback else {
                return;
            };
            match event {
                SliderEvent::Change(_) => playback.dragging = true,
                SliderEvent::Release(value) => {
                    playback.dragging = false;
                    playback.player.seek(value.start() as f64);
                }
            }
        });
        // The receiver moves into each blocking wait and back, since it can't be shared.
        let events = cx.spawn(async move |this, cx| {
            loop {
                let (back, event) = cx
                    .background_spawn(async move {
                        let event = receiver.recv();
                        (receiver, event)
                    })
                    .await;
                receiver = back;
                let Ok(event) = event else {
                    break;
                };
                if this
                    .update(cx, |this, cx| this.on_player_event(event, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        Ok(Self {
            player,
            playing: false,
            time: 0.0,
            duration,
            seek,
            dragging: false,
            resync_seek: false,
            _subscription: subscription,
            _events: events,
        })
    }
}

/// Whether the game and the mic are in the clip file; `None` for one without a track of its own.
#[derive(Debug, PartialEq)]
struct Sources {
    game: Option<bool>,
    mic: Option<bool>,
}

impl Sources {
    /// `saved` names the original audio tracks while some are left out of the file.
    fn of(current: &[String], saved: Option<&[String]>) -> Self {
        let available = saved.unwrap_or(current);
        let state = |name: &str| {
            available
                .iter()
                .any(|track| track == name)
                .then(|| current.iter().any(|track| track == name))
        };
        Self {
            game: state(protocol::DESKTOP_AUDIO_TRACK),
            mic: state(protocol::MIC_TRACK),
        }
    }

    /// The tracks to keep after toggling the game (or else the mic), or `None` to put every
    /// original track back.
    fn keep_after_toggle(&self, game: bool) -> Option<Vec<&'static str>> {
        let (mut game_in, mut mic_in) = (self.game, self.mic);
        let flipped = if game { &mut game_in } else { &mut mic_in };
        if let Some(present) = flipped {
            *present = !*present;
        }
        if game_in != Some(false) && mic_in != Some(false) {
            return None;
        }
        Some(
            [
                (game_in == Some(true)).then_some(protocol::DESKTOP_AUDIO_TRACK),
                (mic_in == Some(true)).then_some(protocol::MIC_TRACK),
            ]
            .into_iter()
            .flatten()
            .collect(),
        )
    }
}

/// Names of the clip's original audio tracks while some are muted, read from where they're saved.
/// Saved audio that can't be read shows as nothing muted.
fn saved_audio_names(clip: &Path) -> Option<Vec<String>> {
    let originals = protocol::muted_audio_path(clip);
    if !originals.exists() {
        return None;
    }
    media::trim::audio_track_names(&originals).ok()
}

/// The shortest range a trimmed copy can have, in seconds.
const MIN_TRIM: f64 = 0.1;

/// A labelled, editable time (the input exists from the first render onwards).
fn time_field(
    label: &'static str,
    input: Option<&Entity<InputState>>,
    fallback: f64,
    theme: &gpui_component::Theme,
) -> impl IntoElement {
    v_flex()
        .gap_0p5()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(match input {
            Some(input) => div()
                .w(px(92.))
                .child(Input::new(input).small())
                .into_any_element(),
            None => div()
                .text_sm()
                .font_medium()
                .child(format_time(fallback))
                .into_any_element(),
        })
}

/// Times for the trim strip: evenly spaced, each snapped back to a keyframe so it decodes fast.
fn filmstrip_times(duration: f64, keyframes: &[f64]) -> Vec<f64> {
    (0..FILMSTRIP_FRAMES)
        .map(|i| {
            let target = duration * (i as f64 + 0.5) / FILMSTRIP_FRAMES as f64;
            let keyframe = keyframes
                .iter()
                .copied()
                .filter(|&k| k <= target)
                .fold(0.0, f64::max);
            (keyframe + KEYFRAME_MARGIN).min(duration)
        })
        .collect()
}

impl Render for ClipDetails {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.stale_images.drain(..) {
            let _ = window.drop_image(image);
        }
        self.ensure_trim_inputs(window, cx);
        self.sync_trim_inputs(window, cx);
        if let Some(playback) = &mut self.playback
            && std::mem::take(&mut playback.resync_seek)
            && !playback.dragging
        {
            let (time, duration) = (playback.time, playback.duration);
            playback.seek.update(cx, |slider, cx| {
                slider.set_value(time.min(duration) as f32, window, cx)
            });
        }
        let controls = self.render_player_controls(cx).into_any_element();
        let audio_toggles = self.render_audio(cx);
        let title = self.render_title(cx).into_any_element();
        let actions = self.render_actions(cx).into_any_element();
        let trim = self.render_trim(cx).into_any_element();
        let theme = cx.theme();
        let summary = match &self.info {
            Some(Ok(info)) => Some(
                [
                    format_duration(info.duration),
                    format!("{}×{}", info.width, info.height),
                    codec_name(&info.video_codec),
                    self.clip.size_label(),
                ]
                .join(" · "),
            ),
            _ => None,
        };
        let audio = match &self.info {
            Some(Ok(info)) if info.audio_tracks.len() > 1 => Some(format!(
                "Audio: {}",
                info.audio_tracks
                    .iter()
                    .enumerate()
                    .map(|(i, name)| track_label(name, i))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Some(Ok(info)) if info.audio_tracks.is_empty() => Some("No audio".into()),
            _ => None,
        };
        let error = match &self.info {
            Some(Err(error)) => Some(format!("Couldn't read the clip: {error}")),
            _ => None,
        };
        let recorded = match audio {
            Some(audio) => format!("Recorded {} · {audio}", self.clip.recorded_at()),
            None => format!("Recorded {}", self.clip.recorded_at()),
        };

        v_flex()
            .id("clip-details")
            .size_full()
            .overflow_y_scrollbar()
            .p_4()
            .gap_4()
            .child(
                v_flex()
                    .gap_1()
                    .child(self.render_preview(cx))
                    .child(controls)
                    .children(audio_toggles),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(title)
                    .when_some(summary, |this, summary| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(summary),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(recorded),
                    )
                    .when_some(error, |this, error| {
                        this.child(div().text_xs().text_color(theme.danger).child(error))
                    }),
            )
            .child(actions)
            .child(div().flex_none().h(px(1.)).bg(theme.border))
            .child(trim)
            .child(div().flex_none().h(px(1.)).bg(theme.border))
            .child(
                h_flex().child(
                    Button::new("delete-clip")
                        .danger()
                        .ghost()
                        .small()
                        .icon(IconName::Trash)
                        .label("Move to Recycle Bin")
                        .tooltip("Delete (Del)")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.confirm_delete(window, cx)),
                        ),
                ),
            )
    }
}

fn codec_name(code: &str) -> String {
    match code {
        "avc1" | "avc3" => "H.264".into(),
        "hvc1" | "hev1" => "HEVC".into(),
        "av01" => "AV1".into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn muting_removes_tracks_and_unmuting_restores_all() {
        let all = names(&["Desktop + mic", "Desktop audio", "Microphone"]);
        let full = Sources::of(&all, None);
        assert_eq!(full.game, Some(true));
        assert_eq!(full.keep_after_toggle(false), Some(vec!["Desktop audio"]));
        assert_eq!(full.keep_after_toggle(true), Some(vec!["Microphone"]));

        let mic_muted = Sources::of(&names(&["Desktop audio"]), Some(&all));
        assert_eq!(
            mic_muted,
            Sources {
                game: Some(true),
                mic: Some(false)
            }
        );
        assert_eq!(mic_muted.keep_after_toggle(false), None);
        assert_eq!(mic_muted.keep_after_toggle(true), Some(vec![]));
    }

    #[test]
    fn mixed_or_single_tracks_offer_only_what_exists() {
        let mixed = Sources::of(&names(&["Desktop + mic"]), None);
        assert_eq!(
            mixed,
            Sources {
                game: None,
                mic: None
            }
        );
        let desktop_only = Sources::of(&names(&["Desktop audio"]), None);
        assert_eq!(desktop_only.mic, None);
        assert_eq!(desktop_only.keep_after_toggle(true), Some(vec![]));
        let silenced = Sources::of(&[], Some(&names(&["Desktop audio"])));
        assert_eq!(silenced.keep_after_toggle(true), None);
    }

    #[test]
    fn filmstrip_frames_snap_back_to_keyframes() {
        let keyframes = [0.0, 1.0, 2.0, 3.0];
        let times = filmstrip_times(4.0, &keyframes);
        assert_eq!(times.len(), FILMSTRIP_FRAMES);
        let expected: Vec<f64> = [0.0, 0.0, 1.0, 1.0, 2.0, 2.0, 3.0, 3.0]
            .iter()
            .map(|k| k + KEYFRAME_MARGIN)
            .collect();
        assert_eq!(times, expected);
    }
}
