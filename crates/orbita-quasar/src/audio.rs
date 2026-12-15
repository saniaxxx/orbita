//! AAPI audio framing and Ogg/Opus input decoding.
//!
//! The station sends audio as binary WebSocket frames shaped as
//! `stream_id: u32 big endian || Ogg page`. [`parse_audio_frame`] splits that
//! frame; [`OpusDecoder`] turns the Ogg pages into PCM16 mono at 16 kHz for
//! the ASR service.
//!
//! This mirrors `src/codecs/ogg-parser.ts` and `src/codecs/opus-processor.ts`
//! from the TypeScript quasar: Ogg pages with sequence numbers 0 and 1 are
//! skipped (OpusHead/OpusTags), every segment of later pages is decoded as one
//! Opus packet.

use std::convert::TryFrom;

use audiopus::{Channels, MutSignals, SampleRate, coder::Decoder, packet::Packet};

/// Every AAPI message starts with this ASCII tag before the protobuf body.
pub const AAPI_MAGIC: &[u8; 4] = b"AAPI";
/// The first output audio stream id used by quasar (`lastOutputAudioStreamId`).
pub const FIRST_OUTPUT_STREAM_ID: i64 = 1024;
/// The ASR expects 16 kHz mono PCM16.
pub const SAMPLE_RATE: u32 = 16_000;

const OGG_MAGIC: &[u8; 4] = b"OggS";
const OGG_HEADER_LEN: usize = 27;
/// Opus packets are at most 120 ms; at 16 kHz that is 1920 samples. 5760 is a
/// comfortable 3× upper bound (360 ms at 16 kHz, the 120 ms limit at 48 kHz)
/// for malformed or future packets.
const MAX_DECODED_SAMPLES: usize = 5760;

/// A binary AAPI frame with the stream id already split off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrame<'a> {
    pub stream_id: i64,
    pub payload: &'a [u8],
}

/// One parsed Ogg page. Only the fields needed for Opus decoding are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OggPage {
    pub sequence_number: u32,
    pub segments: Vec<Vec<u8>>,
}

/// Duration of a complete Ogg/Opus file, from the granule position of its last
/// page (Opus always counts 48 kHz samples there).
pub fn ogg_duration_ms(bytes: &[u8]) -> Option<u64> {
    let start = bytes
        .windows(OGG_MAGIC.len())
        .rposition(|window| window == OGG_MAGIC)?;
    let granule = bytes.get(start + 6..start + 14)?;
    Some(u64::from_le_bytes(granule.try_into().ok()?) / 48)
}

/// Splits `stream_id || Ogg payload` binary frames.
pub fn parse_audio_frame(bytes: &[u8]) -> Result<AudioFrame<'_>, String> {
    if bytes.len() < 4 {
        return Err(format!("audio frame is only {} bytes", bytes.len()));
    }
    let stream_id = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    Ok(AudioFrame {
        stream_id: i64::from(stream_id),
        payload: &bytes[4..],
    })
}

/// Parses one or more concatenated Ogg pages.
///
/// The station sends whole pages per WebSocket frame, like the TypeScript
/// implementation, which also parses each incoming chunk on its own.
pub fn parse_ogg_pages(chunk: &[u8]) -> Result<Vec<OggPage>, String> {
    let mut pages = Vec::new();
    let mut position = 0;

    while position < chunk.len() {
        if chunk.len() - position < OGG_HEADER_LEN {
            return Err(format!(
                "truncated Ogg page header at byte {position} of {}",
                chunk.len()
            ));
        }
        if &chunk[position..position + 4] != OGG_MAGIC {
            return Err(format!("not an Ogg chunk at byte {position}"));
        }
        if chunk[position + 4] != 0 {
            return Err("unsupported Ogg stream structure version".to_owned());
        }

        let sequence_number = u32::from_le_bytes([
            chunk[position + 18],
            chunk[position + 19],
            chunk[position + 20],
            chunk[position + 21],
        ]);
        let segments_count = usize::from(chunk[position + 26]);
        let table_start = position + OGG_HEADER_LEN;
        let table_end = table_start + segments_count;
        if table_end > chunk.len() {
            return Err(format!("truncated Ogg segment table at byte {position}"));
        }

        let mut data_position = table_end;
        let mut segments = Vec::with_capacity(segments_count);
        for &size in &chunk[table_start..table_end] {
            let size = usize::from(size);
            let end = data_position
                .checked_add(size)
                .ok_or_else(|| "Ogg segment length overflow".to_owned())?;
            if end > chunk.len() {
                return Err(format!("truncated Ogg segment at byte {data_position}"));
            }
            segments.push(chunk[data_position..end].to_vec());
            data_position = end;
        }

        pages.push(OggPage {
            sequence_number,
            segments,
        });
        position = data_position;
    }

    Ok(pages)
}

/// Opus decoder for the station's 16 kHz mono voice stream.
pub struct OpusDecoder {
    decoder: Decoder,
    scratch: [i16; MAX_DECODED_SAMPLES],
}

impl OpusDecoder {
    pub fn new() -> Result<Self, String> {
        let decoder = Decoder::new(SampleRate::Hz16000, Channels::Mono)
            .map_err(|error| format!("creating the Opus decoder: {error}"))?;
        Ok(Self {
            decoder,
            scratch: [0; MAX_DECODED_SAMPLES],
        })
    }

    /// Decodes a chunk of Ogg pages into interleaved PCM16 samples.
    ///
    /// Pages with sequence numbers 0 and 1 carry `OpusHead` and `OpusTags`,
    /// not audio. Empty segments (continuation padding) are skipped.
    pub fn decode_ogg(&mut self, chunk: &[u8]) -> Result<Vec<i16>, String> {
        let pages = parse_ogg_pages(chunk)?;
        let mut pcm = Vec::new();

        for page in pages {
            if page.sequence_number <= 1 {
                continue;
            }
            for segment in page.segments {
                if segment.is_empty() {
                    continue;
                }
                let packet = Packet::try_from(segment.as_slice())
                    .map_err(|error| format!("invalid Opus packet: {error}"))?;
                let signals = MutSignals::try_from(self.scratch.as_mut_slice())
                    .map_err(|error| format!("Opus output buffer: {error}"))?;
                let samples = self
                    .decoder
                    .decode(Some(packet), signals, false)
                    .map_err(|error| format!("decoding Opus: {error}"))?;
                pcm.extend_from_slice(&self.scratch[..samples]);
            }
        }

        Ok(pcm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(sequence_number: u32, segment: &[u8]) -> Vec<u8> {
        assert!(segment.len() <= 255);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(OGG_MAGIC);
        bytes.push(0);
        bytes.push(0);
        bytes.extend_from_slice(&0_u64.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.extend_from_slice(&sequence_number.to_le_bytes());
        bytes.extend_from_slice(&0_u32.to_le_bytes());
        bytes.push(1);
        bytes.push(segment.len() as u8);
        bytes.extend_from_slice(segment);
        bytes
    }

    #[test]
    fn splits_the_stream_id_from_audio() {
        let frame = parse_audio_frame(&[0, 0, 0, 42, 1, 2, 3]).unwrap();
        assert_eq!(frame.stream_id, 42);
        assert_eq!(frame.payload, &[1, 2, 3]);
    }

    #[test]
    fn rejects_short_audio_frames() {
        assert!(parse_audio_frame(&[0, 0, 0]).is_err());
    }

    #[test]
    fn parses_concatenated_ogg_pages() {
        let mut chunk = page(0, b"OpusHead");
        chunk.extend(page(2, b"packet"));
        chunk.extend(page(3, b"next"));

        let pages = parse_ogg_pages(&chunk).unwrap();
        assert_eq!(pages.len(), 3);
        assert_eq!(pages[0].sequence_number, 0);
        assert_eq!(pages[0].segments, vec![b"OpusHead".to_vec()]);
        assert_eq!(pages[1].sequence_number, 2);
        assert_eq!(pages[2].segments, vec![b"next".to_vec()]);
    }

    #[test]
    fn rejects_a_truncated_ogg_page() {
        let bytes = page(2, b"packet");
        assert!(parse_ogg_pages(&bytes[..bytes.len() - 1]).is_err());
        assert!(parse_ogg_pages(b"nope").is_err());
    }

    #[test]
    fn skips_opus_header_pages() {
        let mut decoder = OpusDecoder::new().unwrap();
        let mut chunk = page(0, b"OpusHead");
        chunk.extend(page(1, b"OpusTags"));
        assert!(decoder.decode_ogg(&chunk).unwrap().is_empty());
    }

    #[test]
    fn decodes_an_opus_packet() {
        let encoder = audiopus::coder::Encoder::new(
            SampleRate::Hz16000,
            Channels::Mono,
            audiopus::Application::Voip,
        )
        .unwrap();
        let pcm: Vec<i16> = (0..960)
            .map(|index| ((index as f32 * 0.1).sin() * 3000.0) as i16)
            .collect();
        let mut packet = vec![0_u8; 4096];
        let len = encoder.encode(&pcm, &mut packet).unwrap();
        packet.truncate(len);

        let mut decoder = OpusDecoder::new().unwrap();
        let decoded = decoder.decode_ogg(&page(2, &packet)).unwrap();
        assert_eq!(decoded.len(), pcm.len());
        assert!(decoded.iter().any(|sample| *sample != 0));
    }

    #[test]
    fn reads_the_duration_from_the_last_page() {
        let mut file = Vec::new();
        for granule in [0_u64, 96_000] {
            file.extend_from_slice(b"OggS\0\0");
            file.extend_from_slice(&granule.to_le_bytes());
            file.extend_from_slice(&[0; 13]);
        }
        assert_eq!(ogg_duration_ms(&file), Some(2000));
        assert_eq!(ogg_duration_ms(b"not ogg"), None);
    }
}
