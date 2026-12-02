//! Converts encoder output (Annex B for H.264/HEVC, OBU stream for AV1) into MP4 sample payloads,
//! lifting out the parameter sets that belong in the sample description.

use crate::mp4::VideoCodec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

/// Splits an Annex B byte stream into NAL unit payloads (start codes removed).
pub fn nal_units(stream: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= stream.len() {
        if stream[i] == 0 && stream[i + 1] == 0 && stream[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }

    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let mut end = starts.get(n + 1).map_or(stream.len(), |&next| next - 3);
            // A 4-byte start code leaves one extra zero before the next unit.
            while end > start && stream[end - 1] == 0 && n + 1 < starts.len() {
                end -= 1;
            }
            &stream[start..end]
        })
        .filter(|nal| !nal.is_empty())
        .collect()
}

/// One encoded frame ready for the MP4 sample table.
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Set when this frame carried a complete set of parameter sets.
    pub config: Option<VideoCodec>,
}

/// Keeps the most recent parameter sets, which encoders usually only repeat on keyframes.
#[derive(Default)]
pub struct Parser {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl Parser {
    pub fn parse(&mut self, codec: Codec, stream: &[u8]) -> AccessUnit {
        match codec {
            Codec::H264 => self.h264(stream),
            Codec::Hevc => self.hevc(stream),
            Codec::Av1 => av1(stream),
        }
    }

    fn h264(&mut self, stream: &[u8]) -> AccessUnit {
        let mut unit = AccessUnit {
            data: Vec::with_capacity(stream.len()),
            keyframe: false,
            config: None,
        };
        let mut fresh = false;
        for nal in nal_units(stream) {
            match nal[0] & 0x1f {
                7 => (self.sps, fresh) = (Some(nal.to_vec()), true),
                8 => (self.pps, fresh) = (Some(nal.to_vec()), true),
                9 => {}
                kind => {
                    unit.keyframe |= kind == 5;
                    push_length_prefixed(&mut unit.data, nal);
                }
            }
        }
        if fresh && let (Some(sps), Some(pps)) = (&self.sps, &self.pps) {
            unit.config = Some(VideoCodec::H264 {
                sps: sps.clone(),
                pps: pps.clone(),
            });
        }
        unit
    }

    fn hevc(&mut self, stream: &[u8]) -> AccessUnit {
        let mut unit = AccessUnit {
            data: Vec::with_capacity(stream.len()),
            keyframe: false,
            config: None,
        };
        let mut fresh = false;
        for nal in nal_units(stream) {
            match (nal[0] >> 1) & 0x3f {
                32 => (self.vps, fresh) = (Some(nal.to_vec()), true),
                33 => (self.sps, fresh) = (Some(nal.to_vec()), true),
                34 => (self.pps, fresh) = (Some(nal.to_vec()), true),
                35 => {}
                kind => {
                    // BLA, IDR and CRA pictures (IRAP) are random access points.
                    unit.keyframe |= (16..=21).contains(&kind);
                    push_length_prefixed(&mut unit.data, nal);
                }
            }
        }
        if fresh && let (Some(vps), Some(sps), Some(pps)) = (&self.vps, &self.sps, &self.pps) {
            unit.config = Some(VideoCodec::Hevc {
                vps: vps.clone(),
                sps: sps.clone(),
                pps: pps.clone(),
            });
        }
        unit
    }
}

fn push_length_prefixed(out: &mut Vec<u8>, nal: &[u8]) {
    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
    out.extend_from_slice(nal);
}

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;
const OBU_PADDING: u8 = 15;

/// Rewrites a temporal unit as MP4 expects: no temporal delimiters or padding, and every OBU sized.
fn av1(stream: &[u8]) -> AccessUnit {
    let mut unit = AccessUnit {
        data: Vec::with_capacity(stream.len()),
        keyframe: false,
        config: None,
    };
    let mut rest = stream;
    while let Some((&header, after)) = rest.split_first() {
        let kind = (header >> 3) & 0x0f;
        let has_extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        let (extension, after) = if has_extension && !after.is_empty() {
            (Some(after[0]), &after[1..])
        } else {
            (None, after)
        };
        let (payload, next) = if has_size {
            let Some((size, used)) = read_leb128(after) else {
                break;
            };
            let end = (used + size).min(after.len());
            (&after[used..end], &after[end..])
        } else {
            (after, &after[after.len()..])
        };
        rest = next;

        if kind == OBU_TEMPORAL_DELIMITER || kind == OBU_PADDING {
            continue;
        }
        let start = unit.data.len();
        unit.data.push(header | 0x02);
        if let Some(extension) = extension {
            unit.data.push(extension);
        }
        write_leb128(&mut unit.data, payload.len());
        unit.data.extend_from_slice(payload);
        if kind == OBU_SEQUENCE_HEADER {
            unit.keyframe = true;
            unit.config = Some(VideoCodec::Av1 {
                sequence_header: unit.data[start..].to_vec(),
            });
        }
    }
    unit
}

fn read_leb128(data: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for (i, byte) in data.iter().take(8).enumerate() {
        value |= ((byte & 0x7f) as usize) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

fn write_leb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Removes emulation prevention bytes (00 00 03) so header fields can be read directly.
pub fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &byte in nal {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        out.push(byte);
    }
    out
}

pub struct BitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    /// Reads up to 32 bits; past the end reads as zeros, which only affects malformed input.
    pub fn bits(&mut self, count: u32) -> u32 {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.position / 8).copied().unwrap_or(0);
            let bit = (byte >> (7 - self.position % 8)) & 1;
            value = (value << 1) | bit as u32;
            self.position += 1;
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_lifts_parameter_sets_and_detects_idr() {
        let stream = [
            0, 0, 0, 1, 0x09, 0xf0, // AUD
            0, 0, 0, 1, 0x67, 1, 2, // SPS
            0, 0, 1, 0x68, 3, // PPS
            0, 0, 0, 1, 0x65, 9, 9, 9, // IDR slice
        ];
        let unit = Parser::default().parse(Codec::H264, &stream);
        assert!(unit.keyframe);
        assert_eq!(unit.data, vec![0, 0, 0, 4, 0x65, 9, 9, 9]);
        assert!(matches!(
            unit.config,
            Some(VideoCodec::H264 { ref sps, ref pps }) if sps == &[0x67, 1, 2] && pps == &[0x68, 3]
        ));
    }

    #[test]
    fn h264_non_idr_slice_is_not_keyframe() {
        let unit = Parser::default().parse(Codec::H264, &[0, 0, 1, 0x41, 7, 7]);
        assert!(!unit.keyframe);
        assert!(unit.config.is_none());
        assert_eq!(unit.data, vec![0, 0, 0, 3, 0x41, 7, 7]);
    }

    #[test]
    fn hevc_lifts_vps_sps_pps_and_detects_irap() {
        let stream = [
            0, 0, 1, 0x40, 1, 0xaa, // VPS
            0, 0, 1, 0x42, 1, 0xbb, // SPS
            0, 0, 1, 0x44, 1, 0xcc, // PPS
            0, 0, 1, 0x26, 1, 0xdd, // IDR_W_RADL slice
        ];
        let unit = Parser::default().parse(Codec::Hevc, &stream);
        assert!(unit.keyframe);
        assert_eq!(unit.data, vec![0, 0, 0, 3, 0x26, 1, 0xdd]);
        assert!(matches!(unit.config, Some(VideoCodec::Hevc { .. })));
        let trailing = Parser::default().parse(Codec::Hevc, &[0, 0, 1, 0x02, 1, 0xee]);
        assert!(!trailing.keyframe);
    }

    #[test]
    fn av1_drops_temporal_delimiter_and_sizes_every_obu() {
        let stream = [
            0x12, 0x00, // temporal delimiter, size 0
            0x0a, 0x02, 0xaa, 0xbb, // sequence header, size 2
            0x30, 0xcc, 0xdd, // frame OBU without size field, runs to the end
        ];
        let unit = av1(&stream);
        assert!(unit.keyframe);
        assert_eq!(
            unit.data,
            vec![0x0a, 0x02, 0xaa, 0xbb, 0x32, 0x02, 0xcc, 0xdd]
        );
        assert!(matches!(
            unit.config,
            Some(VideoCodec::Av1 { ref sequence_header }) if sequence_header == &[0x0a, 0x02, 0xaa, 0xbb]
        ));
    }

    #[test]
    fn unescape_removes_emulation_prevention() {
        assert_eq!(unescape(&[1, 0, 0, 3, 1, 0, 0, 3]), vec![1, 0, 0, 1, 0, 0]);
    }

    #[test]
    fn leb128_round_trips() {
        let mut out = Vec::new();
        write_leb128(&mut out, 300);
        assert_eq!(out, vec![0xac, 0x02]);
        assert_eq!(read_leb128(&out), Some((300, 2)));
    }
}
