//! MXL flow definitions (NMOS IS-04 flow JSON) of the inputs' flows.

use serde_json::{json, Value};
use uuid::Uuid;

/// The grouphint tag value of a flow of this instance.
pub fn grouphint(group: &str, role: &str) -> Value {
    json!({ "urn:x-nmos:tag:grouphint/v1.0": [format!("{group}:{role}")] })
}

/// A float32 48 kHz audio flow definition.
pub fn audio(id: Uuid, label: &str, description: &str, group: &str, channels: usize) -> String {
    json!({
        "id": id.to_string(),
        "description": description,
        "tags": grouphint(group, "Audio"),
        "format": "urn:x-nmos:format:audio",
        "label": label,
        "parents": [],
        "media_type": "audio/float32",
        "sample_rate": {"numerator": 48000, "denominator": 1},
        "channel_count": channels,
        "bit_depth": 32,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn audio_defs() {
        let v: serde_json::Value =
            serde_json::from_str(&super::audio(uuid::Uuid::nil(), "a", "", "G", 8)).unwrap();
        assert_eq!(v["channel_count"], 8);
        assert_eq!(v["tags"]["urn:x-nmos:tag:grouphint/v1.0"][0], "G:Audio");
    }
}
