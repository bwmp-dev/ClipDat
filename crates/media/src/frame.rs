use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::core::{GUID, HSTRING};

/// A decoded video frame, 8-bit BGRA, rows top to bottom.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

const HNS_PER_SEC: f64 = 10_000_000.0;
// The windows crate exposes these as i32 constants; the source reader takes them as u32.
const FIRST_VIDEO_STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
const ALL_STREAMS: u32 = MF_SOURCE_READER_ALL_STREAMS.0 as u32;

/// Decodes the frame shown at `seconds`, scaled down to at most `max_width` pixels wide.
pub fn frame_at(path: &Path, seconds: f64, max_width: u32) -> Result<Frame> {
    let _com = ComScope::enter()?;
    let video = Video::open(path)?;
    let target = (seconds.max(0.0) * HNS_PER_SEC) as i64;
    video.seek(target)?;

    // Seeking lands on the keyframe before the target; decode forward to the requested frame.
    let mut chosen = None;
    while let Some((timestamp, sample)) = video.read()? {
        chosen = Some(sample);
        if timestamp >= target {
            break;
        }
    }
    let sample = chosen.ok_or_else(|| anyhow!("the video has no frames"))?;
    Ok(downscale(video.convert(&sample)?, max_width))
}

/// Decodes frames in order, for playback-style previews.
pub struct FrameReader {
    video: Video,
    max_width: u32,
    _com: ComScope,
}

impl FrameReader {
    pub fn open(path: &Path, max_width: u32) -> Result<Self> {
        let com = ComScope::enter()?;
        Ok(Self {
            video: Video::open(path)?,
            max_width,
            _com: com,
        })
    }

    /// The next frame and its time in seconds, or `None` at the end of the video.
    /// `keep` sees each frame's time first; frames it rejects are skipped without converting them.
    pub fn next(&mut self, mut keep: impl FnMut(f64) -> bool) -> Result<Option<(f64, Frame)>> {
        while let Some((timestamp, sample)) = self.video.read()? {
            let seconds = timestamp as f64 / HNS_PER_SEC;
            if keep(seconds) {
                let frame = downscale(self.video.convert(&sample)?, self.max_width);
                return Ok(Some((seconds, frame)));
            }
        }
        Ok(None)
    }

    pub fn rewind(&mut self) -> Result<()> {
        self.video.seek(0)
    }
}

/// A source reader set up to deliver the first video stream as RGB32.
struct Video {
    reader: IMFSourceReader,
}

impl Video {
    fn open(path: &Path) -> Result<Self> {
        media_foundation()?;
        unsafe {
            let mut attributes = None;
            MFCreateAttributes(&mut attributes, 1)?;
            let attributes = attributes.ok_or_else(|| anyhow!("no attribute store"))?;
            // Lets the reader convert whatever the decoder outputs (NV12, P010, ...) to RGB32.
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), &attributes)
                .with_context(|| format!("opening {}", path.display()))?;
            reader.SetStreamSelection(ALL_STREAMS, false)?;
            reader.SetStreamSelection(FIRST_VIDEO_STREAM, true)?;

            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader
                .SetCurrentMediaType(FIRST_VIDEO_STREAM, None, &output)
                .context(
                    "no decoder for this video; HEVC and AV1 need the Microsoft Store video extensions",
                )?;
            Ok(Self { reader })
        }
    }

    fn seek(&self, hns: i64) -> Result<()> {
        unsafe {
            self.reader
                .SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(hns))?
        };
        Ok(())
    }

    /// The next decoded sample and its timestamp (100 ns units), or `None` at the end.
    fn read(&self) -> Result<Option<(i64, IMFSample)>> {
        loop {
            let mut flags = 0u32;
            let mut timestamp = 0i64;
            let mut sample = None;
            unsafe {
                self.reader.ReadSample(
                    FIRST_VIDEO_STREAM,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )?
            };
            if let Some(sample) = sample {
                return Ok(Some((timestamp, sample)));
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Ok(None);
            }
        }
    }

    fn convert(&self, sample: &IMFSample) -> Result<Frame> {
        unsafe {
            let current = self.reader.GetCurrentMediaType(FIRST_VIDEO_STREAM)?;
            let size = current.GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (width, height) = ((size >> 32) as u32, size as u32);
            let stride = current
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map_or(width as i32 * 4, |s| s as i32);

            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut data = std::ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut data, None, Some(&mut length))?;
            let bytes = std::slice::from_raw_parts(data, length as usize);
            let frame = copy_rows(bytes, width, height, stride);
            buffer.Unlock()?;
            frame
        }
    }
}

fn copy_rows(bytes: &[u8], width: u32, height: u32, stride: i32) -> Result<Frame> {
    let row = width as usize * 4;
    let pitch = stride.unsigned_abs() as usize;
    if pitch < row || bytes.len() < pitch * (height as usize - 1) + row {
        bail!("decoded frame is smaller than its format says");
    }
    let mut bgra = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        // A negative stride means the image is stored bottom-up.
        let source_row = if stride < 0 {
            height as usize - 1 - y
        } else {
            y
        };
        bgra.extend_from_slice(&bytes[source_row * pitch..source_row * pitch + row]);
    }
    // RGB32's fourth byte is padding, not alpha.
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
    Ok(Frame {
        width,
        height,
        bgra,
    })
}

/// Box filter: each output pixel averages the source pixels it covers.
fn downscale(frame: Frame, max_width: u32) -> Frame {
    if frame.width <= max_width || max_width == 0 {
        return frame;
    }
    let width = max_width;
    let height = ((frame.height as u64 * width as u64 / frame.width as u64) as u32).max(1);
    let mut bgra = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height {
        let y0 = y * frame.height / height;
        let y1 = ((y + 1) * frame.height / height).max(y0 + 1);
        for x in 0..width {
            let x0 = x * frame.width / width;
            let x1 = ((x + 1) * frame.width / width).max(x0 + 1);
            let mut sum = [0u32; 4];
            for sy in y0..y1 {
                let start = (sy * frame.width + x0) as usize * 4;
                for pixel in frame.bgra[start..start + (x1 - x0) as usize * 4]
                    .as_chunks::<4>()
                    .0
                {
                    for (total, &value) in sum.iter_mut().zip(pixel) {
                        *total += value as u32;
                    }
                }
            }
            let count = (x1 - x0) * (y1 - y0);
            let out = (y * width + x) as usize * 4;
            for (channel, total) in sum.iter().enumerate() {
                bgra[out + channel] = (total / count) as u8;
            }
        }
    }
    Frame {
        width,
        height,
        bgra,
    }
}

pub(crate) fn media_foundation() -> Result<()> {
    static STARTED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    // Started once for the process and never shut down; the OS reclaims it at exit.
    STARTED
        .get_or_init(|| {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|e| e.to_string())
        })
        .clone()
        .map_err(|e| anyhow!("starting Media Foundation: {e}"))
}

/// Media Foundation's stream number for the MP4 track at position `track` in the file, or `None`
/// if there's no such stream. Its MPEG-4 source lists tracks in reverse file order (checked on
/// Windows 11 with clips laid out four different ways), and ignores which audio track the file
/// marks as default: its stream 0 is the file's last track.
pub(crate) fn mp4_stream(stream_count: u32, track: u32) -> Option<u32> {
    stream_count.checked_sub(track + 1)
}

/// Initialises COM for the current thread if the caller hasn't already.
pub(crate) struct ComScope {
    owned: bool,
}

impl ComScope {
    pub(crate) fn enter() -> Result<Self> {
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            // Already initialised as single-threaded by someone else, which also works.
            return Ok(Self { owned: false });
        }
        result.ok().context("initialising COM")?;
        Ok(Self { owned: true })
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.owned {
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_averages_blocks_and_keeps_aspect() {
        let frame = Frame {
            width: 4,
            height: 2,
            bgra: [
                [0, 0, 0, 255],
                [100, 100, 100, 255],
                [200, 200, 200, 255],
                [200, 200, 200, 255],
            ]
            .repeat(2)
            .concat(),
        };
        let small = downscale(frame, 2);
        assert_eq!((small.width, small.height), (2, 1));
        assert_eq!(&small.bgra[..4], &[50, 50, 50, 255]);
        assert_eq!(&small.bgra[4..], &[200, 200, 200, 255]);
    }

    #[test]
    fn bottom_up_rows_are_flipped() {
        let bytes = [1, 1, 1, 0, 2, 2, 2, 0];
        let frame = copy_rows(&bytes, 1, 2, -4).unwrap();
        assert_eq!(frame.bgra, vec![2, 2, 2, 255, 1, 1, 1, 255]);
    }
}
