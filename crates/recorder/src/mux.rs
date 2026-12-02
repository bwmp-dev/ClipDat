use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use media::mp4::{self, Media, Sample, SampleEntry, Track};

use crate::buffer::{Clip, Packet};
use crate::util::{HNS_PER_SEC, local_time};

const VIDEO_TIMESCALE: u32 = 90_000;
const AUDIO_TIMESCALE: u32 = 48_000;
const AAC_FRAME_SAMPLES: u32 = 1024;
pub const AAC_BITRATE: u32 = 160_000;

/// A free path for a new clip, named after `game` when one was being recorded.
pub fn clip_path(dir: &Path, game: Option<&str>) -> PathBuf {
    let t = local_time();
    let stem = protocol::clip_stem(
        game,
        [t.wYear, t.wMonth, t.wDay],
        [t.wHour, t.wMinute, t.wSecond],
    );
    let mut path = dir.join(format!("{stem}.mp4"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem}_{n}.mp4"));
        n += 1;
    }
    path
}

/// Sample durations from absolute timestamps, so rounding never accumulates into A/V drift.
fn durations(packets: &[Packet], timescale: u32, last: u32) -> Vec<u32> {
    let base = packets[0].pts;
    let ticks = |pts: i64| ((pts - base) as i128 * timescale as i128 / HNS_PER_SEC as i128) as i64;
    let mut out: Vec<u32> = packets
        .windows(2)
        .map(|w| (ticks(w[1].pts) - ticks(w[0].pts)).max(1) as u32)
        .collect();
    out.push(last);
    out
}

pub fn write_clip(path: &Path, clip: &Clip) -> Result<()> {
    if clip.video.is_empty() {
        bail!("no video in buffer");
    }
    let format = &clip.format;
    let frame = VIDEO_TIMESCALE / format.fps.max(1);
    let mut tracks = vec![Track {
        media: Media::Video {
            width: format.width,
            height: format.height,
        },
        name: "Video".into(),
        timescale: VIDEO_TIMESCALE,
        entry: SampleEntry::Video(format.codec.clone()),
        enabled: true,
        samples: clip
            .video
            .iter()
            .zip(durations(&clip.video, VIDEO_TIMESCALE, frame))
            .map(|(packet, duration)| Sample {
                duration,
                sync: packet.keyframe,
                data: packet.data.clone(),
            })
            .collect(),
    }];
    for (index, audio) in clip.audio.iter().enumerate() {
        tracks.push(Track {
            media: Media::Audio,
            name: audio.name.clone(),
            timescale: AUDIO_TIMESCALE,
            entry: SampleEntry::Aac {
                channels: 2,
                sample_rate: AUDIO_TIMESCALE,
                bitrate: AAC_BITRATE,
            },
            // Players play the first audio track; the separate ones are for editing.
            enabled: index == 0,
            samples: audio
                .packets
                .iter()
                .map(|packet| Sample {
                    duration: AAC_FRAME_SAMPLES,
                    sync: true,
                    data: packet.data.clone(),
                })
                .collect(),
        });
    }
    mp4::write_file(path, &tracks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{AudioTrack, VideoFormat};
    use bytes::Bytes;
    use media::mp4::VideoCodec;

    #[test]
    fn durations_follow_absolute_timestamps() {
        let pts = [0, 166_667, 333_333, 500_000];
        let packets: Vec<Packet> = pts
            .iter()
            .map(|&pts| Packet {
                pts,
                data: Bytes::new(),
                keyframe: false,
            })
            .collect();
        let d = durations(&packets, 90_000, 1500);
        assert_eq!(d.iter().take(3).sum::<u32>(), 4500);
        assert_eq!(d[3], 1500);
    }

    #[test]
    fn writes_video_and_every_audio_track() {
        let dir = std::env::temp_dir().join(format!("clipdat-mux-test-{}", std::process::id()));
        let path = dir.join("clip.mp4");
        let video = (0..4)
            .map(|i| Packet {
                pts: i * HNS_PER_SEC / 60,
                data: Bytes::from_static(&[0, 0, 0, 2, 0x65, 0x88]),
                keyframe: i == 0,
            })
            .collect();
        let audio = |name: &str| AudioTrack {
            name: name.into(),
            packets: (0..3)
                .map(|i| Packet {
                    pts: i * 213_333,
                    data: Bytes::from_static(&[0x21, 0x10]),
                    keyframe: true,
                })
                .collect(),
        };
        let clip = Clip {
            format: VideoFormat {
                width: 64,
                height: 64,
                fps: 60,
                codec: VideoCodec::H264 {
                    sps: vec![0x67, 0x64, 0, 0x1f],
                    pps: vec![0x68, 0xee],
                },
            },
            video,
            audio: vec![audio("Desktop + mic"), audio("Microphone")],
        };
        write_clip(&path, &clip).unwrap();

        let mut file = std::fs::File::open(&path).unwrap();
        let tracks = mp4::read_tracks(&mut file).unwrap();
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].samples.len(), 4);
        assert_eq!(tracks[2].name, "Microphone");
        assert!(tracks[1].enabled && !tracks[2].enabled);
        drop(file);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
