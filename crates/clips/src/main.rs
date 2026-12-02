#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clips;
mod details;
mod hover;
mod meter;
mod preview;
mod settings;

use std::borrow::Cow;

use gpui::{
    App, AppContext, AssetSource, Bounds, KeyBinding, SharedString, TitlebarOptions, WindowBounds,
    WindowOptions, px, rgb, size,
};
use gpui_component::{Root, Theme, ThemeMode};

use crate::app::{
    APP_CONTEXT, ClipDatApp, CopySelected, DeleteSelected, FocusSearch, GoBack, LIBRARY_CONTEXT,
    PlaySelected, RenameSelected, SelectAbove, SelectBelow, SelectNext, SelectPrevious,
    TogglePlayback, ToggleSettings,
};
use crate::details::{CancelRename, RENAME_CONTEXT};

// Lucide icons ClipDat uses that aren't in gpui-kit's default set.
gpui_kit_assets::icon_assets!(
    ExtraIcons,
    [
        Pencil,
        Scissors,
        Trash,
        Monitor,
        Volume2,
        VolumeX,
        HardDrive,
        Mic,
        MicOff,
        Power,
        ShieldCheck,
        RefreshCw,
        X,
        Plus,
        CircleCheck,
        ArrowLeft,
        Keyboard,
        Star,
        Pause,
        ExternalLink
    ]
);

/// gpui-kit's default icons plus `ExtraIcons`.
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => gpui_kit_assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut paths = gpui_kit_assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        Ok(paths)
    }
}

fn main() {
    gpui_platform::application()
        .with_assets(AppAssets)
        .run(|cx| {
            gpui_component::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            apply_brand(cx);
            bind_keys(cx);

            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1200.), px(760.)),
                    cx,
                ))),
                window_min_size: Some(size(px(760.), px(460.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("ClipDat".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            cx.open_window(options, |window, cx| {
                let app = cx.new(|cx| ClipDatApp::new(window, cx));
                cx.new(|cx| Root::new(app, window, cx))
            })
            .expect("failed to open the ClipDat window");
            cx.activate(true);
        });
}

/// ClipDat's record red as the accent, plus control borders brightened to at least 3:1 contrast
/// against the dark background (the stock theme's switch track and input border fall short).
fn apply_brand(cx: &mut App) {
    let theme = Theme::global_mut(cx);
    let accent = rgb(0xd92d3a).into();
    let hover = rgb(0xc42633).into();
    let active = rgb(0xad202c).into();
    let white = rgb(0xffffff).into();
    theme.primary = accent;
    theme.primary_hover = hover;
    theme.primary_active = active;
    theme.primary_foreground = white;
    theme.button_primary = accent;
    theme.button_primary_hover = hover;
    theme.button_primary_active = active;
    theme.button_primary_foreground = white;
    theme.ring = rgb(0xe5484d).into();
    theme.slider_bar = accent;
    theme.slider_thumb = white;
    theme.switch = rgb(0x6b6b6b).into();
    theme.input = rgb(0x666666).into();
    // Components draw some colors (button backgrounds) from tokens derived from the colors.
    theme.tokens = theme.colors.into();
}

fn bind_keys(cx: &mut App) {
    let library = Some(LIBRARY_CONTEXT);
    let app = Some(APP_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("right", SelectNext, library),
        KeyBinding::new("left", SelectPrevious, library),
        KeyBinding::new("up", SelectAbove, library),
        KeyBinding::new("down", SelectBelow, library),
        KeyBinding::new("enter", PlaySelected, library),
        KeyBinding::new("space", TogglePlayback, library),
        KeyBinding::new("delete", DeleteSelected, library),
        KeyBinding::new("f2", RenameSelected, library),
        KeyBinding::new("ctrl-c", CopySelected, library),
        KeyBinding::new("ctrl-f", FocusSearch, app),
        KeyBinding::new("ctrl-,", ToggleSettings, app),
        KeyBinding::new("escape", GoBack, app),
        KeyBinding::new("escape", CancelRename, Some(RENAME_CONTEXT)),
    ]);
}
