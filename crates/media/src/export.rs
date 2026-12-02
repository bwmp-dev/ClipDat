//! Re-encodes a clip (or part of it) to fit a file size limit, e.g. Discord's upload cap.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::core::{GUID, HSTRING};

use crate::frame::{ComScope, media_foundation, mp4_stream};

const HNS_PER_SEC: f64 = 10_000_000.0;
const AUDIO_BITRATE: u32 = 96_000;
/// Share of the size limit given to audio and video payload; the rest covers MP4 overhead and
/// encoder overshoot.
const PAYLOAD_SHARE: f64 = 0.92;
const MIN_VIDEO_BITRATE: f64 = 250_000.0;
const VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
const ANY_STREAM: u32 = MF_SOURCE_READER_ANY_STREAM.0 as u32;

/// Size and frame rate chosen for a bitrate, never above the source.
#[derive(Debug, PartialEq, Eq)]
struct Plan {
    width: u32,
    height: u32,
    fps: u32,
}

/// Lower bitrates get fewer pixels and frames so what's left still looks clean.
fn plan(source_width: u32, source_height: u32, source_fps: u32, video_bitrate: f64) -> Plan {
    let target_height: u32 = match video_bitrate {
        b if b >= 6_000_000.0 => 1080,
        b if b >= 3_000_000.0 => 720,
        b if b >= 1_500_000.0 => 540,
        b if b >= 800_000.0 => 480,
        _ => 360,
    };
    let height = target_height.min(source_height) & !1;
    let width = ((source_width as u64 * height as u64 / source_height.max(1) as u64) as u32) & !1;
    let fps = if video_bitrate < 4_000_000.0 {
        source_fps.min(30)
    } else {
        source_fps.min(60)
    };
    Plan {
        width,
        height,
        fps: fps.max(1),
    }
}

/// Writes `[start, end)` of `source` to `destination`, aiming to stay under `max_bytes`, with the
/// the audio track at `audio_track` (see [`crate::trim::ClipInfo::audio_indices`]) or none.
/// Reports progress from 0 to 1. Returns the size written.
pub fn export(
    source: &Path,
    destination: &Path,
    start: f64,
    end: f64,
    max_bytes: u64,
    audio_track: Option<u32>,
    mut progress: impl FnMut(f32),
) -> Result<u64> {
    if end <= start {
        bail!("the end must be after the start");
    }
    let _com = ComScope::enter()?;
    media_foundation()?;
    // Hardware encoders can overshoot their target; try again with a smaller budget if so.
    let mut budget = max_bytes as f64 * PAYLOAD_SHARE;
    for attempt in 0..3 {
        let audio_bits = AUDIO_BITRATE as f64;
        let video_bitrate = (budget * 8.0 / (end - start) - audio_bits).max(MIN_VIDEO_BITRATE);
        encode(
            source,
            destination,
            start,
            end,
            video_bitrate,
            audio_track,
            &mut |p| progress((attempt as f32 + p) / (attempt as f32 + 1.0)),
        )?;
        let written = std::fs::metadata(destination)?.len();
        if written <= max_bytes {
            progress(1.0);
            return Ok(written);
        }
        budget *= max_bytes as f64 / written as f64 * 0.95;
    }
    let _ = std::fs::remove_file(destination);
    bail!(
        "this clip is too long to fit in {} MB; trim it shorter first",
        max_bytes / 1_000_000
    )
}

fn encode(
    source: &Path,
    destination: &Path,
    start: f64,
    end: f64,
    video_bitrate: f64,
    audio_track: Option<u32>,
    progress: &mut dyn FnMut(f32),
) -> Result<()> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or_else(|| anyhow!("no attribute store"))?;
        // Advanced processing scales and changes frame rate as well as converting colours.
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromURL(&HSTRING::from(source.as_os_str()), &attributes)
            .with_context(|| format!("opening {}", source.display()))?;
        reader.SetStreamSelection(ALL_STREAMS, false)?;
        reader.SetStreamSelection(VIDEO_STREAM, true)?;
        let stream_count = stream_count(&reader);
        let audio_stream = audio_track
            .and_then(|track| mp4_stream(stream_count, track))
            .filter(|&stream| reader.SetStreamSelection(stream, true).is_ok());
        let has_audio = audio_stream.is_some();

        let native = reader.GetNativeMediaType(VIDEO_STREAM, 0)?;
        let size = native.GetUINT64(&MF_MT_FRAME_SIZE)?;
        let rate = native
            .GetUINT64(&MF_MT_FRAME_RATE)
            .unwrap_or((60 << 32) | 1);
        let source_fps = ((rate >> 32) as u32 / (rate as u32).max(1)).max(1);
        let plan = plan((size >> 32) as u32, size as u32, source_fps, video_bitrate);
        let frame_size = ((plan.width as u64) << 32) | plan.height as u64;
        let frame_rate = ((plan.fps as u64) << 32) | 1;

        let video_in = MFCreateMediaType()?;
        video_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        video_in.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        video_in.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        video_in.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        video_in.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        video_in.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        reader
            .SetCurrentMediaType(VIDEO_STREAM, None, &video_in)
            .context("no decoder for this video")?;

        let audio_in = MFCreateMediaType()?;
        if has_audio {
            audio_in.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            audio_in.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            audio_in.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            audio_in.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            audio_in.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            audio_in.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            audio_in.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 48_000 * 4)?;
            if let Some(stream) = audio_stream {
                reader.SetCurrentMediaType(stream, None, &audio_in)?;
            }
        }

        let mut writer_attributes = None;
        MFCreateAttributes(&mut writer_attributes, 1)?;
        let writer_attributes = writer_attributes.ok_or_else(|| anyhow!("no attribute store"))?;
        writer_attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        let writer = MFCreateSinkWriterFromURL(
            &HSTRING::from(destination.as_os_str()),
            None,
            &writer_attributes,
        )
        .with_context(|| format!("creating {}", destination.display()))?;

        let video_out = MFCreateMediaType()?;
        video_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        video_out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        video_out.SetUINT32(&MF_MT_AVG_BITRATE, video_bitrate as u32)?;
        video_out.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        video_out.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        video_out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        video_out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        video_out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
        let video_index = writer.AddStream(&video_out)?;
        writer
            .SetInputMediaType(video_index, &video_in, None)
            .context("the H.264 encoder rejected the video")?;

        let audio_index = if has_audio {
            let audio_out = MFCreateMediaType()?;
            audio_out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            audio_out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            audio_out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
            audio_out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            audio_out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            audio_out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_BITRATE / 8)?;
            let index = writer.AddStream(&audio_out)?;
            writer
                .SetInputMediaType(index, &audio_in, None)
                .context("the AAC encoder rejected the audio")?;
            Some(index)
        } else {
            None
        };

        let start_hns = (start * HNS_PER_SEC) as i64;
        let end_hns = (end * HNS_PER_SEC) as i64;
        reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(start_hns))?;
        writer.BeginWriting().context("starting the encoders")?;

        // Seeking lands on a keyframe before `start`; drop everything before it.
        let video_stream = video_stream_index(&reader)?;
        let mut video_done = false;
        let mut audio_done = audio_index.is_none();
        while !(video_done && audio_done) {
            let mut stream = 0u32;
            let mut flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample = None;
            reader
                .ReadSample(
                    ANY_STREAM,
                    0,
                    Some(&mut stream),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
                .context("decoding the clip")?;
            let is_video = stream == video_stream;
            let ended = flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0;
            // Deselecting a finished stream mid-read makes the video processor fail the next
            // read, so its remaining samples are read and dropped instead.
            if ended || timestamp >= end_hns {
                if is_video {
                    video_done = true;
                } else {
                    audio_done = true;
                }
                continue;
            }
            if (is_video && video_done) || (!is_video && audio_done) {
                continue;
            }
            let Some(sample) = sample else {
                continue;
            };
            if timestamp < start_hns {
                continue;
            }
            sample.SetSampleTime(timestamp - start_hns)?;
            let target = if is_video {
                video_index
            } else {
                match audio_index {
                    Some(index) => index,
                    None => continue,
                }
            };
            writer.WriteSample(target, &sample).with_context(|| {
                format!(
                    "encoding {} at {:.2} s",
                    if is_video { "video" } else { "audio" },
                    timestamp as f64 / HNS_PER_SEC
                )
            })?;
            if is_video {
                progress(((timestamp - start_hns) as f64 / (end_hns - start_hns) as f64) as f32);
            }
        }
        writer.Finalize().context("finishing the file")?;
    }
    Ok(())
}

fn stream_count(reader: &IMFSourceReader) -> u32 {
    let mut count = 0;
    while unsafe { reader.GetNativeMediaType(count, 0) }.is_ok() {
        count += 1;
    }
    count
}

/// The reader's actual index of its first video stream, to tell video samples from audio.
fn video_stream_index(reader: &IMFSourceReader) -> Result<u32> {
    unsafe {
        for index in 0.. {
            match reader.GetNativeMediaType(index, 0) {
                Ok(media_type) => {
                    if media_type.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Video {
                        return Ok(index);
                    }
                }
                Err(_) => break,
            }
        }
    }
    bail!("the file has no video stream")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_bitrates_get_smaller_frames_and_fewer_fps() {
        assert_eq!(
            plan(2560, 1440, 60, 8_000_000.0),
            Plan {
                width: 1920,
                height: 1080,
                fps: 60
            }
        );
        assert_eq!(
            plan(2560, 1440, 60, 2_000_000.0),
            Plan {
                width: 960,
                height: 540,
                fps: 30
            }
        );
        assert_eq!(
            plan(1280, 720, 30, 9_000_000.0),
            Plan {
                width: 1280,
                height: 720,
                fps: 30
            }
        );
        assert_eq!(
            plan(1920, 1080, 60, 300_000.0),
            Plan {
                width: 640,
                height: 360,
                fps: 30
            }
        );
    }
}
