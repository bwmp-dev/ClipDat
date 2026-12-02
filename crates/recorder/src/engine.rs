use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use media::bitstream::Codec;
use protocol::{Check, Config, Quality, SourceChoice, Status, VideoCodec};

use crate::audio::{self, AudioSettings};
use crate::buffer::ReplayBuffer;
use crate::cleanup;
use crate::diagnostics;
use crate::hotkey::Hotkey;
use crate::mux;
use crate::util::{HNS_PER_SEC, log};
use crate::video::{self, Live, VideoSettings};
use crate::voice::VoiceTrigger;

struct Pipeline {
    buffer: Arc<Mutex<ReplayBuffer>>,
    live: Arc<Mutex<Live>>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    threads: Vec<JoinHandle<()>>,
}

pub fn codec(choice: VideoCodec) -> Codec {
    match choice {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::Hevc => Codec::Hevc,
        VideoCodec::Av1 => Codec::Av1,
    }
}

/// A saved clip, for the notification.
pub struct SavedClip {
    pub path: PathBuf,
    pub seconds: f32,
}

impl Pipeline {
    fn start(config: &Config, choice: Arc<Mutex<SourceChoice>>) -> Result<Self> {
        let buffer = Arc::new(Mutex::new(ReplayBuffer::new(config.replay_seconds)));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));

        let video_settings = VideoSettings {
            monitor: config.monitor,
            codec: codec(config.codec),
            quality: Quality {
                fps: config.fps,
                bitrate_kbps: config.bitrate_kbps,
                output_height: config.output_height,
            },
            games: config.games.clone(),
            choice,
        };
        let live = Arc::new(Mutex::new(Live::default()));
        let video_thread = video::spawn(
            video_settings,
            buffer.clone(),
            live.clone(),
            stop.clone(),
            error.clone(),
        )?;
        let mut threads = vec![video_thread];

        let audio_settings = AudioSettings {
            system: config.capture_system_audio,
            mic: config.capture_mic,
            mic_volume: config.mic_volume,
            mic_device: config.mic_device.clone(),
            separate_tracks: config.separate_audio_tracks,
        };
        match audio::spawn(audio_settings, buffer.clone(), stop.clone(), error.clone()) {
            Ok(Some(thread)) => threads.push(thread),
            Ok(None) => {}
            Err(e) => {
                log(&format!("audio: failed to start: {e:#}"));
                *error.lock().unwrap() = Some(format!("audio failed to start: {e:#}"));
            }
        }

        Ok(Self {
            buffer,
            live,
            stop,
            error,
            threads,
        })
    }

    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

struct State {
    config: Config,
    /// Outlives pipeline restarts, so an override survives changing settings.
    choice: Arc<Mutex<SourceChoice>>,
    pipeline: Option<Pipeline>,
    start_error: Option<String>,
    voice: Option<VoiceTrigger>,
    voice_error: Option<String>,
    main_thread: u32,
    last_clip: Option<PathBuf>,
}

pub struct Engine {
    state: Mutex<State>,
}

impl Engine {
    /// Recognised voice phrases are posted to `main_thread` as `WM_VOICE_CLIP`.
    pub fn new(config: Config, main_thread: u32) -> Self {
        let mut state = State {
            config,
            choice: Arc::default(),
            pipeline: None,
            start_error: None,
            voice: None,
            voice_error: None,
            main_thread,
            last_clip: None,
        };
        Self::restart(&mut state);
        Self::restart_voice(&mut state);
        Self {
            state: Mutex::new(state),
        }
    }

    fn restart(state: &mut State) {
        if let Some(pipeline) = state.pipeline.take() {
            pipeline.stop();
        }
        match Pipeline::start(&state.config, state.choice.clone()) {
            Ok(pipeline) => {
                state.pipeline = Some(pipeline);
                state.start_error = None;
            }
            Err(e) => {
                let message = format!("recording failed to start: {e:#}");
                log(&message);
                state.start_error = Some(message);
            }
        }
    }

    fn restart_voice(state: &mut State) {
        state.voice = None;
        state.voice_error = None;
        if !state.config.voice_clip {
            return;
        }
        let device = state.config.voice_device().map(str::to_string);
        match VoiceTrigger::start(&state.config.voice_phrases, device, state.main_thread) {
            Ok(voice) => state.voice = Some(voice),
            Err(e) => {
                let message = format!("voice clipping failed to start: {e:#}");
                log(&message);
                state.voice_error = Some(message);
            }
        }
    }

    pub fn config(&self) -> Config {
        self.state.lock().unwrap().config.clone()
    }

    pub fn status(&self) -> Status {
        let state = self.state.lock().unwrap();
        let mut status = Status {
            choice: state.choice.lock().unwrap().clone(),
            last_clip: state.last_clip.clone(),
            error: state.start_error.clone(),
            ..Default::default()
        };
        if let Some(pipeline) = &state.pipeline {
            status.recording = !pipeline.threads[0].is_finished();
            status.buffered_seconds = pipeline.buffer.lock().unwrap().buffered_seconds();
            let live = pipeline.live.lock().unwrap().clone();
            status.width = live.width;
            status.height = live.height;
            status.fps = live.fps;
            status.source = live.source;
            status.game = live.game;
            if status.error.is_none() {
                status.error = pipeline.error.lock().unwrap().clone();
            }
        }
        status.last_heard = state.voice.as_ref().and_then(|v| v.last_heard());
        if status.error.is_none() {
            status.error = state.voice_error.clone().or_else(|| {
                let error = state.voice.as_ref()?.error()?;
                Some(format!("voice clipping: {error}"))
            });
        }
        status
    }

    /// Saves the last `seconds` (the replay length when `None`).
    pub fn save_clip(&self, seconds: Option<u32>) -> Result<SavedClip> {
        let (clip, dir, game) = {
            let state = self.state.lock().unwrap();
            let pipeline = state
                .pipeline
                .as_ref()
                .ok_or_else(|| anyhow!("recorder is not running"))?;
            let seconds = seconds.map_or(state.config.replay_seconds, |s| {
                s.min(state.config.replay_seconds)
            });
            let duration = seconds as i64 * HNS_PER_SEC;
            let clip = pipeline.buffer.lock().unwrap().snapshot(duration);
            let game = pipeline.live.lock().unwrap().game.clone();
            (
                clip.ok_or_else(|| anyhow!("nothing recorded yet"))?,
                state.config.clips_dir.clone(),
                game,
            )
        };
        let path = mux::clip_path(&dir, game.as_deref());
        mux::write_clip(&path, &clip).with_context(|| format!("saving {}", path.display()))?;
        log(&format!("saved {}", path.display()));
        self.state.lock().unwrap().last_clip = Some(path.clone());
        self.clean_up_async();
        let span = clip.video.last().map_or(0, |p| p.pts) - clip.video[0].pts;
        Ok(SavedClip {
            path,
            seconds: span as f32 / HNS_PER_SEC as f32 + 1.0 / clip.format.fps.max(1) as f32,
        })
    }

    /// Applies the folder size and age limits off the calling thread.
    pub fn clean_up_async(&self) {
        let config = self.config();
        if config.cleanup_max_gb.is_none() && config.cleanup_max_days.is_none() {
            return;
        }
        std::thread::spawn(move || {
            if let Err(e) = cleanup::run(
                &config.clips_dir,
                config.cleanup_max_gb,
                config.cleanup_max_days,
            ) {
                log(&format!("cleanup failed: {e:#}"));
            }
        });
    }

    pub fn diagnostics(&self) -> Vec<Check> {
        let config = self.config();
        let status = self.status();
        let voice_error = {
            let state = self.state.lock().unwrap();
            state
                .voice_error
                .clone()
                .or_else(|| state.voice.as_ref().and_then(|v| v.error()))
        };
        diagnostics::run(&config, &status, voice_error)
    }

    pub fn set_config(&self, config: Config) -> Result<()> {
        validate(&config)?;
        protocol::save_config(&config).context("writing config file")?;
        let mut state = self.state.lock().unwrap();
        let needs_restart = Config {
            hotkey: state.config.hotkey.clone(),
            clips_dir: state.config.clips_dir.clone(),
            voice_clip: state.config.voice_clip,
            voice_phrases: state.config.voice_phrases.clone(),
            voice_device: state.config.voice_device.clone(),
            notify_on_save: state.config.notify_on_save,
            cleanup_max_gb: state.config.cleanup_max_gb,
            cleanup_max_days: state.config.cleanup_max_days,
            ..config.clone()
        } != state.config
            || state.pipeline.is_none();
        let voice_changed = config.voice_clip != state.config.voice_clip
            || config.voice_phrases != state.config.voice_phrases
            || config.voice_device() != state.config.voice_device();
        state.config = config;
        if needs_restart {
            Self::restart(&mut state);
        }
        if voice_changed {
            Self::restart_voice(&mut state);
        }
        Ok(())
    }

    pub fn set_source(&self, choice: SourceChoice) -> Result<()> {
        if let SourceChoice::Window(target) = &choice
            && target.executable.trim().is_empty()
        {
            return Err(anyhow!("the window to record needs an executable name"));
        }
        log(&format!("source set to {choice:?}"));
        *self.state.lock().unwrap().choice.lock().unwrap() = choice;
        Ok(())
    }

    pub fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.voice = None;
        if let Some(pipeline) = state.pipeline.take() {
            pipeline.stop();
        }
    }
}

fn validate(config: &Config) -> Result<()> {
    config.validate().map_err(|e| anyhow!(e))?;
    Hotkey::parse(&config.hotkey)?;
    Ok(())
}
