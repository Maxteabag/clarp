//! A call can carry raw 16-bit samples on the phone leg. The provider leg,
//! phone command allowlist, limits and conversation state machine stay the same.
use super::{Heard, Told, phone, python};
use axum::http::HeaderMap;
use serde_json::Value;

pub(super) const READY: &str = r#"{"type":"oracle_v2.transport","audio":"pcm16-v1"}"#;
const MAX: usize = phone::SOUND_SIGNS / 4 * 3;

pub(super) fn requested(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all("x-pod-audio").iter();
    values.next().is_some_and(|v| v == "pcm16-v1") && values.next().is_none()
}

fn valid(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= MAX && bytes.len().is_multiple_of(2)
}

pub(super) fn incoming(frame: Heard, enabled: bool) -> Option<String> {
    match frame {
        Heard::Text(text) => Some(text),
        Heard::Bytes(bytes) if enabled && valid(&bytes) => {
            let data = python::b64encode(&bytes);
            Some(format!(
                r#"{{"type":"session.input_audio.append","audio":"{data}"}}"#
            ))
        }
        Heard::Bytes(_) => None,
    }
}

pub(super) fn outgoing(event: &Value, enabled: bool) -> Told {
    // Extra metadata, such as an item id or timing, must never be stripped.
    if enabled
        && event.as_object().is_some_and(|obj| obj.len() == 2)
        && event["type"] == "session.output_audio.delta"
        && let Some(data) = event["delta"].as_str()
        && data.len() <= phone::SOUND_SIGNS
        && let Some(bytes) = python::b64decode(data)
        && valid(&bytes)
        && python::b64encode(&bytes) == data
    {
        return Told::Bytes(bytes);
    }
    Told::Text(python::dumps_ascii(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_samples_take_only_the_existing_audio_path() {
        let samples = [0, 128, 121, 0, 255, 127].repeat(800);
        let input = Heard::Bytes(samples.clone());
        assert_eq!(incoming(input.clone(), false), None);
        assert_eq!(
            incoming(input, true).and_then(|s| phone::event(&s)),
            Some(json!({"type":"session.input_audio.append","audio":python::b64encode(&samples)}))
        );
        for n in [0, 1, MAX - 1, MAX + 2] {
            assert!(incoming(Heard::Bytes(vec![0; n]), true).is_none());
        }
        assert!(incoming(Heard::Bytes(vec![0; MAX]), true).is_some());
        assert_eq!(
            incoming(Heard::Text("unchanged".into()), true).as_deref(),
            Some("unchanged")
        );
    }

    #[test]
    fn only_pure_audio_becomes_binary() {
        let mut event = json!({"type":"session.output_audio.delta","delta":"AAE="});
        assert_eq!(outgoing(&event, true), Told::Bytes(vec![0, 1]));
        assert_eq!(
            outgoing(&event, false),
            Told::Text(python::dumps_ascii(&event))
        );
        event["item_id"] = json!("precious");
        assert_eq!(
            outgoing(&event, true),
            Told::Text(python::dumps_ascii(&event))
        );
        let controls = [
            json!({"type":"session.output_audio.delta","delta":"AA=="}),
            json!({"type":"session.output_transcript.delta","delta":"AAE="}),
            json!({"type":"session.output_audio.delta","delta":"no~audio"}),
        ];
        for control in controls {
            assert_eq!(
                outgoing(&control, true),
                Told::Text(python::dumps_ascii(&control))
            );
        }
    }
}
