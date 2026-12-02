use std::fs::{self, File};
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
    /// Each audio track's position among all the file's tracks, in `audio_tracks` order; how
    /// playback and export are told which audio to use.
    pub audio_indices: Vec<u32>,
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
        audio_indices: tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.media == Media::Audio)
            .map(|(index, _)| index as u32)
            .collect(),
        keyframes: sample_times(video)
            .into_iter()
            .zip(&video.samples)
            .filter(|(_, s)| s.sync)
            .map(|(t, _)| t)
            .collect(),
    })
}

/// Names of the audio tracks in `path`, which may hold no video.
pub fn audio_track_names(path: &Path) -> Result<Vec<String>> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(mp4::read_tracks(&mut file)?
        .into_iter()
        .filter(|t| t.media == Media::Audio)
        .map(|t| t.name)
        .collect())
}

/// Rewrites `clip` without re-encoding so its audio is only the original tracks named in `keep`,
/// or all of them when `keep` is `None`. While anything is left out, the original audio tracks
/// are stored at `originals` so they can be put back; that file is deleted once they all are.
/// The clip keeps its modification time, so it stays in place in the library.
pub fn set_audio(clip: &Path, originals: &Path, keep: Option<&[&str]>) -> Result<()> {
    let saved = originals.exists();
    if keep.is_none() && !saved {
        return Ok(());
    }
    let modified = fs::metadata(clip)?.modified()?;
    let mut clip_file = File::open(clip).with_context(|| format!("opening {}", clip.display()))?;
    let clip_tracks = mp4::read_tracks(&mut clip_file)?;
    let audio_path = if saved { originals } else { clip };
    let mut audio_file =
        File::open(audio_path).with_context(|| format!("opening {}", audio_path.display()))?;
    let original_audio: Vec<SourceTrack> = mp4::read_tracks(&mut audio_file)?
        .into_iter()
        .filter(|t| t.media == Media::Audio)
        .collect();
    if !saved {
        let tracks = original_audio
            .iter()
            .map(|t| copy_track(&mut audio_file, t, t.enabled))
            .collect::<Result<Vec<_>>>()?;
        mp4::write_file(originals, &tracks).context("saving the original audio")?;
    }

    let mut output = Vec::with_capacity(clip_tracks.len());
    for track in clip_tracks.iter().filter(|t| t.media != Media::Audio) {
        output.push(copy_track(&mut clip_file, track, track.enabled)?);
    }
    let mut first_audio = true;
    for track in &original_audio {
        let enabled = match keep {
            None => track.enabled,
            Some(names) if names.contains(&track.name.as_str()) => first_audio,
            Some(_) => continue,
        };
        first_audio = false;
        output.push(copy_track(&mut audio_file, track, enabled)?);
    }
    drop(clip_file);
    drop(audio_file);
    mp4::write_file(clip, &output)?;
    File::options()
        .write(true)
        .open(clip)
        .and_then(|file| file.set_modified(modified))
        .context("keeping the clip's date")?;
    if keep.is_none() {
        fs::remove_file(originals).context("removing the saved original audio")?;
        if let Some(dir) = originals.parent() {
            // Only succeeds once no other clip has muted audio saved there.
            let _ = fs::remove_dir(dir);
        }
    }
    Ok(())
}

fn copy_track(file: &mut File, track: &SourceTrack, enabled: bool) -> Result<Track> {
    let mut samples = Vec::with_capacity(track.samples.len());
    for source_sample in &track.samples {
        let mut data = vec![0; source_sample.size as usize];
        file.seek(SeekFrom::Start(source_sample.offset))?;
        file.read_exact(&mut data).context("reading sample data")?;
        samples.push(Sample {
            duration: source_sample.duration,
            sync: source_sample.sync,
            data: Bytes::from(data),
        });
    }
    Ok(Track {
        media: track.media,
        name: track.name.clone(),
        timescale: track.timescale,
        entry: SampleEntry::Raw(track.entry.clone()),
        enabled,
        samples,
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
        let mut tracks = vec![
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

        // Muting the mic, then the game too, then bringing both back.
        tracks.push(Track {
            media: Media::Audio,
            name: "Microphone".into(),
            timescale: 48_000,
            entry: SampleEntry::Aac {
                channels: 2,
                sample_rate: 48_000,
                bitrate: 160_000,
            },
            enabled: false,
            samples: tracks[1].samples.clone(),
        });
        mp4::write_file(&source, &tracks).unwrap();
        let modified = fs::metadata(&source).unwrap().modified().unwrap();
        let originals = dir.join("muted").join("source.mp4");
        set_audio(&source, &originals, Some(&["Desktop audio"])).unwrap();
        let read = mp4::read_tracks(&mut File::open(&source).unwrap()).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[1].name, "Desktop audio");
        assert!(read[1].enabled);
        assert_eq!(
            audio_track_names(&originals).unwrap(),
            vec!["Desktop audio".to_string(), "Microphone".to_string()]
        );
        assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), modified);

        set_audio(&source, &originals, Some(&[])).unwrap();
        assert!(probe(&source).unwrap().audio_tracks.is_empty());

        set_audio(&source, &originals, None).unwrap();
        let info = probe(&source).unwrap();
        assert_eq!(info.audio_tracks, vec!["Desktop audio", "Microphone"]);
        assert_eq!(info.audio_indices, vec![1, 2]);
        let read = mp4::read_tracks(&mut File::open(&source).unwrap()).unwrap();
        assert!(read[1].enabled && !read[2].enabled);
        assert!(!originals.exists() && !originals.parent().unwrap().exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
