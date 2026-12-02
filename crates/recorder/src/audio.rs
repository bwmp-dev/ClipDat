use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{
    SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::HSTRING;

use crate::buffer::{Packet, ReplayBuffer};
use crate::com::ComThread;
use crate::mux::AAC_BITRATE;
use crate::util::{HNS_PER_SEC, log, now_hns};
use crate::video::{copy_sample, enum_transforms};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const FRAME: usize = 1024;
/// Mixing runs this far behind real time so late device packets still land at their true position.
const LATENCY_FRAMES: u64 = SAMPLE_RATE as u64 / 10;
/// Timestamp disagreement tolerated before a source is resynchronised to its own clock.
const MAX_JITTER_FRAMES: u64 = SAMPLE_RATE as u64 / 20;

pub struct AudioSettings {
    pub system: bool,
    pub mic: bool,
    pub mic_volume: f32,
    /// Endpoint ID of the microphone; `None` follows the Windows default.
    pub mic_device: Option<String>,
    /// Also encode each source on its own track, after the mixed one.
    pub separate_tracks: bool,
}

pub fn spawn(
    settings: AudioSettings,
    buffer: Arc<Mutex<ReplayBuffer>>,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
) -> Result<Option<JoinHandle<()>>> {
    if !settings.system && !settings.mic {
        return Ok(None);
    }
    let handle = thread::Builder::new().name("audio".into()).spawn(move || {
        if let Err(e) = run(&settings, &buffer, &stop) {
            let message = format!("audio stopped: {e:#}");
            log(&message);
            *error.lock().unwrap() = Some(message);
        }
    })?;
    Ok(Some(handle))
}

fn run(settings: &AudioSettings, buffer: &Mutex<ReplayBuffer>, stop: &AtomicBool) -> Result<()> {
    let _com = ComThread::mta()?;
    let mut kinds = Vec::new();
    if settings.system {
        kinds.push((SourceKind::System, 1.0));
    }
    if settings.mic {
        kinds.push((SourceKind::Mic, settings.mic_volume));
    }

    let start = now_hns();
    let mut emitted = 0u64;
    let mut sources: Vec<Source> = kinds
        .into_iter()
        .filter_map(|(kind, gain)| {
            match Source::open(kind, gain, emitted, settings.mic_device.as_deref()) {
                Ok(source) => Some(source),
                Err(e) => {
                    log(&format!("audio: {kind:?} capture unavailable: {e:#}"));
                    None
                }
            }
        })
        .collect();
    if sources.is_empty() {
        return Err(anyhow!("no audio devices could be opened"));
    }

    // Track 0 is always the mix; `Some(i)` tracks carry source `i` alone.
    let mut tracks: Vec<(Option<usize>, AacEncoder)> = vec![(None, AacEncoder::new()?)];
    let mut names = vec![match sources.as_slice() {
        [only] => only.kind.track_name().to_string(),
        _ => "Desktop + mic".to_string(),
    }];
    if settings.separate_tracks && sources.len() > 1 {
        for (index, source) in sources.iter().enumerate() {
            tracks.push((Some(index), AacEncoder::new()?));
            names.push(source.kind.track_name().to_string());
        }
    }
    buffer.lock().unwrap().set_audio_tracks(names);

    let mut parts = vec![[0f32; FRAME * CHANNELS]; sources.len()];
    let mut mix = [0f32; FRAME * CHANNELS];
    let mut pcm = [0i16; FRAME * CHANNELS];

    while !stop.load(Ordering::Relaxed) {
        for source in &mut sources {
            if let Err(e) = source.read(start, emitted) {
                // Usually the default device changed or was unplugged; follow the new default.
                log(&format!(
                    "audio: {:?} capture lost ({e}), reopening",
                    source.kind
                ));
                match Source::open(
                    source.kind,
                    source.gain,
                    emitted,
                    settings.mic_device.as_deref(),
                ) {
                    Ok(reopened) => *source = reopened,
                    Err(e) => log(&format!("audio: reopening {:?} failed: {e:#}", source.kind)),
                }
            }
        }

        let elapsed =
            ((now_hns() - start) as i128 * SAMPLE_RATE as i128 / HNS_PER_SEC as i128) as u64;
        let target = elapsed.saturating_sub(LATENCY_FRAMES);
        while emitted + FRAME as u64 <= target {
            mix.fill(0.0);
            for (source, part) in sources.iter_mut().zip(&mut parts) {
                part.fill(0.0);
                source.take(emitted, part);
                for (total, sample) in mix.iter_mut().zip(part.iter()) {
                    *total += sample;
                }
            }
            let pts = start + (emitted as i128 * HNS_PER_SEC as i128 / SAMPLE_RATE as i128) as i64;
            for (index, (source, encoder)) in tracks.iter_mut().enumerate() {
                let samples = source.map_or(&mix, |i| &parts[i]);
                for (out, sample) in pcm.iter_mut().zip(samples) {
                    *out = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                }
                let packets = encoder.encode(pts, &pcm)?;
                let mut buffer = buffer.lock().unwrap();
                for (pts, data) in packets {
                    buffer.push_audio(
                        index,
                        Packet {
                            pts,
                            data: Bytes::from(data),
                            keyframe: true,
                        },
                    );
                }
            }
            emitted += FRAME as u64;
        }

        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum SourceKind {
    System,
    Mic,
}

impl SourceKind {
    fn track_name(self) -> &'static str {
        match self {
            SourceKind::System => protocol::DESKTOP_AUDIO_TRACK,
            SourceKind::Mic => protocol::MIC_TRACK,
        }
    }
}

struct Source {
    kind: SourceKind,
    gain: f32,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    timeline: Timeline,
}

impl Source {
    /// `mic_device` picks a specific microphone by endpoint ID; desktop audio always uses the default output.
    fn open(kind: SourceKind, gain: f32, emitted: u64, mic_device: Option<&str>) -> Result<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = match (kind, mic_device) {
                (SourceKind::Mic, Some(id)) => enumerator
                    .GetDevice(&HSTRING::from(id))
                    .context("the chosen microphone isn't connected")?,
                (SourceKind::Mic, None) => enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .context("no default microphone")?,
                (SourceKind::System, _) => enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .context("no default output device")?,
            };
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

            // Ask for 48 kHz stereo float regardless of the device format; WASAPI converts for us.
            let format = WAVEFORMATEXTENSIBLE {
                Format: WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                    nChannels: CHANNELS as u16,
                    nSamplesPerSec: SAMPLE_RATE,
                    nAvgBytesPerSec: SAMPLE_RATE * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 22,
                },
                Samples: WAVEFORMATEXTENSIBLE_0 {
                    wValidBitsPerSample: 32,
                },
                dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
                SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            };
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if let SourceKind::System = kind {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                2_000_000,
                0,
                &format.Format,
                None,
            )?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Self {
                kind,
                gain,
                client,
                capture,
                timeline: Timeline::new(emitted),
            })
        }
    }

    fn read(&mut self, start: i64, emitted: u64) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0;
                let mut flags = 0;
                let mut qpc = 0u64;
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;

                let pos = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                    self.timeline.next_pos
                } else {
                    ((qpc as i64 - start).max(0) as i128 * SAMPLE_RATE as i128
                        / HNS_PER_SEC as i128) as u64
                };
                let samples = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null()
                {
                    None
                } else {
                    Some(std::slice::from_raw_parts(
                        data as *const f32,
                        frames as usize * CHANNELS,
                    ))
                };
                self.timeline.place(pos, frames as u64, samples, emitted);
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }

    fn take(&mut self, emitted: u64, mix: &mut [f32; FRAME * CHANNELS]) {
        self.timeline.take(emitted, mix, self.gain);
    }
}

/// A source's samples positioned on the shared mix timeline.
struct Timeline {
    /// Interleaved stereo; the front sample is at frame `emitted` of the mix timeline.
    samples: VecDeque<f32>,
    /// Timeline frame just past the last buffered sample.
    next_pos: u64,
}

impl Timeline {
    fn new(emitted: u64) -> Self {
        Self {
            samples: VecDeque::new(),
            next_pos: emitted,
        }
    }

    fn place(&mut self, pos: u64, frames: u64, samples: Option<&[f32]>, emitted: u64) {
        if pos + frames <= emitted {
            return;
        }
        let mut skip = 0;
        if pos > self.next_pos {
            // Loopback delivers nothing while the system is silent, so gaps are real silence.
            let gap = (pos - self.next_pos) as usize * CHANNELS;
            self.samples.extend(std::iter::repeat_n(0.0, gap));
            self.next_pos = pos;
        } else if self.next_pos - pos > MAX_JITTER_FRAMES {
            skip = (self.next_pos - pos).min(frames);
        }
        let range = skip as usize * CHANNELS..frames as usize * CHANNELS;
        match samples {
            Some(samples) => self.samples.extend(&samples[range]),
            None => self.samples.extend(std::iter::repeat_n(0.0, range.len())),
        }
        self.next_pos += frames - skip;
    }

    fn take(&mut self, emitted: u64, mix: &mut [f32; FRAME * CHANNELS], gain: f32) {
        for out in mix.iter_mut() {
            *out += self.samples.pop_front().unwrap_or(0.0) * gain;
        }
        self.next_pos = self.next_pos.max(emitted + FRAME as u64);
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

struct AacEncoder {
    transform: IMFTransform,
    output_size: u32,
}

impl AacEncoder {
    fn new() -> Result<Self> {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let activates = enum_transforms(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            &input,
            Some(&output),
        )?;
        let activate = activates
            .first()
            .ok_or_else(|| anyhow!("no AAC encoder installed"))?;
        let transform: IMFTransform = unsafe { activate.ActivateObject()? };

        unsafe {
            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BITRATE / 8)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
            transform
                .SetOutputType(0, &output, 0)
                .context("AAC encoder rejected output type")?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (CHANNELS * 2) as u32)?;
            input.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                SAMPLE_RATE * (CHANNELS * 2) as u32,
            )?;
            transform
                .SetInputType(0, &input, 0)
                .context("AAC encoder rejected PCM input")?;

            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let output_size = transform.GetOutputStreamInfo(0)?.cbSize.max(8192);
            Ok(Self {
                transform,
                output_size,
            })
        }
    }

    fn encode(&mut self, pts: i64, pcm: &[i16]) -> Result<Vec<(i64, Vec<u8>)>> {
        let bytes = pcm.len() * 2;
        let duration = (pcm.len() / CHANNELS) as i64 * HNS_PER_SEC / SAMPLE_RATE as i64;
        let mut packets = Vec::new();
        unsafe {
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, data, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration(duration)?;
            self.transform
                .ProcessInput(0, &sample, 0)
                .context("encoding audio")?;

            loop {
                let out = MFCreateSample()?;
                out.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(out.clone())),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                std::mem::ManuallyDrop::drop(&mut buffers[0].pSample);
                std::mem::ManuallyDrop::drop(&mut buffers[0].pEvents);
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(e).context("reading encoded audio"),
                    Ok(()) => packets.push((out.GetSampleTime()?, copy_sample(&out)?)),
                }
            }
        }
        Ok(packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ones(frames: usize) -> Vec<f32> {
        vec![1.0; frames * CHANNELS]
    }

    #[test]
    fn gap_before_packet_is_filled_with_silence() {
        let mut timeline = Timeline::new(0);
        timeline.place(100, 10, Some(&ones(10)), 0);
        assert_eq!(timeline.next_pos, 110);
        assert_eq!(timeline.samples.len(), 110 * CHANNELS);
        assert_eq!(timeline.samples[0], 0.0);
        assert_eq!(timeline.samples[100 * CHANNELS], 1.0);
    }

    #[test]
    fn small_jitter_is_treated_as_contiguous() {
        let mut timeline = Timeline::new(0);
        timeline.place(0, 480, Some(&ones(480)), 0);
        timeline.place(470, 480, Some(&ones(480)), 0);
        assert_eq!(timeline.next_pos, 960);
    }

    #[test]
    fn large_overlap_drops_the_repeated_part() {
        let mut timeline = Timeline::new(0);
        timeline.place(0, 4800, Some(&ones(4800)), 0);
        timeline.place(0, 6000, Some(&ones(6000)), 0);
        assert_eq!(timeline.next_pos, 6000);
        assert_eq!(timeline.samples.len(), 6000 * CHANNELS);
    }

    #[test]
    fn packets_entirely_before_mix_position_are_dropped() {
        let mut timeline = Timeline::new(2048);
        timeline.place(0, 1024, Some(&ones(1024)), 2048);
        assert!(timeline.samples.is_empty());
    }

    #[test]
    fn take_pads_starved_source_and_advances_position() {
        let mut timeline = Timeline::new(0);
        timeline.place(0, 100, Some(&ones(100)), 0);
        let mut mix = [0f32; FRAME * CHANNELS];
        timeline.take(0, &mut mix, 0.5);
        assert_eq!(mix[0], 0.5);
        assert_eq!(mix[100 * CHANNELS], 0.0);
        assert_eq!(timeline.next_pos, FRAME as u64);
        assert!(timeline.samples.is_empty());
    }
}
