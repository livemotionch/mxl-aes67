//! The SDP of an AES67 stream: what a SAP announcement or a pasted
//! description says about it, and the description of the gateway's own flows.
//!
//! Only what a receiver needs is read: the multicast address and port, the
//! payload's encoding, rate and channels. A stream the gateway cannot receive
//! is still parsed far enough to be listed with the reason.

use std::net::Ipv4Addr;

/// The sample encodings the gateway receives. Dante's AES67 mode sends L24.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    L16,
    L24,
}

impl Encoding {
    pub fn as_str(self) -> &'static str {
        match self {
            Encoding::L16 => "L16",
            Encoding::L24 => "L24",
        }
    }

    /// Bytes per sample on the wire.
    pub fn bytes(self) -> usize {
        match self {
            Encoding::L16 => 2,
            Encoding::L24 => 3,
        }
    }
}

/// A stream the gateway can receive.
#[derive(Debug, Clone, PartialEq)]
pub struct Stream {
    pub address: Ipv4Addr,
    pub port: u16,
    pub payload_type: u8,
    pub encoding: Encoding,
    pub rate: u32,
    pub channels: u32,
    /// Packet time in milliseconds, when the description says.
    pub ptime: Option<f64>,
}

/// One parsed description.
#[derive(Debug, Clone, PartialEq)]
pub struct Description {
    /// `s=`: what the stream is called, as Dante Controller shows it.
    pub name: String,
    /// `i=`, at session or media level: Dante puts the channel names there.
    pub info: Option<String>,
    /// `o=` without the version: the same for every announcement of one
    /// session, so a deletion or a new version replaces the old one.
    pub origin: String,
    /// The origin's session id.
    pub session_id: String,
    /// The stream, or why the gateway cannot receive it.
    pub stream: Result<Stream, String>,
}

/// The most channels the gateway takes from one stream.
pub const MAX_CHANNELS: u32 = 64;

/// Parse `text`. `Err` when it is not an SDP session description at all.
pub fn parse(text: &str) -> Result<Description, String> {
    let mut name = None;
    let mut session_info = None;
    let mut origin = None;
    let mut session_id = String::new();
    let mut session_connection = None;
    // The media sections: (m= line, i=, c=, attributes).
    let mut media: Vec<Media> = vec![];
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match (key, media.last_mut()) {
            ("o", None) => {
                let fields: Vec<&str> = value.split_whitespace().collect();
                if fields.len() < 6 {
                    return Err("its origin line is malformed".into());
                }
                session_id = fields[1].to_string();
                origin = Some(format!(
                    "{} {} {} {} {}",
                    fields[0], fields[1], fields[3], fields[4], fields[5]
                ));
            }
            ("s", None) => name = Some(value.to_string()),
            ("i", None) => session_info = Some(value.to_string()),
            ("c", None) => session_connection = Some(value.to_string()),
            ("m", _) => media.push(Media {
                line: value.to_string(),
                ..Media::default()
            }),
            ("i", Some(m)) => m.info = Some(value.to_string()),
            ("c", Some(m)) => m.connection = Some(value.to_string()),
            ("a", Some(m)) => m.attributes.push(value.to_string()),
            _ => {}
        }
    }
    let origin = origin.ok_or("it has no origin line")?;
    let name = name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| origin.clone());
    let audio: Vec<&Media> = media
        .iter()
        .filter(|m| m.line.starts_with("audio "))
        .collect();
    let stream = match audio.first() {
        None => Err("it carries no audio".to_string()),
        Some(_) => {
            // The first audio section the gateway can take, else the first
            // one's reason (ST 2022-7 describes the same audio twice).
            let mut first_error = None;
            let mut found = None;
            for m in &audio {
                match m.stream(session_connection.as_deref()) {
                    Ok(stream) => {
                        found = Some(stream);
                        break;
                    }
                    Err(error) => {
                        first_error.get_or_insert(error);
                    }
                }
            }
            found.ok_or_else(|| first_error.unwrap_or_default())
        }
    };
    let info = audio.first().and_then(|m| m.info.clone()).or(session_info);
    Ok(Description {
        name,
        info,
        origin,
        session_id,
        stream,
    })
}

#[derive(Debug, Default)]
struct Media {
    line: String,
    info: Option<String>,
    connection: Option<String>,
    attributes: Vec<String>,
}

impl Media {
    fn attribute<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.attributes.iter().filter_map(move |a| {
            a.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix(':'))
                .map(str::trim)
        })
    }

    fn stream(&self, session_connection: Option<&str>) -> Result<Stream, String> {
        // audio <port>[/<count>] <proto> <fmt> ...
        let fields: Vec<&str> = self.line.split_whitespace().collect();
        if fields.len() < 4 {
            return Err("its media line is malformed".into());
        }
        let port: u16 = fields[1]
            .split('/')
            .next()
            .and_then(|p| p.parse().ok())
            .filter(|p| *p != 0)
            .ok_or("its port is not a number")?;
        if fields[2] != "RTP/AVP" {
            return Err(format!("it uses {}, not RTP", fields[2]));
        }
        let payload_type: u8 = fields[3]
            .parse()
            .map_err(|_| "its payload type is not a number".to_string())?;
        let rtpmap = self
            .attribute("rtpmap")
            .find_map(|value| {
                let (pt, rest) = value.split_once(' ')?;
                (pt.parse::<u8>().ok()? == payload_type).then_some(rest.trim())
            })
            .ok_or("it does not say its encoding")?;
        let mut parts = rtpmap.split('/');
        let encoding = match parts
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase()
            .as_str()
        {
            "L24" => Encoding::L24,
            "L16" => Encoding::L16,
            other => return Err(format!("it is {other}, not L16 or L24 audio")),
        };
        let rate: u32 = parts
            .next()
            .and_then(|r| r.parse().ok())
            .ok_or("it does not say its sample rate")?;
        if !(8_000..=192_000).contains(&rate) {
            return Err(format!("its sample rate, {rate} Hz, is not supported"));
        }
        let channels: u32 = match parts.next() {
            Some(c) => c.parse().map_err(|_| "its channel count is not a number")?,
            None => 1,
        };
        if channels == 0 {
            return Err("it has no channels".into());
        }
        if channels > MAX_CHANNELS {
            return Err(format!(
                "it has {channels} channels, more than the {MAX_CHANNELS} the gateway takes"
            ));
        }
        let connection = self
            .connection
            .as_deref()
            .or(session_connection)
            .ok_or("it has no connection address")?;
        let address = connection_address(connection)?;
        if !address.is_multicast() {
            return Err(format!(
                "it is sent to {address}, not to a multicast group; only multicast streams are received"
            ));
        }
        let ptime = self
            .attribute("ptime")
            .next()
            .and_then(|p| p.parse::<f64>().ok());
        Ok(Stream {
            address,
            port,
            payload_type,
            encoding,
            rate,
            channels,
            ptime,
        })
    }
}

/// The address of `IN IP4 239.69.146.70/32`.
fn connection_address(connection: &str) -> Result<Ipv4Addr, String> {
    let fields: Vec<&str> = connection.split_whitespace().collect();
    match fields.as_slice() {
        ["IN", "IP4", address, ..] => address
            .split('/')
            .next()
            .and_then(|a| a.parse().ok())
            .ok_or_else(|| format!("its address '{address}' is not an IPv4 address")),
        ["IN", "IP6", ..] => Err("it is sent over IPv6, which the gateway does not receive".into()),
        _ => Err("its connection line is malformed".into()),
    }
}

/// What the gateway's own flow says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnFlow<'a> {
    pub name: &'a str,
    pub session_id: u64,
    pub version: u64,
    /// The interface address the flow is sent from.
    pub origin: Ipv4Addr,
    pub address: Ipv4Addr,
    pub port: u16,
    /// Channels, 1 to 8 (AES67's limit for 1 ms packets).
    pub channels: u32,
    /// The grandmaster the flow's timestamps follow, `00-1D-C1-FF-FE-26-96-7C`.
    pub grandmaster: &'a str,
    pub domain: u8,
}

/// The description of one of the gateway's flows: L24 at 48 kHz in 1 ms
/// packets, timestamped from PTP (`mediaclk:direct=0`). The fields Dante
/// Controller reads, in the order the Sonifex panel announces them.
pub fn describe(flow: &OwnFlow) -> String {
    let name = clean(flow.name);
    format!(
        "v=0\r\n\
         o=- {session} {version} IN IP4 {origin}\r\n\
         s={name}\r\n\
         c=IN IP4 {address}/32\r\n\
         t=0 0\r\n\
         a=clock-domain:PTPv2 {domain}\r\n\
         m=audio {port} RTP/AVP 96\r\n\
         i={channels} channels: {name}\r\n\
         c=IN IP4 {address}/32\r\n\
         a=rtpmap:96 L24/48000/{channels}\r\n\
         a=sendonly\r\n\
         a=ptime:1\r\n\
         a=ts-refclk:ptp=IEEE1588-2008:{grandmaster}:{domain}\r\n\
         a=mediaclk:direct=0\r\n",
        session = flow.session_id,
        version = flow.version,
        origin = flow.origin,
        address = flow.address,
        port = flow.port,
        domain = flow.domain,
        grandmaster = flow.grandmaster,
        channels = flow.channels,
    )
}

/// A name that cannot break the description: no line ends, and short
/// enough for Dante Controller's columns.
fn clean(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let name = name.trim();
    if name.is_empty() {
        "lm-mxl-aes67".into()
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the Sonifex AVN-CU2 announced in AES67 mode (2026-11-02), with
    /// the lines the test notes left out.
    const PANEL: &str = "v=0\r\n\
        o=- 1311738121 1311738121 IN IP4 192.168.178.116\r\n\
        s=LM-Sonifex-AVN2-MODERATOR : 31\r\n\
        c=IN IP4 239.69.146.70/32\r\n\
        t=0 0\r\n\
        a=keywds:Dante\r\n\
        m=audio 5004 RTP/AVP 96\r\n\
        i=1 channels: MIC OP 2\r\n\
        a=recvonly\r\n\
        a=rtpmap:96 L24/48000/1\r\n\
        a=ptime:1\r\n\
        a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-26-96-7C:0\r\n\
        a=mediaclk:direct=0\r\n";

    #[test]
    fn reads_a_dante_stream() {
        let description = parse(PANEL).unwrap();
        assert_eq!(description.name, "LM-Sonifex-AVN2-MODERATOR : 31");
        assert_eq!(description.info.as_deref(), Some("1 channels: MIC OP 2"));
        assert_eq!(description.session_id, "1311738121");
        assert_eq!(
            description.stream,
            Ok(Stream {
                address: Ipv4Addr::new(239, 69, 146, 70),
                port: 5004,
                payload_type: 96,
                encoding: Encoding::L24,
                rate: 48_000,
                channels: 1,
                ptime: Some(1.0),
            })
        );
    }

    /// The gateway's own description reads back as what it sends, so a
    /// second gateway receives it.
    #[test]
    fn its_own_flows_read_back() {
        let text = describe(&OwnFlow {
            name: "Studio - Alice\r\nm=video",
            session_id: 42,
            version: 7,
            origin: Ipv4Addr::new(192, 168, 178, 20),
            address: Ipv4Addr::new(239, 69, 12, 34),
            port: 5004,
            channels: 2,
            grandmaster: "00-1D-C1-FF-FE-26-96-7C",
            domain: 0,
        });
        let description = parse(&text).unwrap();
        assert_eq!(description.name, "Studio - Alicem=video");
        assert_eq!(description.origin, "- 42 IN IP4 192.168.178.20");
        let stream = description.stream.unwrap();
        assert_eq!(stream.address, Ipv4Addr::new(239, 69, 12, 34));
        assert_eq!(
            (stream.encoding, stream.rate, stream.channels),
            (Encoding::L24, 48_000, 2)
        );
    }

    /// Streams the gateway cannot receive are listed with why, never opened.
    #[test]
    fn refuses_what_it_cannot_receive() {
        let with = |from: &str, to: &str| parse(&PANEL.replace(from, to)).unwrap().stream;
        let refused = [
            (
                "239.69.146.70/32",
                "192.168.178.116",
                "not to a multicast group",
            ),
            ("L24/48000/1", "L32/48000/1", "not L16 or L24"),
            ("L24/48000/1", "L24/48000/65", "more than the 64"),
            ("L24/48000/1", "L24/1000/1", "not supported"),
            ("RTP/AVP 96", "RTP/SAVP 96", "not RTP"),
            ("c=IN IP4 239.69.146.70/32\r\n", "", "no connection address"),
            ("c=IN IP4 239.69.146.70/32", "c=IN IP6 ff0e::1", "IPv6"),
            (
                "a=rtpmap:96 L24/48000/1",
                "a=rtpmap:97 L24/48000/1",
                "does not say its encoding",
            ),
        ];
        for (from, to, reason) in refused {
            match with(from, to) {
                Err(error) => assert!(error.contains(reason), "{to}: {error}"),
                Ok(stream) => panic!("{to}: accepted {stream:?}"),
            }
        }
        assert!(parse("hello").is_err());
        assert_eq!(
            parse(&PANEL.replace("m=audio", "m=video")).unwrap().stream,
            Err("it carries no audio".into())
        );
    }
}
