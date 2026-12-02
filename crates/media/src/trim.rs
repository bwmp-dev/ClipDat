use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail};
use bytes::Bytes;

use crate::mp4::{self, Media, Sample, SampleEntry, SourceTrack, Track};

pub struct ClipInfo {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    /// Sample description code such as `avc1`, `hvc1` or `av01`.
    pub video_codec: String,
    pub audio_tracks: Vec<String>,
    /// Start times of the video's sync samples, in seconds; seeking to these decodes one frame.
    pub keyframes: Vec<f64>,
}

pub fn probe(path: &Path) -> Result<ClipInfo> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let tracks = mp4::read_tracks(&mut file)?;
    let video = video_track(&tracks)?;
    let Media::Video { width, height } = video.media else {
        unreachable!("video_track returns a video track");
    };
    Ok(ClipInfo {
        duration: video.duration_seconds(),
        width,
        height,
        video_codec: video.codec(),
        audio_tracks: tracks
            .iter()
            .filter(|t| t.media == Media::Audio)
            .map(|t| t.name.clone())
            .collect(),
        keyframes: sample_times(video)
            .into_iter()
            .zip(&video.samples)
            .filter(|(_, s)| s.sync)
            .map(|(t, _)| t)
            .collect(),
    })
}

fn sample_times(track: &SourceTrack) -> Vec<f64> {
    let mut elapsed = 0u64;
    track
        .samples
        .iter()
        .map(|s| {
            let t = elapsed as f64 / track.timescale as f64;
            elapsed += s.duration as u64;
            t
        })
        .collect()
}

fn video_track(tracks: &[SourceTrack]) -> Result<&SourceTrack> {
    tracks
        .iter()
        .find(|t| matches!(t.media, Media::Video { .. }))
        .context("the file has no video track")
}

/// Copies `[start, end)` seconds of `source` to `destination` without re-encoding. The cut
/// starts at the last keyframe at or before `start`; returns where it actually starts.
pub fn trim(source: &Path, destination: &Path, start: f64, end: f64) -> Result<f64> {
    if end <= start {
        bail!("the end must be after the start");
    }
    let mut file = File::open(source).with_context(|| format!("opening {}", source.display()))?;
    let tracks = mp4::read_tracks(&mut file)?;
    let video = video_track(&tracks)?;

    let video_times = sample_times(video);
    let first = video_times
        .iter()
        .zip(&video.samples)
        .rposition(|(&t, s)| s.sync && t <= start)
        .unwrap_or(0);
    let cut_start = video_times[first];
    if cut_start >= end {
        bail!("nothing to keep between the chosen start and end");
    }

    let mut output = Vec::with_capacity(tracks.len());
    for track in &tracks {
        let mut samples = Vec::new();
        for (time, source_sample) in sample_times(track).into_iter().zip(&track.samples) {
            if time < cut_start || time >= end {
                continue;
            }
            let mut data = vec![0; source_sample.size as usize];
            file.seek(SeekFrom::Start(source_sample.offset))?;
            file.read_exact(&mut data).context("reading sample data")?;
            samples.push(Sample {
                duration: source_sample.duration,
                sync: source_sample.sync,
                data: Bytes::from(data),
            });
        }
        output.push(Track {
            media: track.media,
            name: track.name.clone(),
            timescale: track.timescale,
            entry: SampleEntry::Raw(track.entry.clone()),
            enabled: track.enabled,
            samples,
        });
    }
    mp4::write_file(destination, &output)?;
    Ok(cut_start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::VideoCodec;

    #[test]
    fn trim_snaps_to_keyframe_and_keeps_audio_in_range() {
        let dir = std::env::temp_dir().join(format!("clipdat-trim-test-{}", std::process::id()));
        let source = dir.join("source.mp4");
        let trimmed = dir.join("trimmed.mp4");
        // 10 fps video with a keyframe every second, 4 seconds long; audio in 0.1 s frames.
        let video: Vec<Sample> = (0..40)
            .map(|i| Sample {
                duration: 9_000,
                sync: i % 10 == 0,
                data: Bytes::from(vec![i as u8; 4]),
            })
            .collect();
        let audio: Vec<Sample> = (0..40)
            .map(|i| Sample {
                duration: 4_800,
                sync: true,
                data: Bytes::from(vec![0x80 | i as u8; 2]),
            })
            .collect();
        let tracks = vec![
            Track {
                media: Media::Video {
                    width: 32,
                    height: 32,
                },
                name: "Video".into(),
                timescale: 90_000,
                entry: SampleEntry::Video(VideoCodec::H264 {
                    sps: vec![0x67, 0x42, 0, 0x1e],
                    pps: vec![0x68, 0xce],
                }),
                enabled: true,
                samples: video,
            },
            Track {
                media: Media::Audio,
                name: "Desktop audio".into(),
                timescale: 48_000,
                entry: SampleEntry::Aac {
                    channels: 2,
                    sample_rate: 48_000,
                    bitrate: 160_000,
                },
                enabled: true,
                samples: audio,
            },
        ];
        mp4::write_file(&source, &tracks).unwrap();

        let cut = trim(&source, &trimmed, 1.5, 3.0).unwrap();
        assert_eq!(cut, 1.0);
        let info = probe(&trimmed).unwrap();
        assert!((info.duration - 2.0).abs() < 1e-9);
        assert_eq!(info.audio_tracks, vec!["Desktop audio".to_string()]);
        assert_eq!(info.keyframes, vec![0.0, 1.0]);

        let mut file = File::open(&trimmed).unwrap();
        let read = mp4::read_tracks(&mut file).unwrap();
        assert_eq!(read[0].samples.len(), 20);
        assert!(read[0].samples[0].sync);
        assert_eq!(read[1].samples.len(), 20);
        let mut first = [0u8; 4];
        file.seek(SeekFrom::Start(read[0].samples[0].offset))
            .unwrap();
        file.read_exact(&mut first).unwrap();
        assert_eq!(first, [10; 4]);
        assert!(trim(&source, &trimmed, 3.0, 2.0).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
