//! AES67 inputs and outputs as *channels*: what `AES67_CHANNELS_JSON` seeds
//! and the channel API (`/api/v1/channels`) adds, changes and removes at run
//! time without touching the others (the livemixer orchestrator's pooled
//! model).
//!
//! A channel body:
//!
//! ```json
//! {"id": "desk", "label": "Desk", "direction": "input", "enabled": true,
//!  "aes67": {"source": "239.69.146.70:5004"}}
//! {"id": "desk", "label": "Desk", "direction": "input",
//!  "aes67": {"source": "DLIVE : 128", "channels": 2}}
//! {"id": "desk", "direction": "input", "aes67": {"sdp": "v=0\r\n..."}}
//! {"id": "pgm", "label": "PGM", "direction": "output", "enabled": true,
//!  "aes67": {"name": "LIVEMIXER PGM", "channels": 2, "address": "239.69.10.1"}}
//! ```
//!
//! - An input's `source` is a stream's address (`group[:port]`, port 5004
//!   when left out: stable, what a pick from the list stores) or its name as
//!   SAP announces it; `sdp` is a description pasted by hand, for a network
//!   where SAP does not reach the gateway, and wins over `source`.
//!   `channels` is the MXL flow's channel count (default: the stream's).
//! - An output's `name` is what SAP announces (Dante Controller lists it;
//!   default: the label), `channels` 1–8 (default 2), `address` its
//!   multicast group (default: one of 239.69.x.y, stable for the output).
//!
//! The fields may also be given at the top level. Unknown fields are ignored
//! (the orchestrator sends its own).

use std::net::Ipv4Addr;

use serde::Serialize;
use serde_json::{json, Value};

use crate::aes67::sdp::MAX_CHANNELS;
use crate::aes67::{FLOW_PORT, MAX_OUT_CHANNELS};

/// Most inputs and outputs per container (each).
pub const MAX_PER_DIRECTION: usize = 32;

/// An output's channels when the body gives none.
pub const DEFAULT_OUT_CHANNELS: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Input,
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelSpec {
    pub id: String,
    /// NMOS label base: senders/receivers are `<label> Audio`
    pub label: String,
    pub direction: Direction,
    pub enabled: bool,
    /// Input: the stream's address or name; empty = none (silence)
    pub source: String,
    /// Input: a pasted SDP (wins over `source`)
    pub sdp: String,
    /// Input: the flow's channels (`None`: the stream's). Output: 1–8.
    pub channels: Option<u32>,
    /// Output: the name SAP announces
    pub name: String,
    /// Output: the multicast group (`None`: one of its own)
    pub address: Option<Ipv4Addr>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get("aes67")
        .and_then(|n| n.get(key))
        .or_else(|| v.get(key))
        .filter(|x| !x.is_null())
}

fn text(v: &Value, key: &str) -> String {
    field(v, key)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// `239.69.1.2:5004` or `239.69.1.2` (port 5004).
pub fn parse_address(s: &str) -> Option<(Ipv4Addr, u16)> {
    let s = s.trim();
    if let Some((a, p)) = s.rsplit_once(':') {
        let a: Ipv4Addr = a.parse().ok()?;
        let p: u16 = p.parse().ok().filter(|p| *p != 0)?;
        return Some((a, p));
    }
    s.parse().ok().map(|a| (a, FLOW_PORT))
}

impl ChannelSpec {
    /// From a channel body. `id_hint` is the id from the URL (PUT), which
    /// wins over a missing `id` and must match a given one.
    pub fn from_json(v: &Value, id_hint: Option<&str>) -> Result<ChannelSpec, String> {
        if !v.is_object() {
            return Err("a channel is a JSON object".into());
        }
        let id = match (v.get("id").and_then(Value::as_str), id_hint) {
            (Some(a), Some(b)) if a != b => {
                return Err(format!("id {a:?} does not match the URL ({b:?})"))
            }
            (Some(a), _) => a.to_string(),
            (None, Some(b)) => b.to_string(),
            (None, None) => return Err("id is required".into()),
        };
        if !valid_id(&id) {
            return Err(format!("id {id:?}: 1-64 letters, digits, `-`, `_` or `.`"));
        }
        let direction = match v.get("direction").and_then(Value::as_str) {
            Some("input") | Some("in") => Direction::Input,
            Some("output") | Some("out") => Direction::Output,
            Some(d) => return Err(format!("direction {d:?}: input or output")),
            None => return Err("direction is required (input or output)".into()),
        };
        let label = v
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
        let enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let channels = match field(v, "channels") {
            None => None,
            Some(c) => Some(
                c.as_u64()
                    .or_else(|| c.as_str().and_then(|s| s.trim().parse().ok()))
                    .filter(|c| *c >= 1)
                    .ok_or("aes67.channels: a number from 1")? as u32,
            ),
        };
        let mut spec = ChannelSpec {
            id,
            label,
            direction,
            enabled,
            source: String::new(),
            sdp: String::new(),
            channels,
            name: String::new(),
            address: None,
        };
        match direction {
            Direction::Input => {
                spec.source = text(v, "source");
                spec.sdp = text(v, "sdp");
                if let Some(c) = channels {
                    if c > MAX_CHANNELS {
                        return Err(format!("aes67.channels: at most {MAX_CHANNELS}"));
                    }
                }
                if !spec.sdp.is_empty() {
                    crate::engine::pasted(&spec.sdp).map_err(|e| format!("aes67.sdp: {e}"))?;
                }
                if let Some((a, _)) = parse_address(&spec.source) {
                    if !a.is_multicast() {
                        return Err(format!(
                            "aes67.source {a}: not a multicast group; only multicast streams are received"
                        ));
                    }
                }
            }
            Direction::Output => {
                let name = text(v, "name");
                spec.name = if name.is_empty() {
                    spec.label.clone()
                } else {
                    name
                };
                if spec.name.chars().any(char::is_control) || spec.name.chars().count() > 64 {
                    return Err("aes67.name: up to 64 characters, one line".into());
                }
                let c = channels.unwrap_or(DEFAULT_OUT_CHANNELS);
                if c > MAX_OUT_CHANNELS {
                    return Err(format!(
                        "aes67.channels: at most {MAX_OUT_CHANNELS} per output (AES67's limit for 1 ms packets)"
                    ));
                }
                spec.channels = Some(c);
                let address = text(v, "address");
                if !address.is_empty() {
                    let a: Ipv4Addr = address.parse().map_err(|_| {
                        format!("aes67.address {address:?}: an IPv4 multicast group")
                    })?;
                    if !a.is_multicast() {
                        return Err(format!(
                            "aes67.address {a}: a multicast group (239.69.x.y as Dante uses)"
                        ));
                    }
                    spec.address = Some(a);
                }
            }
        }
        Ok(spec)
    }

    /// The NMOS / MXL flow key base: `in-<id>`, `out-<id>`.
    pub fn key(&self) -> String {
        match self.direction {
            Direction::Input => format!("in-{}", self.id),
            Direction::Output => format!("out-{}", self.id),
        }
    }

    pub fn to_json(&self) -> Value {
        let aes67 = match self.direction {
            Direction::Input => {
                let mut o = json!({"source": self.source});
                if !self.sdp.is_empty() {
                    o["sdp"] = json!(self.sdp);
                }
                if let Some(c) = self.channels {
                    o["channels"] = json!(c);
                }
                o
            }
            Direction::Output => {
                let mut o = json!({"name": self.name, "channels": self.channels});
                if let Some(a) = self.address {
                    o["address"] = json!(a.to_string());
                }
                o
            }
        };
        json!({
            "id": self.id,
            "label": self.label,
            "direction": self.direction,
            "enabled": self.enabled,
            "aes67": aes67,
        })
    }
}

/// Checks a whole channel list: unique ids, unique output names and
/// addresses, at most [`MAX_PER_DIRECTION`] each way.
pub fn check_list(list: &[ChannelSpec]) -> Result<(), String> {
    for (i, a) in list.iter().enumerate() {
        if list[..i].iter().any(|b| b.id == a.id) {
            return Err(format!("channel id {:?} is used twice", a.id));
        }
        if a.direction != Direction::Output {
            continue;
        }
        for b in list[..i]
            .iter()
            .filter(|b| b.direction == Direction::Output)
        {
            if b.name == a.name {
                return Err(format!("AES67 output name {:?} is used twice", a.name));
            }
            if a.address.is_some() && b.address == a.address {
                return Err(format!(
                    "AES67 output address {} is used twice",
                    a.address.unwrap_or(Ipv4Addr::UNSPECIFIED)
                ));
            }
        }
    }
    for d in [Direction::Input, Direction::Output] {
        if list.iter().filter(|c| c.direction == d).count() > MAX_PER_DIRECTION {
            return Err(format!(
                "more than {MAX_PER_DIRECTION} {}s",
                if d == Direction::Input {
                    "input"
                } else {
                    "output"
                }
            ));
        }
    }
    Ok(())
}

/// Parses `AES67_CHANNELS_JSON` (an array of channel bodies, or
/// `{"channels": [...]}`).
pub fn parse_list(s: &str) -> Result<Vec<ChannelSpec>, String> {
    let v: Value = serde_json::from_str(s).map_err(|e| format!("not JSON: {e}"))?;
    let arr = v
        .as_array()
        .or_else(|| v.get("channels").and_then(Value::as_array))
        .ok_or("an array of channels")?;
    let list = arr
        .iter()
        .map(|c| ChannelSpec::from_json(c, None))
        .collect::<Result<Vec<_>, _>>()?;
    check_list(&list)?;
    Ok(list)
}

/// What is saved in `AES67_STATE_DIR/channels.json`: the channel list as the
/// API left it, and the `AES67_CHANNELS_JSON` it started from. At start the
/// saved list is used when the environment still holds that same seed (a
/// restart: the API's later changes win); a new seed (the container was
/// re-created with a newer list) wins over the saved list.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    pub seed: String,
    pub channels: Vec<Value>,
}

/// The channels to start with: the saved ones when `saved.seed == seed`.
pub fn initial(seed: &str, env: Vec<ChannelSpec>, saved: Option<Saved>) -> Vec<ChannelSpec> {
    match saved {
        Some(s) if s.seed == seed => {
            let list: Result<Vec<_>, _> = s
                .channels
                .iter()
                .map(|c| ChannelSpec::from_json(c, None))
                .collect();
            match list {
                Ok(l) if check_list(&l).is_ok() => l,
                _ => env,
            }
        }
        _ => env,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bodies() {
        let c = ChannelSpec::from_json(
            &json!({"id": "desk", "label": "Desk", "direction": "input", "enabled": true,
                    "aes67": {"source": " 239.69.1.2:5004 "}, "extra": 1}),
            None,
        )
        .unwrap();
        assert_eq!(
            (c.source.as_str(), c.key().as_str(), c.channels),
            ("239.69.1.2:5004", "in-desk", None)
        );
        assert_eq!(ChannelSpec::from_json(&c.to_json(), None).unwrap(), c);
        let o = ChannelSpec::from_json(&json!({"id": "pgm", "direction": "output"}), None).unwrap();
        assert_eq!(
            (o.name.as_str(), o.channels, o.address),
            ("pgm", Some(2), None)
        );
        let o = ChannelSpec::from_json(
            &json!({"direction": "output", "aes67": {"name": "PGM", "channels": "8", "address": "239.69.10.1"}}),
            Some("pgm"),
        )
        .unwrap();
        assert_eq!((o.name.as_str(), o.channels), ("PGM", Some(8)));
        assert_eq!(o.address, Some(Ipv4Addr::new(239, 69, 10, 1)));
        assert_eq!(ChannelSpec::from_json(&o.to_json(), None).unwrap(), o);
        // null fields (the orchestrator's empty settings) are absent.
        let o = ChannelSpec::from_json(
            &json!({"id": "x", "direction": "output", "aes67": {"name": null, "address": null, "channels": null}}),
            None,
        )
        .unwrap();
        assert_eq!((o.name.as_str(), o.channels), ("x", Some(2)));
    }

    #[test]
    fn refuses_bad_bodies() {
        let e = |v: Value| ChannelSpec::from_json(&v, None).unwrap_err();
        assert!(e(json!({"direction": "input"})).contains("id"));
        assert!(e(json!({"id": "a b", "direction": "input"})).contains("letters"));
        assert!(e(json!({"id": "a"})).contains("direction"));
        assert!(
            e(json!({"id": "a", "direction": "output", "aes67": {"channels": 9}}))
                .contains("at most 8")
        );
        assert!(
            e(json!({"id": "a", "direction": "output", "aes67": {"channels": 0}}))
                .contains("from 1")
        );
        assert!(
            e(json!({"id": "a", "direction": "output", "aes67": {"address": "10.0.0.1"}}))
                .contains("multicast")
        );
        assert!(
            e(json!({"id": "a", "direction": "input", "aes67": {"source": "10.0.0.1:5004"}}))
                .contains("multicast")
        );
        assert!(
            e(json!({"id": "a", "direction": "input", "aes67": {"sdp": "hello"}})).contains("sdp")
        );
    }

    #[test]
    fn addresses() {
        assert_eq!(
            parse_address("239.69.1.2"),
            Some((Ipv4Addr::new(239, 69, 1, 2), 5004))
        );
        assert_eq!(
            parse_address("239.69.1.2:5006"),
            Some((Ipv4Addr::new(239, 69, 1, 2), 5006))
        );
        assert_eq!(parse_address("DLIVE : 128"), None);
        assert_eq!(parse_address("Desk"), None);
    }

    #[test]
    fn lists() {
        assert!(parse_list("[]").unwrap().is_empty());
        let l = parse_list(r#"{"channels": [{"id": "a", "direction": "input"}, {"id": "b", "direction": "output"}]}"#).unwrap();
        assert_eq!(l.len(), 2);
        assert!(parse_list(
            r#"[{"id": "a", "direction": "input"}, {"id": "a", "direction": "output"}]"#
        )
        .unwrap_err()
        .contains("twice"));
        assert!(parse_list(r#"[{"id": "a", "direction": "output", "name": "X"}, {"id": "b", "direction": "output", "name": "X"}]"#)
            .unwrap_err()
            .contains("name"));
        assert!(parse_list(r#"[{"id": "a", "direction": "output", "address": "239.69.0.1"}, {"id": "b", "direction": "output", "address": "239.69.0.1"}]"#)
            .unwrap_err()
            .contains("address"));
    }

    #[test]
    fn saved_list_only_for_the_same_seed() {
        let env = parse_list(r#"[{"id": "a", "direction": "input"}]"#).unwrap();
        let later = ChannelSpec::from_json(
            &json!({"id": "a", "direction": "input", "source": "239.69.0.9"}),
            None,
        )
        .unwrap();
        let saved = Saved {
            seed: "S1".into(),
            channels: vec![later.to_json()],
        };
        assert_eq!(initial("S1", env.clone(), Some(saved.clone())), vec![later]);
        assert_eq!(initial("S2", env.clone(), Some(saved)), env);
    }
}
