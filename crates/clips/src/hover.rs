//! Silent playback of a clip on its thumbnail while the pointer rests on it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use gpui::{AppContext, Context, RenderImage, Task};
use media::frame::{Frame, FrameReader};

use crate::app::ClipDatApp;
use crate::preview::{THUMBNAIL_WIDTH, to_image};

/// Pointer rest time before playback starts, so sweeping across the grid doesn't start decoders.
const HOVER_DELAY: Duration = Duration::from_millis(300);
/// Previews don't need the full frame rate; fewer frames keep CPU use low.
const PREVIEW_FPS: f64 = 30.0;

pub struct HoverPreview {
    pub path: PathBuf,
    pub frame: Option<Arc<RenderImage>>,
    /// Playback position as a fraction of the clip, for the progress bar.
    pub progress: f32,
    stop: Arc<AtomicBool>,
    _task: Task<()>,
}

impl HoverPreview {
    pub fn start(path: PathBuf, duration: f64, cx: &mut Context<ClipDatApp>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, mut receiver) = mpsc::sync_channel::<(f32, Frame)>(1);
        let task = {
            let path = path.clone();
            let stop = stop.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HOVER_DELAY).await;
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let decoder_path = path.clone();
                let decoder_stop = stop.clone();
                let started = thread::Builder::new()
                    .name("hover-preview".into())
                    .spawn(move || play(&decoder_path, duration, sender, &decoder_stop));
                if started.is_err() {
                    return;
                }
                loop {
                    // The receiver moves into the blocking wait and back, since it isn't shareable.
                    let (back, message) = cx
                        .background_spawn(async move {
                            let message = receiver.recv();
                            (receiver, message)
                        })
                        .await;
                    receiver = back;
                    let Ok((progress, frame)) = message else {
                        break;
                    };
                    let image = to_image(frame);
                    let shown = this.update(cx, |app, cx| {
                        app.show_hover_frame(&path, image, progress, cx)
                    });
                    if shown.is_err() {
                        break;
                    }
                }
            })
        };
        Self {
            path,
            frame: None,
            progress: 0.0,
            stop,
            _task: task,
        }
    }

    /// Stops playback and hands back the frame on screen, for the owner to release.
    pub fn stop(self) -> Option<Arc<RenderImage>> {
        self.stop.store(true, Ordering::Relaxed);
        self.frame
    }
}

/// Decodes frames in real time, skipping ahead when decoding falls behind, and loops at the end.
fn play(path: &Path, duration: f64, sender: SyncSender<(f32, Frame)>, stop: &AtomicBool) {
    let Ok(mut reader) = FrameReader::open(path, THUMBNAIL_WIDTH) else {
        return;
    };
    let mut loop_started = Instant::now();
    let mut next_due = 0.0f64;
    while !stop.load(Ordering::Relaxed) {
        let behind = loop_started.elapsed().as_secs_f64();
        match reader.next(|t| t >= next_due.max(behind - 0.05)) {
            Ok(Some((time, frame))) => {
                next_due = time + 1.0 / PREVIEW_FPS;
                let due = loop_started + Duration::from_secs_f64(time.max(0.0));
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    thread::sleep(wait);
                }
                let progress = if duration > 0.0 {
                    (time / duration).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                if stop.load(Ordering::Relaxed) || sender.send((progress, frame)).is_err() {
                    return;
                }
            }
            Ok(None) => {
                if reader.rewind().is_err() {
                    return;
                }
                loop_started = Instant::now();
                next_due = 0.0;
            }
            Err(_) => return,
        }
    }
}
