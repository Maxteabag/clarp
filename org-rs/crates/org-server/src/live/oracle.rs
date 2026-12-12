//! Optional bounded Oracle context. Region, model, capability and pricing
//! decisions always remain with the proxy.
use super::protocol;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

const DELEGATE: &str = "delegate_to_agent";

#[derive(Default)]
pub(super) struct Oracle {
    enabled: bool,
    pending: HashSet<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    instructions: String,
}

fn bounded(value: &Value, limit: usize) -> Result<&str, ()> {
    value.as_str().filter(|s| s.len() <= limit).ok_or(())
}

impl Oracle {
    pub fn configure(frame: &Value, mut base: Value) -> Result<(Self, Value), ()> {
        let mut session = Self::default();
        if !protocol::setup(frame) {
            return Err(());
        }
        let values = frame["setup"].as_object().ok_or(())?;
        // Legacy clients sometimes supply their own model or tools. As
        // before, discard those fields and build the generic setup here.
        if let Some(profile) = values.get("podOracle") {
            let request = Request::deserialize(profile).map_err(|_| ())?;
            if values.len() != 1 || request.version != 1 || request.instructions.len() > 32_768 {
                return Err(());
            }
            session.enabled = true;
            let setup = &mut base["setup"];
            setup["inputAudioTranscription"] = json!({});
            setup["outputAudioTranscription"] = json!({});
            if !request.instructions.is_empty() {
                setup["systemInstruction"] = json!({"parts":[{"text":request.instructions}]});
            }
            setup["tools"] = json!([{"functionDeclarations":[{
                "name":DELEGATE, "behavior":"NON_BLOCKING",
                "description":"Send the user's request to their Pod Host for routing to an agent.",
                "parameters":{"type":"OBJECT","required":["request"],"properties":{"request":{"type":"STRING"}}}
            }]}]);
        }
        Ok((session, base))
    }

    pub fn accept_host_frame(&mut self, frame: &Value) -> Result<Value, ()> {
        let Some(body) = frame.get("toolResponse") else {
            return protocol::input(frame).ok_or(());
        };
        let replies = body["functionResponses"].as_array().ok_or(())?;
        if !self.enabled
            || frame.as_object().ok_or(())?.len() != 1
            || body.as_object().ok_or(())?.len() != 1
            || replies.len() != 1
        {
            return Err(());
        }
        let item = &replies[0];
        let id = bounded(&item["id"], 256)?;
        let outcome = &item["response"];
        let keys = if outcome["scheduling"] == "WHEN_IDLE" {
            2
        } else {
            1
        };
        bounded(&outcome["result"], 65_536)?;
        if item.as_object().ok_or(())?.len() != 3
            || item["name"] != DELEGATE
            || outcome.as_object().ok_or(())?.len() != keys
            || !self.pending.remove(id)
        {
            return Err(());
        }
        Ok(frame.clone())
    }

    pub fn inspect(&mut self, frame: &mut Value, ack: bool) -> Result<(), ()> {
        if frame.get("podOracleReady").is_some()
            || frame.get("tool_call").is_some()
            || frame.get("tool_call_cancellation").is_some()
        {
            return Err(());
        }
        let call = frame.get("toolCall");
        let cancellation = frame.get("toolCallCancellation");
        if call.is_some() || cancellation.is_some() {
            if !self.enabled || ack || (call.is_some() && cancellation.is_some()) {
                return Err(());
            }
            if let Some(batch) = call {
                let calls = batch["functionCalls"].as_array().ok_or(())?;
                if calls.is_empty() || calls.len() + self.pending.len() > 16 {
                    return Err(());
                }
                for action in calls {
                    let id = bounded(&action["id"], 256)?;
                    let args = &action["args"];
                    if action["name"] != DELEGATE
                        || id.is_empty()
                        || args.as_object().ok_or(())?.len() != 1
                        || bounded(&args["request"], 32_768)?.trim().is_empty()
                        || !self.pending.insert(id.to_owned())
                    {
                        return Err(());
                    }
                }
            } else if let Some(batch) = cancellation {
                for id in batch["ids"].as_array().ok_or(())? {
                    self.pending.remove(bounded(id, 256)?);
                }
            }
        }
        if self.enabled && ack {
            frame["podOracleReady"] = json!(1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_and_unknown_tool_calls_cannot_be_answered() {
        let frame = json!({"setup":{"podOracle":{"version":1,"instructions":""}}});
        let (mut session, _) = Oracle::configure(&frame, json!({"setup":{}})).unwrap();
        let mut call = json!({"toolCall":{"functionCalls":[
            {"name":DELEGATE,"id":"one","args":{"request":"hello"}}
        ]}});
        let reply = json!({"toolResponse":{"functionResponses":[
            {"name":DELEGATE,"id":"one","response":{"result":"yes"}}
        ]}});
        assert!(session.accept_host_frame(&reply).is_err());
        session.inspect(&mut call, false).unwrap();
        session
            .inspect(&mut json!({"toolCallCancellation":{"ids":["one"]}}), false)
            .unwrap();
        assert!(session.accept_host_frame(&reply).is_err());
        call["toolCall"]["functionCalls"][0]["name"] = json!("unexpected");
        assert!(session.inspect(&mut call, false).is_err());
        assert!(Oracle::default().inspect(&mut call, false).is_err());
    }
}
