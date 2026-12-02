use std::collections::VecDeque;

use bytes::Bytes;
use media::mp4::VideoCodec;

use crate::util::HNS_PER_SEC;

#[derive(Clone)]
pub struct Packet {
    /// Presentation time in 100 ns units on the QPC clock.
    pub pts: i64,
    pub data: Bytes,
    pub keyframe: bool,
}

#[derive(Clone)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: VideoCodec,
}

pub struct AudioTrack {
    pub name: String,
    /// Raw AAC-LC frames of 1024 samples at 48 kHz stereo.
    pub packets: Vec<Packet>,
}

pub struct Clip {
    pub format: VideoFormat,
    /// Starts on a keyframe; payloads are MP4 samples without out-of-band parameter sets.
    pub video: Vec<Packet>,
    /// The first track is the full mix; any others are its sources on their own.
    pub audio: Vec<AudioTrack>,
}

pub struct ReplayBuffer {
    retention_hns: i64,
    video: VecDeque<Packet>,
    audio_names: Vec<String>,
    audio: Vec<VecDeque<Packet>>,
    format: Option<VideoFormat>,
}

impl ReplayBuffer {
    pub fn new(replay_seconds: u32) -> Self {
        Self {
            retention_hns: replay_seconds as i64 * HNS_PER_SEC,
            video: VecDeque::new(),
            audio_names: Vec::new(),
            audio: Vec::new(),
            format: None,
        }
    }

    pub fn set_format(&mut self, format: VideoFormat) {
        self.format = Some(format);
    }

    pub fn has_format(&self) -> bool {
        self.format.is_some()
    }

    /// Drops all video, e.g. when the encoder restarts with different settings; earlier frames
    /// can't share a file with the new ones.
    pub fn restart_video(&mut self) {
        self.video.clear();
        self.format = None;
    }

    pub fn set_audio_tracks(&mut self, names: Vec<String>) {
        self.audio = names.iter().map(|_| VecDeque::new()).collect();
        self.audio_names = names;
    }

    pub fn push_video(&mut self, packet: Packet) {
        let cutoff = packet.pts - self.retention_hns;
        self.video.push_back(packet);

        // Drop whole GOPs only, so the buffer always begins on a keyframe at or before the cutoff.
        let mut drop_until = 0;
        for (i, p) in self.video.iter().enumerate().skip(1) {
            if p.pts > cutoff {
                break;
            }
            if p.keyframe {
                drop_until = i;
            }
        }
        self.video.drain(..drop_until);
    }

    pub fn push_audio(&mut self, track: usize, packet: Packet) {
        let Some(queue) = self.audio.get_mut(track) else {
            return;
        };
        // Audio is kept slightly longer than the oldest video so a clip never starts without sound.
        let cutoff = packet.pts - self.retention_hns - 2 * HNS_PER_SEC;
        queue.push_back(packet);
        while queue.front().is_some_and(|p| p.pts < cutoff) {
            queue.pop_front();
        }
    }

    pub fn buffered_seconds(&self) -> f32 {
        match (self.video.front(), self.video.back()) {
            (Some(first), Some(last)) => (last.pts - first.pts) as f32 / HNS_PER_SEC as f32,
            _ => 0.0,
        }
    }

    pub fn snapshot(&self, duration_hns: i64) -> Option<Clip> {
        let format = self.format.clone()?;
        let end = self.video.back()?.pts;
        let start = end - duration_hns;

        let first = self
            .video
            .iter()
            .rposition(|p| p.keyframe && p.pts <= start)
            .or_else(|| self.video.iter().position(|p| p.keyframe))?;
        let video: Vec<Packet> = self.video.range(first..).cloned().collect();
        let video_start = video[0].pts;
        let audio = self
            .audio_names
            .iter()
            .zip(&self.audio)
            .map(|(name, queue)| AudioTrack {
                name: name.clone(),
                packets: queue
                    .iter()
                    .filter(|p| p.pts >= video_start && p.pts <= end)
                    .cloned()
                    .collect(),
            })
            .filter(|track| !track.packets.is_empty())
            .collect();

        Some(Clip {
            format,
            video,
            audio,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(seconds_x10: i64, keyframe: bool) -> Packet {
        Packet {
            pts: seconds_x10 * HNS_PER_SEC / 10,
            data: Bytes::new(),
            keyframe,
        }
    }

    fn format() -> VideoFormat {
        VideoFormat {
            width: 2,
            height: 2,
            fps: 10,
            codec: VideoCodec::H264 {
                sps: vec![],
                pps: vec![],
            },
        }
    }

    #[test]
    fn eviction_keeps_buffer_starting_on_keyframe() {
        let mut buffer = ReplayBuffer::new(2);
        for i in 0..=50 {
            buffer.push_video(packet(i, i % 10 == 0));
        }
        let first = buffer.video.front().unwrap();
        assert!(first.keyframe);
        // Latest is 5.0s, cutoff 3.0s: the keyframe at 3.0s must remain the start.
        assert_eq!(first.pts, 3 * HNS_PER_SEC);
    }

    #[test]
    fn snapshot_starts_at_keyframe_before_requested_start() {
        let mut buffer = ReplayBuffer::new(10);
        buffer.set_format(format());
        buffer.set_audio_tracks(vec!["Desktop audio".into(), "Microphone".into()]);
        for i in 0..=50 {
            buffer.push_video(packet(i, i % 10 == 0));
            buffer.push_audio(0, packet(i, true));
        }
        let clip = buffer.snapshot(15 * HNS_PER_SEC / 10).unwrap();
        // End 5.0s, requested start 3.5s, nearest earlier keyframe 3.0s.
        assert_eq!(clip.video[0].pts, 3 * HNS_PER_SEC);
        assert_eq!(clip.video.len(), 21);
        // The microphone track received nothing, so it is left out of the clip.
        assert_eq!(clip.audio.len(), 1);
        let audio = &clip.audio[0].packets;
        assert_eq!(audio.first().unwrap().pts, 3 * HNS_PER_SEC);
        assert_eq!(audio.last().unwrap().pts, 5 * HNS_PER_SEC);
    }

    #[test]
    fn restart_video_discards_frames_and_format() {
        let mut buffer = ReplayBuffer::new(10);
        buffer.set_format(format());
        buffer.push_video(packet(0, true));
        buffer.restart_video();
        assert!(!buffer.has_format());
        assert_eq!(buffer.buffered_seconds(), 0.0);
    }

    #[test]
    fn snapshot_without_format_is_none() {
        let mut buffer = ReplayBuffer::new(10);
        buffer.push_video(packet(0, true));
        assert!(buffer.snapshot(HNS_PER_SEC).is_none());
    }
}
