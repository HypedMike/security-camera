//! Ogg Opus to samples.

use std::io::Cursor;

use ogg::reading::PacketReader;
use opus_decoder::OpusDecoder;

/// Opus always decodes at 48 kHz; the rate in the header is only the one of
/// the original recording.
pub const RATE: u32 = 48_000;

/// The longest Opus packet: 120 ms at 48 kHz.
const MAX_PACKET_SAMPLES: usize = 5760;

/// Decoded sound.
#[derive(Clone, Debug, PartialEq)]
pub struct Pcm {
    /// Samples a second, for each channel.
    pub rate: u32,
    /// 1 or 2.
    pub channels: usize,
    /// Between -1 and 1, the channels of a frame one after the other.
    pub samples: Vec<f32>,
}

impl Pcm {
    /// How many samples each channel has.
    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }
}

/// What the first packet of an Ogg Opus stream says (RFC 7845, 5.1).
struct Head {
    channels: usize,
    /// Samples at the start that are only there to warm up the decoder.
    pre_skip: usize,
    /// Gain to apply, in dB.
    gain_db: f32,
}

fn parse_head(p: &[u8]) -> Result<Head, String> {
    if p.len() < 19 || &p[..8] != b"OpusHead" {
        return Err("voice: not an Ogg Opus file".into());
    }
    // only the major version is fixed: 0 (the field says 1, 2, ... 15)
    if p[8] >> 4 != 0 {
        return Err(format!("voice: Opus header version {} not supported", p[8]));
    }
    let channels = p[9] as usize;
    let pre_skip = u16::from_le_bytes([p[10], p[11]]) as usize;
    let gain = i16::from_le_bytes([p[16], p[17]]);
    let family = p[18];
    // family 0 is one stream, mono or stereo: what voice notes are
    if family != 0 || !(1..=2).contains(&channels) {
        return Err(format!(
            "voice: {channels} channels with mapping family {family} not supported, only mono or stereo"
        ));
    }
    Ok(Head {
        channels,
        pre_skip,
        gain_db: gain as f32 / 256.0,
    })
}

/// Decodes a whole Ogg Opus file. Only the first stream in it is decoded.
pub fn decode(data: &[u8]) -> Result<Pcm, String> {
    let mut reader = PacketReader::new(Cursor::new(data));
    let mut next = || {
        reader
            .read_packet()
            .map_err(|e| format!("voice: bad Ogg file: {e}"))
    };

    let first = next()?.ok_or("voice: empty file")?;
    let serial = first.stream_serial();
    let head = parse_head(&first.data)?;
    // the second packet is the comments (OpusTags): nothing to play
    match next()? {
        Some(p) if p.stream_serial() == serial && p.data.starts_with(b"OpusTags") => {}
        _ => return Err("voice: the Opus comment header is missing".into()),
    }

    let mut decoder =
        OpusDecoder::new(RATE, head.channels).map_err(|e| format!("voice: Opus decoder: {e:?}"))?;
    let mut buf = vec![0f32; MAX_PACKET_SAMPLES * head.channels];
    let mut samples = Vec::new();
    // the granule position of the last page: the samples there are, pre-skip
    // included, which is how the encoder says the end is padding
    let mut end_granule = None;
    while let Some(p) = next()? {
        if p.stream_serial() != serial {
            continue;
        }
        let n = decoder
            .decode_float(&p.data, &mut buf, false)
            .map_err(|e| format!("voice: bad Opus packet: {e:?}"))?;
        samples.extend_from_slice(&buf[..n * head.channels]);
        if p.last_in_stream() {
            end_granule = Some(p.absgp_page());
            break;
        }
    }

    let skip = (head.pre_skip * head.channels).min(samples.len());
    samples.drain(..skip);
    if let Some(g) = end_granule {
        let frames = (g as usize).saturating_sub(head.pre_skip);
        samples.truncate(frames * head.channels);
    }
    if samples.is_empty() {
        return Err("voice: no sound in the file".into());
    }
    let gain = 10f32.powf(head.gain_db / 20.0);
    for s in &mut samples {
        *s = (*s * gain).clamp(-1.0, 1.0);
    }
    Ok(Pcm {
        rate: RATE,
        channels: head.channels,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_is_checked() {
        let mut h = b"OpusHead".to_vec();
        h.extend_from_slice(&[1, 1, 0x38, 0x01, 0x80, 0xbb, 0, 0, 0x00, 0x01, 0]);
        let head = parse_head(&h).unwrap();
        assert_eq!((head.channels, head.pre_skip), (1, 312));
        assert_eq!(head.gain_db, 1.0);

        let mut surround = h.clone();
        surround[9] = 6;
        surround[18] = 1;
        assert!(parse_head(&surround).is_err());
        let mut future = h.clone();
        future[8] = 0x10;
        assert!(parse_head(&future).is_err());
        assert!(parse_head(b"OggS").is_err());
    }

    #[test]
    fn garbage_is_an_error() {
        assert!(decode(b"").is_err());
        assert!(decode(b"not an ogg file at all, just text").is_err());
        assert!(decode(&[0u8; 4096]).is_err());
    }
}
