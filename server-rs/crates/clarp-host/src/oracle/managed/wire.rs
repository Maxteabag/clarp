//! Narrow translation between the phone and the gateway. Do not forward
//! arbitrary clientContent, model configuration, context, or function calls.

use clarp_kernel::oracle::gemini::Effect;
use clarp_kernel::python::{b64decode, b64encode};
use serde_json::{Value, json};
use std::f64::consts::PI;
use std::sync::LazyLock;

const TAPS: usize = 31;

// Two fractional-delay low-pass filters. The output clock advances 1.5 input
// samples per tick. Keep the delay line and phase across phone packet boundaries.
static FILTERS: LazyLock<[[f64; TAPS]; 2]> = LazyLock::new(|| {
    std::array::from_fn(|phase| {
        let mut taps: [f64; TAPS] = std::array::from_fn(|i| {
            let x = i as f64 - 15.0 + phase as f64 / 2.0;
            let window = 0.5 - 0.5 * (2.0 * PI * i as f64 / (TAPS - 1) as f64).cos();
            // 7 kHz cutoff, below the 8 kHz Nyquist limit.
            let width = 7.0 / 12.0;
            window
                * if x == 0.0 {
                    width
                } else {
                    (PI * width * x).sin() / (PI * x)
                }
        });
        let gain = taps.iter().sum::<f64>();
        for tap in &mut taps {
            *tap /= gain;
        }
        taps
    })
});

#[derive(Default)]
pub(in crate::oracle) struct Input {
    samples: [f64; TAPS],
    phase: usize,
    pending_text: Option<String>,
}

impl Input {
    pub(in crate::oracle) fn setup(effects: &[Effect]) -> Result<Value, ()> {
        let [Effect::Send(frame)] = effects else {
            return Err(());
        };
        let words = frame["setup"]["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .ok_or(())?;
        let words = &words[..words.floor_char_boundary(32_768)];
        Ok(json!({"setup":{"podOracle":{"version":1,"instructions":words}}}))
    }

    fn convert(&mut self, data: &str) -> Result<Option<String>, ()> {
        let bytes = b64decode(data).ok_or(())?;
        if bytes.is_empty() || !bytes.len().is_multiple_of(2) {
            return Err(());
        }
        let mut pcm = Vec::with_capacity(bytes.len());
        for pair in bytes.chunks_exact(2) {
            self.samples.rotate_right(1);
            self.samples[0] = f64::from(i16::from_le_bytes([pair[0], pair[1]]));
            self.phase = (self.phase + 1) % 3;
            if self.phase == 1 {
                continue;
            }
            let filter = &FILTERS[usize::from(self.phase == 0)];
            let value: f64 = self.samples.iter().zip(filter).map(|(s, c)| s * c).sum();
            pcm.extend_from_slice(&(value.round() as i16).to_le_bytes());
        }
        Ok((!pcm.is_empty()).then(|| b64encode(&pcm)))
    }

    pub(in crate::oracle) fn send(&mut self, event: &Value, now: f64) -> Result<Vec<Effect>, ()> {
        let message = match event["type"].as_str() {
            Some("session.input_audio.append") => {
                self.pending_text = None;
                let Some(data) = self.convert(event["audio"].as_str().ok_or(())?)? else {
                    return Ok(Vec::new());
                };
                json!({"realtimeInput":{"audio":{"mimeType":"audio/pcm;rate=16000","data":data}}})
            }
            Some("session.input_text.append") => {
                let text = event["text"].as_str().ok_or(())?;
                let send = Effect::Send(json!({"realtimeInput":{"text":text}}));
                // Input audio transcription does not cover typed turns. Record the user's
                // own words before a direct-contact request can be routed.
                self.pending_text = Some(text.to_owned());
                let ms = (now * 1000.) as i64;
                return Ok(vec![
                    send,
                    Effect::Event(json!({
                        "type":"session.input_transcript.delta","delta":text,
                        "event_id":crate::ids::hex(16),"start_ms":ms,"end_ms":ms
                    })),
                ]);
            }
            Some("session.input_audio.end") => {
                self.samples.fill(0.);
                self.phase = 0;
                json!({"realtimeInput":{"audioStreamEnd":true}})
            }
            // Provider context injection is not part of the centralized protocol.
            _ => return Ok(Vec::new()),
        };
        Ok(vec![Effect::Send(message)])
    }

    pub(in crate::oracle) fn phone(raw: &str) -> Option<Value> {
        let event: Value = serde_json::from_str(raw).ok()?;
        match event["type"].as_str()? {
            "session.input_text.append" => {
                let text = event["text"].as_str()?;
                (!text.trim().is_empty() && text.len() <= 16_384)
                    .then(|| json!({"type":"session.input_text.append","text":text}))
            }
            "session.input_audio.end" => Some(json!({"type":"session.input_audio.end"})),
            _ => None,
        }
    }

    pub(in crate::oracle) fn prepare_reply(&mut self, event: &mut Value) -> Result<(), ()> {
        if !self.valid_reply(event) {
            return Err(());
        }
        let Some(content) = event
            .get_mut("serverContent")
            .and_then(Value::as_object_mut)
        else {
            return Ok(());
        };
        if let Some(text) = content
            .get("inputTranscription")
            .and_then(|t| t["text"].as_str())
            && self.pending_text.take().as_deref() == Some(text)
        {
            content.remove("inputTranscription");
        }
        if content.get("turnComplete") == Some(&Value::Bool(true)) {
            self.pending_text = None;
        }
        if !content.contains_key("outputTranscription")
            && let Some(parts) = content
                .get("modelTurn")
                .and_then(|turn| turn["parts"].as_array())
        {
            let words: String = parts
                .iter()
                .filter(|p| p["thought"] != true)
                .filter_map(|p| p["text"].as_str())
                .collect();
            if !words.is_empty() {
                content.insert("outputTranscription".into(), json!({"text":words}));
            }
        }
        Ok(())
    }

    fn valid_reply(&self, event: &Value) -> bool {
        if let Some(tool) = event.get("toolCall") {
            let Some(calls) = tool["functionCalls"].as_array() else {
                return false;
            };
            if calls.is_empty()
                || calls.iter().any(|call| {
                    call["name"] != "delegate_to_agent"
                        || !call["id"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty() && id.len() <= 256)
                        || !call["args"]["request"]
                            .as_str()
                            .is_some_and(|s| !s.trim().is_empty())
                })
            {
                return false;
            }
        }
        if ["error", "setupComplete", "goAway"]
            .iter()
            .any(|key| event.get(key).is_some())
        {
            return false;
        }
        let parts = &event["serverContent"]["modelTurn"]["parts"];
        parts.as_array().is_none_or(|parts| {
            parts.iter().all(|part| {
                let Some(audio) = part.get("inlineData") else {
                    return true;
                };
                audio["mimeType"] == "audio/pcm;rate=24000"
                    && audio["data"]
                        .as_str()
                        .and_then(b64decode)
                        .is_some_and(|bytes| !bytes.is_empty() && bytes.len().is_multiple_of(2))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oracle_profile_limits_utf8_and_forwards_only_instructions() {
        for (prefix, expected) in [(32_764, 32_768), (32_765, 32_765), (32_768, 32_768)] {
            let words = format!("{}🌍tail", "a".repeat(prefix));
            let effect = Effect::Send(json!({"setup":{
                "model":"not-forwarded",
                "generationConfig":{"voice":"not-forwarded"},
                "tools":[{"functionDeclarations":[]}],
                "systemInstruction":{"parts":[{"text":words},{"text":"not-forwarded"}]}
            }}));
            assert_eq!(
                Input::setup(&[effect]),
                Ok(json!({"setup":{"podOracle":{
                    "version":1,"instructions":&words[..expected]
                }}}))
            );
        }
        assert!(Input::setup(&[Effect::Send(json!({"setup":{}}))]).is_err());
    }
}
