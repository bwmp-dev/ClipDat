use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use chrono::Local;
use gpui::{
    AnyElement, AppContext, Context, Entity, FocusHandle, Focusable, Hsla, ImageSource,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Subscription, Task, Window, actions, div, img,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable, StyledExt, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    kbd::Kbd,
    menu::{DropdownMenu, PopupMenuItem},
    notification::Notification,
    scroll::ScrollableElement,
    tooltip::Tooltip,
    v_flex,
};
use protocol::{Config, Request, Response, SourceChoice, Status, WindowTarget};

use crate::clips::{self, Clip, day_label, format_duration};
use crate::details::{ClipDetails, DetailsEvent};
use crate::hover::HoverPreview;
use crate::preview::{THUMBNAIL_WIDTH, to_image};
use crate::settings::{SettingsEvent, SettingsPanel, SettingsSection};

actions!(
    clipdat,
    [
        SelectNext,
        SelectPrevious,
        SelectAbove,
        SelectBelow,
        PlaySelected,
        TogglePlayback,
        DeleteSelected,
        RenameSelected,
        CopySelected,
        FocusSearch,
        ToggleSettings,
        GoBack,
    ]
);

/// Key context of the clip grid; arrow keys and clip shortcuts only apply while it has focus.
pub const LIBRARY_CONTEXT: &str = "ClipLibrary";
pub const APP_CONTEXT: &str = "ClipDat";

const STATUS_INTERVAL: Duration = Duration::from_secs(1);
const LIBRARY_INTERVAL: Duration = Duration::from_secs(2);
const INSPECTOR_WIDTH: f32 = 380.;
const CARD_MIN_WIDTH: f32 = 200.;
const GRID_GAP: f32 = 16.;
const GRID_PADDING: f32 = 24.;

enum RecorderState {
    Connecting,
    Running(Box<Status>),
    NotRunning,
    Unreachable(String),
}

/// Which clips the grid shows, besides the search.
#[derive(Clone, PartialEq, Eq)]
enum Filter {
    All,
    Favorites,
    Game(String),
}

enum Library {
    Loading,
    Ready(Vec<Clip>),
    MissingFolder,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Library,
    Settings,
}

/// A clip's thumbnail and length, tied to the file version they were read from.
struct Thumbnail {
    modified: SystemTime,
    image: Option<Arc<RenderImage>>,
    duration: Option<f64>,
}

pub struct ClipDatApp {
    settings: Entity<SettingsPanel>,
    view: View,
    config: Option<Config>,
    library: Library,
    scanning: bool,
    selected: Option<PathBuf>,
    details: Option<(Entity<ClipDetails>, Subscription)>,
    thumbnails: HashMap<PathBuf, Thumbnail>,
    loading_thumbnail: bool,
    /// Images no longer shown, released from the GPU atlas on the next render.
    stale_images: Vec<Arc<RenderImage>>,
    failed_checks: usize,
    recorder: RecorderState,
    /// Open windows, for choosing what to record from the top bar.
    windows: Vec<WindowTarget>,
    saving: bool,
    search: Entity<InputState>,
    library_focus: FocusHandle,
    /// Columns in the last rendered grid, for moving the selection up and down.
    grid_columns: usize,
    hover: Option<HoverPreview>,
    favorites: HashSet<String>,
    filter: Filter,
    _poll_tasks: [Task<()>; 2],
    _subscriptions: Vec<Subscription>,
}

impl ClipDatApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = cx.new(|cx| SettingsPanel::new(window, cx));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search clips"));
        let subscriptions = vec![
            cx.subscribe(
                &settings,
                |this, _, event: &SettingsEvent, cx| match event {
                    SettingsEvent::ConfigChanged(config) => this.set_config((**config).clone(), cx),
                    SettingsEvent::ChecksChanged { failed } => {
                        this.failed_checks = *failed;
                        cx.notify();
                    }
                    SettingsEvent::FirstRun => {
                        this.view = View::Settings;
                        cx.notify();
                    }
                    SettingsEvent::Close => {
                        this.view = View::Library;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
        ];

        let status_task = cx.spawn(async move |this, cx| {
            loop {
                let (state, windows) = cx
                    .background_spawn(async {
                        let state = query_status();
                        let windows = match &state {
                            RecorderState::Running(_) => list_windows(),
                            _ => Vec::new(),
                        };
                        (state, windows)
                    })
                    .await;
                if this
                    .update(cx, |app, cx| {
                        app.windows = windows;
                        app.set_recorder_state(state, cx)
                    })
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(STATUS_INTERVAL).await;
            }
        });
        let library_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LIBRARY_INTERVAL).await;
                if this.update(cx, |app, cx| app.refresh_library(cx)).is_err() {
                    break;
                }
            }
        });

        let library_focus = cx.focus_handle();
        window.focus(&library_focus, cx);
        Self {
            settings,
            view: View::Library,
            config: None,
            library: Library::Loading,
            scanning: false,
            selected: None,
            details: None,
            thumbnails: HashMap::new(),
            loading_thumbnail: false,
            stale_images: Vec::new(),
            failed_checks: 0,
            recorder: RecorderState::Connecting,
            windows: Vec::new(),
            saving: false,
            search,
            library_focus,
            grid_columns: 1,
            hover: None,
            favorites: HashSet::new(),
            filter: Filter::All,
            _poll_tasks: [status_task, library_task],
            _subscriptions: subscriptions,
        }
    }

    fn set_config(&mut self, config: Config, cx: &mut Context<Self>) {
        let dir_changed = self
            .config
            .as_ref()
            .is_none_or(|old| old.clips_dir != config.clips_dir);
        self.config = Some(config);
        if dir_changed {
            self.library = Library::Loading;
            self.refresh_library(cx);
        }
        cx.notify();
    }

    fn set_recorder_state(&mut self, state: RecorderState, cx: &mut Context<Self>) {
        let previous_clip = match &self.recorder {
            RecorderState::Running(status) => status.last_clip.clone(),
            _ => None,
        };
        if let RecorderState::Running(status) = &state
            && status.last_clip.is_some()
            && status.last_clip != previous_clip
        {
            self.refresh_library(cx);
        }
        let heard = match &state {
            RecorderState::Running(status) => status.last_heard.clone(),
            _ => None,
        };
        self.settings
            .update(cx, |settings, cx| settings.set_last_heard(heard, cx));
        self.recorder = state;
        cx.notify();
    }

    fn refresh_library(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.config.as_ref().map(|config| config.clips_dir.clone()) else {
            return;
        };
        if self.scanning {
            return;
        }
        self.scanning = true;
        cx.spawn(async move |this, cx| {
            let scan_dir = dir.clone();
            let (result, favorites) = cx
                .background_spawn(async move {
                    // An unreadable favorites file shows as no favorites; cleanup reports it.
                    let favorites = protocol::load_favorites(&scan_dir).unwrap_or_default();
                    (clips::scan(&scan_dir), favorites)
                })
                .await;
            this.update(cx, |app, cx| {
                app.set_favorites(favorites, cx);
                app.apply_scan(&dir, result, cx)
            })
        })
        .detach();
    }

    fn apply_scan(&mut self, dir: &Path, result: io::Result<Vec<Clip>>, cx: &mut Context<Self>) {
        self.scanning = false;
        let current_dir = self
            .config
            .as_ref()
            .map(|config| config.clips_dir.as_path());
        if current_dir != Some(dir) {
            self.refresh_library(cx);
            return;
        }
        self.library = match result {
            Ok(clips) => {
                if let Library::Ready(existing) = &self.library
                    && *existing == clips
                {
                    return;
                }
                Library::Ready(clips)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Library::MissingFolder,
            Err(e) => Library::Failed(e.to_string()),
        };
        self.prune_thumbnails();
        self.sync_details(cx);
        self.load_next_thumbnail(cx);
        cx.notify();
    }

    fn set_favorites(&mut self, favorites: HashSet<String>, cx: &mut Context<Self>) {
        if self.favorites == favorites {
            return;
        }
        self.favorites = favorites;
        self.sync_details_favorite(cx);
        cx.notify();
    }

    fn is_favorite(&self, path: &Path) -> bool {
        path.file_name()
            .is_some_and(|name| self.favorites.contains(name.to_string_lossy().as_ref()))
    }

    fn toggle_favorite(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let favorite = !self.is_favorite(&path);
        match clips::set_favorite(&path, favorite) {
            Ok(()) => {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                if favorite {
                    self.favorites.insert(name);
                } else {
                    self.favorites.remove(&name);
                }
                self.sync_details_favorite(cx);
            }
            Err(e) => window.push_notification(
                Notification::error(format!("Couldn't update favorites: {e}")),
                cx,
            ),
        }
        cx.notify();
    }

    fn sync_details_favorite(&mut self, cx: &mut Context<Self>) {
        if let Some((details, _)) = &self.details {
            let favorite = self.is_favorite(&details.read(cx).path().clone());
            details.update(cx, |details, cx| details.set_favorite(favorite, cx));
        }
    }

    fn select(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.selected = path;
        self.sync_details(cx);
        cx.notify();
    }

    /// Keeps the inspector showing the selected clip, and drops it once that clip is gone.
    fn sync_details(&mut self, cx: &mut Context<Self>) {
        let clip = self.selected_clip().cloned();
        let current = self
            .details
            .as_ref()
            .map(|(details, _)| details.read(cx).path().clone());
        if clip.as_ref().map(|c| &c.path) == current.as_ref() {
            return;
        }
        if let Some((details, _)) = self.details.take() {
            let images = details.update(cx, |details, _| details.take_images());
            self.stale_images.extend(images);
        }
        if let Some(clip) = clip {
            let details = cx.new(|cx| ClipDetails::new(clip, cx));
            let subscription =
                cx.subscribe(&details, |this, _, event: &DetailsEvent, cx| match event {
                    DetailsEvent::LibraryChanged(select) => {
                        this.selected = select.clone();
                        this.refresh_library(cx);
                    }
                    DetailsEvent::Close => this.select(None, cx),
                    DetailsEvent::ToggleFavorite => {
                        if let Some(path) = this.selected.clone() {
                            let favorite = !this.is_favorite(&path);
                            if clips::set_favorite(&path, favorite).is_ok() {
                                this.refresh_library(cx);
                            }
                            let name = path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned();
                            if favorite {
                                this.favorites.insert(name);
                            } else {
                                this.favorites.remove(&name);
                            }
                            this.sync_details_favorite(cx);
                            cx.notify();
                        }
                    }
                });
            self.details = Some((details, subscription));
            self.sync_details_favorite(cx);
        }
    }

    fn prune_thumbnails(&mut self) {
        let Library::Ready(clips) = &self.library else {
            return;
        };
        let current: HashMap<&PathBuf, SystemTime> =
            clips.iter().map(|c| (&c.path, c.modified)).collect();
        let stale: Vec<PathBuf> = self
            .thumbnails
            .iter()
            .filter(|(path, thumb)| current.get(path) != Some(&thumb.modified))
            .map(|(path, _)| path.clone())
            .collect();
        for path in stale {
            if let Some(image) = self.thumbnails.remove(&path).and_then(|t| t.image) {
                self.stale_images.push(image);
            }
        }
    }

    /// Decodes thumbnails one at a time, newest clip first, so the grid fills in from the top.
    fn load_next_thumbnail(&mut self, cx: &mut Context<Self>) {
        if self.loading_thumbnail {
            return;
        }
        let Library::Ready(clips) = &self.library else {
            return;
        };
        let Some(clip) = clips
            .iter()
            .find(|c| !self.thumbnails.contains_key(&c.path))
            .cloned()
        else {
            return;
        };
        self.loading_thumbnail = true;
        cx.spawn(async move |this, cx| {
            let path = clip.path.clone();
            let (frame, info) = cx
                .background_spawn(async move {
                    (
                        media::frame::frame_at(&path, 0.0, THUMBNAIL_WIDTH),
                        media::trim::probe(&path),
                    )
                })
                .await;
            this.update(cx, |app, cx| {
                app.loading_thumbnail = false;
                app.thumbnails.insert(
                    clip.path,
                    Thumbnail {
                        modified: clip.modified,
                        image: frame.ok().map(to_image),
                        duration: info.ok().map(|info| info.duration),
                    },
                );
                app.load_next_thumbnail(cx);
                cx.notify();
            })
        })
        .detach();
    }

    /// Starts or stops the thumbnail preview as the pointer enters or leaves a card's thumbnail.
    fn hover_clip(&mut self, path: PathBuf, hovered: bool, cx: &mut Context<Self>) {
        let current = self.hover.as_ref().map(|h| &h.path);
        if hovered {
            if current == Some(&path) {
                return;
            }
            self.stop_hover();
            let duration = self
                .thumbnails
                .get(&path)
                .and_then(|t| t.duration)
                .unwrap_or(0.0);
            self.hover = Some(HoverPreview::start(path, duration, cx));
        } else if current == Some(&path) {
            self.stop_hover();
        }
        cx.notify();
    }

    fn stop_hover(&mut self) {
        if let Some(frame) = self.hover.take().and_then(HoverPreview::stop) {
            self.stale_images.push(frame);
        }
    }

    pub fn show_hover_frame(
        &mut self,
        path: &Path,
        image: Arc<RenderImage>,
        progress: f32,
        cx: &mut Context<Self>,
    ) {
        match self.hover.as_mut() {
            Some(hover) if hover.path == path => {
                self.stale_images.extend(hover.frame.replace(image));
                hover.progress = progress;
                cx.notify();
            }
            // A frame that arrived after the pointer moved on.
            _ => self.stale_images.push(image),
        }
    }

    fn selected_clip(&self) -> Option<&Clip> {
        let Library::Ready(clips) = &self.library else {
            return None;
        };
        let selected = self.selected.as_ref()?;
        clips.iter().find(|clip| &clip.path == selected)
    }

    fn query(&self, cx: &Context<Self>) -> String {
        self.search.read(cx).value().to_string()
    }

    /// Clips matching the search, grouped by day, newest first.
    fn groups(&self, cx: &Context<Self>) -> Vec<(String, Vec<Clip>)> {
        let Library::Ready(clips) = &self.library else {
            return Vec::new();
        };
        let query = self.query(cx);
        let today = Local::now().date_naive();
        let mut groups: Vec<(chrono::NaiveDate, Vec<Clip>)> = Vec::new();
        let wanted = |clip: &Clip| match &self.filter {
            Filter::All => true,
            Filter::Favorites => self.is_favorite(&clip.path),
            Filter::Game(game) => clip.game().as_deref() == Some(game.as_str()),
        };
        for clip in clips.iter().filter(|c| c.matches(&query) && wanted(c)) {
            let day = clip.day();
            match groups.last_mut() {
                Some((last, members)) if *last == day => members.push(clip.clone()),
                _ => groups.push((day, vec![clip.clone()])),
            }
        }
        groups
            .into_iter()
            .map(|(day, members)| (day_label(day, today), members))
            .collect()
    }

    fn move_selection(&mut self, direction: Direction, cx: &mut Context<Self>) {
        let groups = self.groups(cx);
        let lengths: Vec<usize> = groups.iter().map(|(_, g)| g.len()).collect();
        let position = self.selected.as_ref().and_then(|selected| {
            groups.iter().enumerate().find_map(|(g, (_, members))| {
                members
                    .iter()
                    .position(|c| &c.path == selected)
                    .map(|i| (g, i))
            })
        });
        let target = match position {
            Some(position) => step(&lengths, position, self.grid_columns, direction),
            None => (!lengths.is_empty()).then_some((0, 0)),
        };
        if let Some((g, i)) = target {
            self.select(Some(groups[g].1[i].path.clone()), cx);
        }
    }

    fn with_details(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut ClipDetails, &mut Window, &mut Context<ClipDetails>),
    ) {
        if let Some((details, _)) = &self.details {
            details.update(cx, |details, cx| action(details, window, cx));
        }
    }

    fn save_clip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.saving = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async { protocol::send(&Request::SaveClip) })
                .await;
            this.update_in(cx, |app, window, cx| {
                app.saving = false;
                match result {
                    Ok(Response::ClipSaved(path)) => {
                        let name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        window
                            .push_notification(Notification::success(format!("Saved {name}")), cx);
                        app.view = View::Library;
                        app.select(Some(path), cx);
                        app.refresh_library(cx);
                    }
                    Ok(Response::Error(e)) => window.push_notification(
                        Notification::error(format!("Couldn't save clip: {e}")),
                        cx,
                    ),
                    Ok(other) => window.push_notification(
                        Notification::error(format!(
                            "Unexpected response from the recorder: {other:?}"
                        )),
                        cx,
                    ),
                    Err(e) => window.push_notification(
                        Notification::error(format!("Couldn't reach the recorder: {e}")),
                        cx,
                    ),
                }
                cx.notify();
            })
        })
        .detach();
    }

    fn start_recorder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match clips::start_recorder() {
            Ok(()) => {
                self.recorder = RecorderState::Connecting;
                cx.notify();
            }
            Err(e) => window.push_notification(
                Notification::error(format!("Couldn't start the recorder: {e}")),
                cx,
            ),
        }
    }

    fn set_source(&mut self, choice: SourceChoice, window: &mut Window, cx: &mut Context<Self>) {
        if let RecorderState::Running(status) = &mut self.recorder {
            status.choice = choice.clone();
            cx.notify();
        }
        cx.spawn_in(window, async move |_, cx| {
            let result = cx
                .background_spawn(async move { protocol::send(&Request::SetSource(choice)) })
                .await;
            let error = match result {
                Ok(Response::Ok) => return,
                Ok(Response::Error(e)) => e,
                Ok(other) => format!("unexpected response {other:?}"),
                Err(e) => e.to_string(),
            };
            let _ = cx.update(|window, cx| {
                window.push_notification(
                    Notification::error(format!("Couldn't change what's recorded: {error}")),
                    cx,
                )
            });
        })
        .detach();
    }

    /// Auto, the monitor, the listed games, then other open windows.
    fn render_source_menu(
        &self,
        status: &Status,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let games = self
            .config
            .as_ref()
            .map(|config| config.games.clone())
            .unwrap_or_default();
        let choice = status.choice.clone();
        let label: SharedString = match &choice {
            SourceChoice::Auto => "Auto".into(),
            SourceChoice::Monitor => "Monitor".into(),
            SourceChoice::Window(target) => target.title.clone().into(),
        };
        let windows = self.windows.clone();
        let app = cx.entity().downgrade();
        Button::new("record-source")
            .outline()
            .small()
            .label(label)
            .dropdown_caret(true)
            .tooltip("Choose what to record")
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, move |menu, _, _| {
                let item = |label: String, entry: SourceChoice, checked: bool| {
                    let app = app.clone();
                    PopupMenuItem::new(label)
                        .checked(checked)
                        .on_click(move |_, window, cx| {
                            let _ =
                                app.update(cx, |app, cx| app.set_source(entry.clone(), window, cx));
                        })
                };
                let window_item = |target: &WindowTarget, label: String| {
                    let checked = match &choice {
                        SourceChoice::Window(t) => {
                            t.executable.eq_ignore_ascii_case(&target.executable)
                        }
                        _ => false,
                    };
                    item(label, SourceChoice::Window(target.clone()), checked)
                };
                let running = |target: &WindowTarget| {
                    windows
                        .iter()
                        .any(|w| w.executable.eq_ignore_ascii_case(&target.executable))
                };
                let mut menu = menu
                    .max_h(px(420.))
                    .scrollable(true)
                    .item(item(
                        "Auto: your games".into(),
                        SourceChoice::Auto,
                        choice == SourceChoice::Auto,
                    ))
                    .item(item(
                        "Entire monitor".into(),
                        SourceChoice::Monitor,
                        choice == SourceChoice::Monitor,
                    ));
                if !games.is_empty() {
                    menu = menu.separator().label("Your games");
                    for game in &games {
                        let label = if running(game) {
                            game.title.clone()
                        } else {
                            format!("{} (not running)", game.title)
                        };
                        menu = menu.item(window_item(game, label));
                    }
                }
                let others: Vec<&WindowTarget> = windows
                    .iter()
                    .filter(|w| {
                        !games
                            .iter()
                            .any(|g| g.executable.eq_ignore_ascii_case(&w.executable))
                    })
                    .collect();
                if !others.is_empty() {
                    menu = menu.separator().label("Open windows");
                    for window in others {
                        menu = menu.item(window_item(window, window.title.clone()));
                    }
                }
                menu
            })
    }

    fn open_settings(&mut self, section: Option<SettingsSection>, cx: &mut Context<Self>) {
        if let Some(section) = section {
            self.settings
                .update(cx, |settings, cx| settings.show_section(section, cx));
        }
        self.view = View::Settings;
        cx.notify();
    }

    fn render_top_bar(&self, viewport_width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let compact = viewport_width < 1000.;
        let library_empty = matches!(&self.library, Library::Ready(clips) if clips.is_empty())
            || matches!(self.library, Library::MissingFolder);
        let settings_dirty = self.settings.read(cx).is_dirty(cx);
        let source_menu = match &self.recorder {
            RecorderState::Running(status) => Some(self.render_source_menu(status, cx)),
            _ => None,
        };
        let theme = cx.theme();
        let (dot, title, detail): (Hsla, SharedString, Option<SharedString>) = match &self.recorder
        {
            RecorderState::Connecting => (theme.muted_foreground, "Connecting…".into(), None),
            RecorderState::NotRunning => (
                theme.muted_foreground,
                "Recorder off".into(),
                Some("Start it to capture clips".into()),
            ),
            RecorderState::Unreachable(e) => (
                theme.danger,
                "Recorder unreachable".into(),
                Some(e.clone().into()),
            ),
            RecorderState::Running(status) => match &status.error {
                Some(e) => (
                    theme.danger,
                    "Recording stopped".into(),
                    Some(e.clone().into()),
                ),
                None if status.recording => (
                    theme.success,
                    "Recording".into(),
                    Some(
                        if compact {
                            format!("{:.0} s ready", status.buffered_seconds.floor())
                        } else {
                            format!(
                                "{} · {}×{} · {} fps · {:.0} s ready",
                                status.game.as_ref().unwrap_or(&status.source),
                                status.width,
                                status.height,
                                status.fps,
                                status.buffered_seconds.floor()
                            )
                        }
                        .into(),
                    ),
                ),
                None => (theme.warning, "Recorder idle".into(), None),
            },
        };
        let running = matches!(self.recorder, RecorderState::Running(_));
        let not_running = matches!(self.recorder, RecorderState::NotRunning);
        let hotkey = self.config.as_ref().map(|config| config.hotkey.clone());
        let in_settings = self.view == View::Settings;

        h_flex()
            .h(px(56.))
            .flex_none()
            .px_4()
            .gap_4()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .child(
                h_flex()
                    .gap_2()
                    .flex_none()
                    .child(brand_mark(theme.foreground))
                    .child(div().text_base().font_semibold().child("ClipDat")),
            )
            .child(div().w(px(1.)).h(px(20.)).bg(theme.border))
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(div().flex_none().size(px(8.)).rounded_full().bg(dot))
                    .child(div().flex_none().text_sm().font_medium().child(title))
                    .when_some(detail, |this, detail| {
                        this.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(detail),
                        )
                    }),
            )
            .children(source_menu)
            .when(self.view == View::Library && !library_empty, |this| {
                this.child(
                    div().w(px(220.)).min_w(px(140.)).child(
                        Input::new(&self.search).small().cleanable(true).prefix(
                            Icon::new(IconName::Search)
                                .small()
                                .text_color(theme.muted_foreground),
                        ),
                    ),
                )
            })
            .when(not_running && !library_empty, |this| {
                this.child(
                    Button::new("start-recorder")
                        .outline()
                        .small()
                        .label("Start recorder")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.start_recorder(window, cx)),
                        ),
                )
            })
            .child(
                Button::new("save-clip")
                    // A disabled red button reads as broken; off-state is neutral instead.
                    .when(running, |this| this.primary())
                    .when(!running, |this| this.outline())
                    .small()
                    .label("Save clip")
                    .loading(self.saving)
                    .disabled(!running || self.saving)
                    .map(|this| match (running, hotkey) {
                        (false, _) => this.tooltip("Start the recorder to save clips"),
                        (true, Some(hotkey)) => {
                            this.tooltip(format!("Save the replay buffer ({hotkey})"))
                        }
                        (true, None) => this,
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.save_clip(window, cx))),
            )
            .child(
                div()
                    .relative()
                    .child(
                        Button::new("toggle-settings")
                            .ghost()
                            .small()
                            .icon(IconName::Settings)
                            .selected(in_settings)
                            .tooltip(if settings_dirty {
                                "Settings: unsaved changes (Ctrl+,)"
                            } else {
                                "Settings (Ctrl+,)"
                            })
                            .accessibility_label(if settings_dirty {
                                "Settings, unsaved changes"
                            } else {
                                "Settings"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_settings(&ToggleSettings, window, cx)
                            })),
                    )
                    .when(settings_dirty && !in_settings, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(2.))
                                .right(px(2.))
                                .size(px(7.))
                                .rounded_full()
                                .bg(theme.warning),
                        )
                    }),
            )
    }

    fn render_check_banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let failed = self.failed_checks;
        h_flex()
            .flex_none()
            .px_4()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.warning.opacity(0.1))
            .child(
                Icon::new(IconName::TriangleAlert)
                    .small()
                    .text_color(theme.warning),
            )
            .child(div().flex_1().text_sm().child(if failed == 1 {
                "1 setup problem may stop ClipDat from working.".to_string()
            } else {
                format!("{failed} setup problems may stop ClipDat from working.")
            }))
            .child(
                Button::new("review-checks")
                    .outline()
                    .xsmall()
                    .label("Review")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_settings(Some(SettingsSection::System), cx)
                    })),
            )
    }

    fn render_library(&mut self, available_width: f32, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let message = match &self.library {
            Library::Loading => Some((None, "Loading clips…".to_string(), None)),
            Library::Failed(e) => Some((
                Some(IconName::TriangleAlert),
                "Can't read the clips folder".to_string(),
                Some(e.clone()),
            )),
            Library::MissingFolder => Some((Some(IconName::Inbox), String::new(), None)),
            Library::Ready(clips) if clips.is_empty() => {
                Some((Some(IconName::Inbox), String::new(), None))
            }
            Library::Ready(_) => None,
        };
        if let Some((icon, title, detail)) = message {
            if title.is_empty() {
                return self.render_empty(cx).into_any_element();
            }
            return placeholder(icon, title, detail, muted).into_any_element();
        }

        let groups = self.groups(cx);
        if groups.is_empty() {
            let query = self.query(cx);
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .child(
                    div()
                        .text_base()
                        .font_medium()
                        .child(format!("No clips match \"{}\"", query.trim())),
                )
                .child(
                    Button::new("clear-search")
                        .outline()
                        .small()
                        .label("Clear search")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.search
                                .update(cx, |search, cx| search.set_value("", window, cx));
                            cx.notify();
                        })),
                )
                .into_any_element();
        }

        let content_width = (available_width - 2. * GRID_PADDING).max(CARD_MIN_WIDTH);
        let columns = (((content_width + GRID_GAP) / (CARD_MIN_WIDTH + GRID_GAP)).floor() as usize)
            .clamp(1, 6);
        self.grid_columns = columns;
        let card_width = (content_width - GRID_GAP * (columns - 1) as f32) / columns as f32;
        let thumb_height = card_width * 9. / 16.;
        let total: usize = groups.iter().map(|(_, g)| g.len()).sum();
        let filters = self.render_filters(cx);
        let folder = self.config.as_ref().map(|c| c.clips_dir.clone());

        let mut sections = Vec::with_capacity(groups.len());
        for (g, (label, members)) in groups.into_iter().enumerate() {
            let count = members.len();
            let cards: Vec<AnyElement> = members
                .into_iter()
                .enumerate()
                .map(|(i, clip)| {
                    self.render_card(g * 10_000 + i, clip, thumb_height, cx)
                        .into_any_element()
                })
                .collect();
            sections.push(
                v_flex()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_baseline()
                            .child(div().text_sm().font_semibold().child(label))
                            .child(div().text_xs().text_color(muted).child(if count == 1 {
                                "1 clip".to_string()
                            } else {
                                format!("{count} clips")
                            })),
                    )
                    .child(
                        div()
                            .grid()
                            .grid_cols(columns as u16)
                            .gap(px(GRID_GAP))
                            .children(cards),
                    ),
            );
        }

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .flex_none()
                    .px(px(GRID_PADDING))
                    .pt_5()
                    .pb_2()
                    .gap_2()
                    .items_baseline()
                    .child(div().text_xl().font_semibold().child("Clips"))
                    .child(div().text_sm().text_color(muted).child(total.to_string()))
                    .child(div().flex_1())
                    .child(filters)
                    .when_some(folder, |this, folder| {
                        this.child(
                            Button::new("open-folder")
                                .ghost()
                                .xsmall()
                                .icon(IconName::FolderOpen)
                                .label("Open folder")
                                .tooltip(folder.display().to_string())
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    if let Err(e) = clips::open_with_default_app(&folder) {
                                        window.push_notification(
                                            Notification::error(format!(
                                                "Couldn't open the folder: {e}"
                                            )),
                                            cx,
                                        );
                                    }
                                })),
                        )
                    }),
            )
            .child(
                v_flex()
                    .id("clip-grid")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .px(px(GRID_PADDING))
                    .pt_2()
                    .pb_6()
                    .gap_6()
                    .children(sections),
            )
            .into_any_element()
    }

    fn render_card(
        &self,
        id: usize,
        clip: Clip,
        thumb_height: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let selected = self.selected.as_ref() == Some(&clip.path);
        let thumbnail = self.thumbnails.get(&clip.path);
        let preview = self.hover.as_ref().filter(|h| h.path == clip.path);
        let progress = preview.filter(|h| h.frame.is_some()).map(|h| h.progress);
        let image = preview
            .and_then(|h| h.frame.clone())
            .or_else(|| thumbnail.and_then(|t| t.image.clone()));
        let duration = thumbnail.and_then(|t| t.duration);
        let hover_path = clip.path.clone();
        let favorite_path = clip.path.clone();
        let favorite = self.is_favorite(&clip.path);
        let path = clip.path.clone();
        let focus = self.library_focus.clone();
        let border = if selected {
            theme.ring
        } else {
            gpui::transparent_black()
        };

        v_flex()
            .id(("clip", id))
            .group("card")
            .gap_2()
            .min_w_0()
            .cursor_pointer()
            .on_click(
                cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                    window.focus(&focus, cx);
                    this.select(Some(path.clone()), cx);
                    if event.click_count() == 2
                        && let Err(e) = clips::open_with_default_app(&path)
                    {
                        window.push_notification(
                            Notification::error(format!("Couldn't open clip: {e}")),
                            cx,
                        );
                    }
                }),
            )
            .child(
                div()
                    .id(("thumbnail", id))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.hover_clip(hover_path.clone(), *hovered, cx)
                    }))
                    .relative()
                    .w_full()
                    .h(px(thumb_height))
                    .rounded_lg()
                    .overflow_hidden()
                    .bg(theme.muted)
                    .border_2()
                    .border_color(border)
                    .when(!selected, |this| {
                        this.hover(|style| style.border_color(theme.border))
                    })
                    .when_some(image, |this, image| {
                        this.child(
                            img(ImageSource::Render(image))
                                .size_full()
                                .object_fit(ObjectFit::Cover),
                        )
                    })
                    .when_some(duration, |this, duration| {
                        this.child(
                            div()
                                .absolute()
                                .bottom_2()
                                .right_2()
                                .px_1p5()
                                .py_0p5()
                                .rounded_md()
                                .bg(gpui::black().opacity(0.72))
                                .text_xs()
                                .font_medium()
                                .text_color(gpui::white())
                                .child(format_duration(duration)),
                        )
                    })
                    .child(
                        div()
                            .id(("favorite", id))
                            .absolute()
                            .top_2()
                            .left_2()
                            .p_1()
                            .rounded_md()
                            .bg(gpui::black().opacity(0.6))
                            .when(!favorite, |this| {
                                this.invisible()
                                    .group_hover("card", |style| style.visible())
                            })
                            .child(Icon::new(IconName::Star).small().text_color(if favorite {
                                theme.warning
                            } else {
                                gpui::white()
                            }))
                            .tooltip(move |window, cx| {
                                Tooltip::new(if favorite {
                                    "Remove from favorites"
                                } else {
                                    "Add to favorites"
                                })
                                .build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.toggle_favorite(favorite_path.clone(), window, cx);
                            })),
                    )
                    .when_some(progress, |this, progress| {
                        this.child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .h(px(3.))
                                .w(gpui::relative(progress))
                                .bg(theme.primary),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_0p5()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .truncate()
                            .when(selected, |this| this.text_color(theme.foreground))
                            .child(clip.display_title()),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        if protocol::parse_clip_stem(clip.title()).is_some() {
                            // Generated titles already end with the time.
                            clip.size_label()
                        } else {
                            format!("{} · {}", clip.time_label(), clip.size_label())
                        },
                    )),
            )
    }

    /// All / Favorites / one chip per game, shown when there is something to filter by.
    fn render_filters(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let mut games: Vec<String> = match &self.library {
            Library::Ready(clips) => clips.iter().filter_map(Clip::game).collect(),
            _ => Vec::new(),
        };
        games.sort_by_key(|g| g.to_lowercase());
        games.dedup();
        let mut options = vec![(Filter::All, "All".to_string())];
        if !self.favorites.is_empty() || self.filter == Filter::Favorites {
            options.push((Filter::Favorites, "Favorites".to_string()));
        }
        options.extend(games.into_iter().map(|g| (Filter::Game(g.clone()), g)));
        let show = options.len() > 1;
        h_flex().gap_1().when(show, |this| {
            this.children(
                options
                    .into_iter()
                    .enumerate()
                    .map(|(ix, (filter, label))| {
                        let selected = self.filter == filter;
                        Button::new(("filter", ix))
                            .ghost()
                            .xsmall()
                            .label(label)
                            .selected(selected)
                            .when(filter == Filter::Favorites, |this| {
                                this.icon(IconName::Star)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.filter = filter.clone();
                                cx.notify();
                            }))
                    }),
            )
        })
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let hotkey = self
            .config
            .as_ref()
            .map_or("Alt+F10".to_string(), |c| c.hotkey.clone());
        let seconds = self.config.as_ref().map_or(30, |c| c.replay_seconds);
        let phrase = self
            .config
            .as_ref()
            .filter(|c| c.voice_clip)
            .and_then(|c| c.voice_phrases.first())
            .map(|p| p.phrase.clone());
        let not_running = matches!(self.recorder, RecorderState::NotRunning);

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_4()
            .p_8()
            .child(
                div()
                    .size(px(64.))
                    .rounded_2xl()
                    .bg(theme.muted)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::Inbox)
                            .size(px(28.))
                            .text_color(theme.muted_foreground),
                    ),
            )
            .child(div().text_xl().font_semibold().child("No clips yet"))
            .child(
                h_flex()
                    .gap_1p5()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Press")
                    .child(hotkey_kbd(&hotkey))
                    .child(format!(
                        "while you play to save the last {seconds} seconds."
                    )),
            )
            .when_some(phrase, |this, phrase| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(format!("Or just say \u{201c}{phrase}\u{201d}.")),
                )
            })
            .when(not_running, |this| {
                this.child(
                    Button::new("start-recorder-empty")
                        .primary()
                        .label("Start recorder")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.start_recorder(window, cx)),
                        ),
                )
            })
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(Direction::Next, cx);
    }

    fn select_previous(&mut self, _: &SelectPrevious, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(Direction::Previous, cx);
    }

    fn select_above(&mut self, _: &SelectAbove, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(Direction::Up, cx);
    }

    fn select_below(&mut self, _: &SelectBelow, _: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(Direction::Down, cx);
    }

    fn play_selected(&mut self, _: &PlaySelected, window: &mut Window, cx: &mut Context<Self>) {
        self.with_details(window, cx, |details, window, cx| details.play(window, cx));
    }

    fn toggle_playback(&mut self, _: &TogglePlayback, window: &mut Window, cx: &mut Context<Self>) {
        self.with_details(window, cx, |details, window, cx| {
            details.toggle_playback(window, cx)
        });
    }

    fn delete_selected(&mut self, _: &DeleteSelected, window: &mut Window, cx: &mut Context<Self>) {
        self.with_details(window, cx, |details, window, cx| {
            details.confirm_delete(window, cx)
        });
    }

    fn rename_selected(&mut self, _: &RenameSelected, window: &mut Window, cx: &mut Context<Self>) {
        self.with_details(window, cx, |details, window, cx| {
            details.start_rename(window, cx)
        });
    }

    fn copy_selected(&mut self, _: &CopySelected, window: &mut Window, cx: &mut Context<Self>) {
        self.with_details(window, cx, |details, window, cx| details.copy(window, cx));
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.view = View::Library;
        self.search
            .update(cx, |search, cx| search.focus(window, cx));
        cx.notify();
    }

    fn toggle_settings(&mut self, _: &ToggleSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.view = match self.view {
            View::Library => View::Settings,
            View::Settings => {
                window.focus(&self.library_focus, cx);
                View::Library
            }
        };
        cx.notify();
    }

    fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        match self.view {
            View::Settings => {
                self.view = View::Library;
                window.focus(&self.library_focus, cx);
            }
            View::Library => self.select(None, cx),
        }
        cx.notify();
    }
}

/// A neutral ring: a solid red dot here would read as a "recording" light next to the real status.
fn brand_mark(color: Hsla) -> impl IntoElement {
    div()
        .size(px(14.))
        .rounded_full()
        .border_2()
        .border_color(color)
        .flex()
        .items_center()
        .justify_center()
        .child(div().size(px(4.)).rounded_full().bg(color))
}

/// Renders a hotkey such as `Alt+F10` as a key cap.
fn hotkey_kbd(hotkey: &str) -> Kbd {
    Kbd::label(hotkey.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Next,
    Previous,
    Up,
    Down,
}

/// Moves a `(group, index)` position through day groups laid out in grids of `columns`.
/// Up and down keep the column where possible, crossing into the neighbouring group at its edges.
fn step(
    lengths: &[usize],
    (group, index): (usize, usize),
    columns: usize,
    direction: Direction,
) -> Option<(usize, usize)> {
    let columns = columns.max(1);
    match direction {
        Direction::Next if index + 1 < lengths[group] => Some((group, index + 1)),
        Direction::Next => (group + 1 < lengths.len()).then_some((group + 1, 0)),
        Direction::Previous if index > 0 => Some((group, index - 1)),
        Direction::Previous => group.checked_sub(1).map(|g| (g, lengths[g] - 1)),
        Direction::Down if index + columns < lengths[group] => Some((group, index + columns)),
        Direction::Down => {
            // On the last row of this group, but a shorter row below may still exist.
            let last_row_start = (lengths[group] - 1) / columns * columns;
            if index < last_row_start {
                Some((group, lengths[group] - 1))
            } else if group + 1 < lengths.len() {
                Some((group + 1, (index % columns).min(lengths[group + 1] - 1)))
            } else {
                None
            }
        }
        Direction::Up if index >= columns => Some((group, index - columns)),
        Direction::Up => group.checked_sub(1).map(|g| {
            let last_row_start = (lengths[g] - 1) / columns * columns;
            (g, (last_row_start + index % columns).min(lengths[g] - 1))
        }),
    }
}

fn placeholder(
    icon: Option<IconName>,
    title: String,
    detail: Option<String>,
    color: Hsla,
) -> impl IntoElement {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_2()
        .p_6()
        .when_some(icon, |this, icon| {
            this.child(Icon::new(icon).size(px(28.)).text_color(color))
        })
        .child(div().text_sm().font_medium().child(title))
        .when_some(detail, |this, detail| {
            this.child(
                div()
                    .max_w(px(420.))
                    .text_center()
                    .text_xs()
                    .text_color(color)
                    .child(detail),
            )
        })
}

/// Empty when the recorder can't list them; the top bar then only offers Auto and the monitor.
fn list_windows() -> Vec<WindowTarget> {
    match protocol::send(&Request::ListWindows) {
        Ok(Response::Windows(windows)) => windows,
        _ => Vec::new(),
    }
}

fn query_status() -> RecorderState {
    match protocol::send(&Request::Status) {
        Ok(Response::Status(status)) => RecorderState::Running(Box::new(status)),
        Ok(Response::Error(e)) => RecorderState::Unreachable(e),
        Ok(other) => RecorderState::Unreachable(format!("unexpected response {other:?}")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => RecorderState::NotRunning,
        Err(e) => RecorderState::Unreachable(e.to_string()),
    }
}

impl Focusable for ClipDatApp {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.library_focus.clone()
    }
}

impl Render for ClipDatApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.stale_images.drain(..) {
            let _ = window.drop_image(image);
        }
        let in_settings = self.view == View::Settings;
        self.settings
            .update(cx, |settings, _| settings.set_visible(in_settings));
        let viewport = f32::from(window.viewport_size().width);
        let show_inspector = self.details.is_some();
        let library_width = viewport - if show_inspector { INSPECTOR_WIDTH } else { 0. };

        let body = match self.view {
            View::Settings => div()
                .flex_1()
                .min_h_0()
                .child(self.settings.clone())
                .into_any_element(),
            View::Library => {
                let library = self.render_library(library_width, cx);
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("library")
                            .key_context(LIBRARY_CONTEXT)
                            .track_focus(&self.library_focus)
                            .on_action(cx.listener(Self::select_next))
                            .on_action(cx.listener(Self::select_previous))
                            .on_action(cx.listener(Self::select_above))
                            .on_action(cx.listener(Self::select_below))
                            .on_action(cx.listener(Self::play_selected))
                            .on_action(cx.listener(Self::toggle_playback))
                            .on_action(cx.listener(Self::delete_selected))
                            .on_action(cx.listener(Self::rename_selected))
                            .on_action(cx.listener(Self::copy_selected))
                            .flex_1()
                            .min_w_0()
                            .child(library),
                    )
                    .when_some(self.details.as_ref(), |this, (details, _)| {
                        this.child(
                            div()
                                .w(px(INSPECTOR_WIDTH))
                                .flex_none()
                                .border_l_1()
                                .border_color(cx.theme().border)
                                .bg(cx.theme().sidebar)
                                .child(details.clone()),
                        )
                    })
                    .into_any_element()
            }
        };

        v_flex()
            .size_full()
            .key_context(APP_CONTEXT)
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(Self::toggle_settings))
            .on_action(cx.listener(Self::go_back))
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_top_bar(viewport, cx))
            .when(self.failed_checks > 0, |this| {
                this.child(self.render_check_banner(cx))
            })
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn horizontal_steps_cross_group_edges() {
        let lengths = [3, 2];
        assert_eq!(step(&lengths, (0, 2), 3, Direction::Next), Some((1, 0)));
        assert_eq!(step(&lengths, (1, 0), 3, Direction::Previous), Some((0, 2)));
        assert_eq!(step(&lengths, (1, 1), 3, Direction::Next), None);
        assert_eq!(step(&lengths, (0, 0), 3, Direction::Previous), None);
    }

    #[test]
    fn vertical_steps_keep_the_column() {
        // Group 0 has two rows of three (one short), group 1 one row of two.
        let lengths = [5, 2];
        assert_eq!(step(&lengths, (0, 1), 3, Direction::Down), Some((0, 4)));
        assert_eq!(step(&lengths, (0, 2), 3, Direction::Down), Some((0, 4)));
        assert_eq!(step(&lengths, (0, 4), 3, Direction::Down), Some((1, 1)));
        assert_eq!(step(&lengths, (1, 1), 3, Direction::Up), Some((0, 4)));
        assert_eq!(step(&lengths, (1, 0), 3, Direction::Up), Some((0, 3)));
        assert_eq!(step(&lengths, (0, 4), 3, Direction::Up), Some((0, 1)));
        assert_eq!(step(&lengths, (1, 1), 3, Direction::Down), None);
    }
}
