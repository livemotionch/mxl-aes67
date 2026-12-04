//! RTP (RFC 3550) packets of linear audio (RFC 3190: L24, L16), as AES67
//! sends them: big-endian, interleaved, timestamps counting samples since
//! the PTP epoch (`mediaclk:direct=0`).

use super::sdp::Encoding;
use super::RATE;

/// The RTP header the gateway reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub payload_type: u8,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

/// The header of `packet` and where its payload is. `None` for what is not
/// RTP version 2, or is truncated.
pub fn parse(packet: &[u8]) -> Option<(Header, &[u8])> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let padding = packet[0] & 0x20 != 0;
    let extension = packet[0] & 0x10 != 0;
    let csrc = usize::from(packet[0] & 0x0f);
    let header = Header {
        payload_type: packet[1] & 0x7f,
        sequence: u16::from_be_bytes([packet[2], packet[3]]),
        timestamp: u32::from_be_bytes(packet[4..8].try_into().ok()?),
        ssrc: u32::from_be_bytes(packet[8..12].try_into().ok()?),
    };
    let mut start = 12 + csrc * 4;
    if extension {
        let words = packet.get(start + 2..start + 4)?;
        start += 4 + usize::from(u16::from_be_bytes([words[0], words[1]])) * 4;
    }
    let mut end = packet.len();
    if padding {
        end = end.checked_sub(usize::from(*packet.last()?))?;
    }
    (start <= end).then(|| (header, &packet[start..end]))
}

/// Decode `payload` (interleaved, `channels` per frame) into `out` as
/// interleaved f32, `out_channels` per frame: extra channels of the stream
/// are left out, missing ones are silence. Returns the frames decoded.
pub fn decode(
    payload: &[u8],
    encoding: Encoding,
    channels: usize,
    out_channels: usize,
    out: &mut Vec<f32>,
) -> usize {
    let width = encoding.bytes();
    let frame = width * channels.max(1);
    let frames = payload.len() / frame;
    out.clear();
    out.reserve(frames * out_channels);
    for f in 0..frames {
        let at = &payload[f * frame..(f + 1) * frame];
        for c in 0..out_channels {
            let v = if c < channels {
                let s = &at[c * width..(c + 1) * width];
                match encoding {
                    Encoding::L24 => {
                        let v = i32::from_be_bytes([s[0], s[1], s[2], 0]) >> 8;
                        v as f32 / 8_388_608.0
                    }
                    Encoding::L16 => i16::from_be_bytes([s[0], s[1]]) as f32 / 32_768.0,
                }
            } else {
                0.0
            };
            out.push(v);
        }
    }
    frames
}

/// One L24 packet, payload type 96: `samples` interleaved, `channels` per
/// frame.
pub fn packet(
    sequence: u16,
    timestamp: u32,
    ssrc: u32,
    channels: usize,
    samples: &[f32],
    out: &mut Vec<u8>,
) {
    out.clear();
    out.reserve(12 + samples.len() * 3);
    out.extend_from_slice(&[0x80, 96]);
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(&timestamp.to_be_bytes());
    out.extend_from_slice(&ssrc.to_be_bytes());
    debug_assert_eq!(samples.len() % channels.max(1), 0);
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
        out.extend_from_slice(&v.to_be_bytes()[1..4]);
    }
}

/// The RTP sample index of PTP time `ptp_ns`, as `mediaclk:direct=0`
/// defines it: samples since the PTP epoch (the timestamp is it modulo 2³²).
pub fn sample_index(ptp_ns: i64) -> i64 {
    (i128::from(ptp_ns) * i128::from(RATE) / 1_000_000_000) as i64
}

/// The PTP time of sample `index`.
pub fn sample_time(index: i64) -> i64 {
    (i128::from(index) * 1_000_000_000 / i128::from(RATE)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_read_back() {
        let samples = [1.0f32, -1.0, 0.5, 0.0];
        let mut p = vec![];
        packet(7, 5, 0xdead_beef, 2, &samples, &mut p);
        assert_eq!(p.len(), 12 + 4 * 3);
        assert_eq!(&p[12..18], &[0x7f, 0xff, 0xff, 0x80, 0x00, 0x01]);
        let (h, payload) = parse(&p).unwrap();
        assert_eq!(
            (h.payload_type, h.sequence, h.timestamp, h.ssrc),
            (96, 7, 5, 0xdead_beef)
        );
        let mut out = vec![];
        // Three channels wanted from two: the third is silence.
        assert_eq!(decode(payload, Encoding::L24, 2, 3, &mut out), 2);
        assert!((out[0] - 1.0).abs() < 1e-6 && (out[1] + 1.0).abs() < 1e-6 && out[2] == 0.0);
        assert!((out[3] - 0.5).abs() < 1e-6 && out[4] == 0.0);
        // One wanted from two.
        assert_eq!(decode(payload, Encoding::L24, 2, 1, &mut out), 2);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn skips_csrcs_extensions_and_padding() {
        let mut p = vec![0x80 | 0x20 | 0x10 | 1, 97, 0, 1, 0, 0, 0, 9, 1, 2, 3, 4];
        p.extend_from_slice(&[9, 9, 9, 9]); // CSRC
        p.extend_from_slice(&[0xbe, 0xde, 0, 1, 7, 7, 7, 7]); // extension, one word
        p.extend_from_slice(&[0x40, 0x00]); // L16 0.5
        p.extend_from_slice(&[0, 0, 3]); // padding
        let (h, payload) = parse(&p).unwrap();
        assert_eq!(h.payload_type, 97);
        let mut out = vec![];
        assert_eq!(decode(payload, Encoding::L16, 1, 1, &mut out), 1);
        assert_eq!(out, vec![0.5]);
        assert_eq!(parse(&[0x40; 12]), None);
    }

    #[test]
    fn timestamps_count_samples_since_the_ptp_epoch() {
        assert_eq!(sample_index(150_000_000_000), 7_200_000);
        assert_eq!(sample_time(7_200_048), 150_001_000_000);
    }
}
