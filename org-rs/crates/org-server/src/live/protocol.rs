use serde_json::{json, Value};

pub(super) fn setup(frame: &Value) -> bool {
    frame
        .as_object()
        .is_some_and(|o| o.len() == 1 && frame["setup"].is_object())
}

// Re-serialize validated JSON. This keeps duplicate keys, setup aliases,
// tools, external file references and unpriced modalities off the paid socket.
pub(super) fn input(frame: &Value) -> Option<Value> {
    let message = frame.as_object()?;
    if message.len() != 1 {
        return None;
    }
    let (name, body) = message.iter().next()?;
    let fields = body.as_object()?;
    if fields.is_empty() {
        return None;
    }
    match name.as_str() {
        "realtimeInput" | "realtime_input" => {
            for (key, value) in fields {
                match key.as_str() {
                    "audio" if audio(value) => (),
                    "mediaChunks" | "media_chunks"
                        if value.as_array().is_some_and(|chunks| {
                            !chunks.is_empty() && chunks.iter().all(audio)
                        }) =>
                    {
                        ()
                    }
                    "audioStreamEnd" | "audio_stream_end" if value.is_boolean() => (),
                    "text" if value.is_string() => (),
                    _ => return None,
                }
            }
            Some(json!({"realtimeInput": body}))
        }
        "clientContent" | "client_content" => {
            for (key, value) in fields {
                match key.as_str() {
                    "turnComplete" | "turn_complete" if value.is_boolean() => (),
                    "turns" if value.as_array()?.iter().all(user_text) => (),
                    _ => return None,
                }
            }
            Some(json!({"clientContent": body}))
        }
        _ => None,
    }
}

fn audio(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        o.len() == 2
            && value["data"].is_string()
            && o.get("mimeType")
                .or_else(|| o.get("mime_type"))
                .and_then(Value::as_str)
                .is_some_and(|s| matches!(s, "audio/pcm;rate=16000" | "audio/pcm"))
    })
}

fn user_text(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        o.len() == 2
            && value["role"] == "user"
            && value["parts"].as_array().is_some_and(|parts| {
                parts.iter().all(|part| {
                    part.as_object()
                        .is_some_and(|p| p.len() == 1 && part["text"].is_string())
                })
            })
    })
}
