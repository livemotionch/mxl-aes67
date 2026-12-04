//! SAP (RFC 2974) packets: how Dante, the Sonifex panel and most AES67 gear
//! announce their multicast streams, on `239.255.255.255:9875`.
//!
//! SAP is unauthenticated: anyone on the network can announce, or delete
//! another's announcement. What it says only adds or removes a choice in the
//! list of sources; a line bound to a stream keeps the address it was bound
//! to (see [`super::source_id`]).

use std::net::Ipv4Addr;

/// The group AES67 devices announce on.
pub const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 255);
pub const PORT: u16 = 9875;

/// How often the gateway announces each of its flows.
pub const INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a stream stays listed without being announced again. RFC 2974
/// says an hour; Dante announces about every 30 seconds, so ten minutes
/// drops a vanished device in reasonable time without losing a slow one.
pub const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

const MIME: &str = "application/sdp";

/// One packet's meaning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub deletion: bool,
    pub hash: u16,
    pub source: std::net::IpAddr,
    /// The SDP it carries; a deletion may carry only the `o=` line.
    pub sdp: String,
}

/// Read one SAP packet. `None` for anything else, a compressed or
/// encrypted packet, or another payload type.
pub fn parse(bytes: &[u8]) -> Option<Packet> {
    let first = *bytes.first()?;
    if first >> 5 != 1 {
        return None;
    }
    let ipv6 = first & 0x10 != 0;
    let deletion = first & 0x04 != 0;
    let encrypted = first & 0x02 != 0;
    let compressed = first & 0x01 != 0;
    if encrypted || compressed {
        return None;
    }
    let auth_len = usize::from(*bytes.get(1)?) * 4;
    let hash = u16::from_be_bytes([*bytes.get(2)?, *bytes.get(3)?]);
    let (source, mut at) = if ipv6 {
        let octets: [u8; 16] = bytes.get(4..20)?.try_into().ok()?;
        (std::net::IpAddr::from(octets), 20)
    } else {
        let octets: [u8; 4] = bytes.get(4..8)?.try_into().ok()?;
        (std::net::IpAddr::from(octets), 8)
    };
    at += auth_len;
    let mut payload = bytes.get(at..)?;
    // The payload type is optional: present unless the SDP follows directly.
    if !payload.starts_with(b"v=0") {
        let end = payload.iter().position(|b| *b == 0)?;
        if &payload[..end] != MIME.as_bytes() {
            return None;
        }
        payload = &payload[end + 1..];
    }
    let sdp = std::str::from_utf8(payload).ok()?.trim_end_matches('\0');
    Some(Packet {
        deletion,
        hash,
        source,
        sdp: sdp.to_string(),
    })
}

/// An announcement (or with `deletion`, its withdrawal) of `sdp` from
/// `source`.
pub fn build(source: Ipv4Addr, sdp: &str, deletion: bool) -> Vec<u8> {
    let mut packet = Vec::with_capacity(8 + MIME.len() + 1 + sdp.len());
    packet.push(0x20 | if deletion { 0x04 } else { 0 });
    packet.push(0);
    packet.extend_from_slice(&hash(sdp).to_be_bytes());
    packet.extend_from_slice(&source.octets());
    packet.extend_from_slice(MIME.as_bytes());
    packet.push(0);
    packet.extend_from_slice(sdp.as_bytes());
    packet
}

/// The message id hash: changes when the description does, as RFC 2974
/// asks, and never 0.
fn hash(sdp: &str) -> u16 {
    let mut h: u32 = 0x811c_9dc5;
    for b in sdp.bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    let h = (h ^ (h >> 16)) as u16;
    if h == 0 {
        1
    } else {
        h
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_an_announcement_and_a_deletion() {
        let sdp = "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=x\r\n";
        let packet = build(Ipv4Addr::new(10, 0, 0, 2), sdp, false);
        let read = parse(&packet).unwrap();
        assert!(!read.deletion);
        assert_eq!(read.source, std::net::IpAddr::from([10, 0, 0, 2]));
        assert_eq!(read.sdp, sdp);
        assert!(
            parse(&build(Ipv4Addr::new(10, 0, 0, 2), sdp, true))
                .unwrap()
                .deletion
        );
    }

    /// Dante sends the payload type; some devices leave it out, and some
    /// carry authentication data, which is skipped unread.
    #[test]
    fn reads_what_other_devices_send() {
        let mut bare = vec![0x20, 0, 0x12, 0x34, 192, 168, 178, 116];
        bare.extend_from_slice(b"v=0\r\ns=a\r\n");
        assert_eq!(parse(&bare).unwrap().sdp, "v=0\r\ns=a\r\n");

        let mut authed = vec![0x20, 1, 0x12, 0x34, 192, 168, 178, 116, 9, 9, 9, 9];
        authed.extend_from_slice(b"application/sdp\0v=0\r\n");
        assert_eq!(parse(&authed).unwrap().sdp, "v=0\r\n");

        let mut other = vec![0x20, 0, 0x12, 0x34, 192, 168, 178, 116];
        other.extend_from_slice(b"text/plain\0hello");
        assert_eq!(parse(&other), None);
        // Compressed, or SAP version 0.
        assert_eq!(parse(&[0x21, 0, 0, 0, 1, 2, 3, 4]), None);
        assert_eq!(parse(&[0x00, 0, 0, 0, 1, 2, 3, 4]), None);
        assert_eq!(parse(&[0x20, 0]), None);
    }
}
