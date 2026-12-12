//! Vertex bills the whole context again on each turn. Inside a turn,
//! metadata can accompany content or arrive on its own. Count advances only.
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Prices {
    usd: Rates,
    nok: Rates,
}

/// Microcurrency per million tokens. Cached input replaces ordinary input.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rates {
    input_text: u64,
    input_audio: u64,
    output_text: u64,
    output_audio: u64,
    cached_text: u64,
    cached_audio: u64,
}

impl Prices {
    pub fn valid(&self) -> bool {
        [&self.usd, &self.nok].iter().all(|r| {
            [r.input_text, r.input_audio, r.output_text, r.output_audio]
                .iter()
                .all(|v| *v > 0)
        })
    }
}

impl Rates {
    fn charge(&self, tokens: &Tokens, remainder: &mut u128) -> Option<i64> {
        let rates = [
            self.input_text,
            self.input_audio,
            self.output_text,
            self.output_audio,
            self.cached_text,
            self.cached_audio,
        ];
        let sum = tokens
            .0
            .iter()
            .zip(rates)
            .try_fold(*remainder, |sum, (&count, rate)| {
                sum.checked_add(u128::from(rate).checked_mul(count.try_into().ok()?)?)
            })?;
        *remainder = sum % 1_000_000;
        i64::try_from(sum / 1_000_000).ok()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Detail {
    modality: String,
    #[serde(alias = "token_count", default)]
    token_count: i64,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Metadata {
    #[serde(alias = "prompt_token_count")]
    prompt_token_count: Option<i64>,
    #[serde(alias = "prompt_tokens_details")]
    prompt_tokens_details: Vec<Detail>,
    #[serde(
        alias = "response_token_count",
        alias = "candidatesTokenCount",
        alias = "candidates_token_count"
    )]
    response_token_count: Option<i64>,
    #[serde(
        alias = "response_tokens_details",
        alias = "candidatesTokensDetails",
        alias = "candidates_tokens_details"
    )]
    response_tokens_details: Vec<Detail>,
    #[serde(alias = "cached_content_token_count")]
    cached_content_token_count: Option<i64>,
    #[serde(alias = "cache_tokens_details")]
    cache_tokens_details: Vec<Detail>,
    #[serde(alias = "thoughts_token_count")]
    thoughts_token_count: i64,
    #[serde(alias = "tool_use_prompt_token_count")]
    tool_use_prompt_token_count: i64,
    #[serde(alias = "total_token_count")]
    total_token_count: Option<i64>,
}

fn modalities(details: &[Detail], total: Option<i64>) -> Option<[i64; 2]> {
    let mut counts = [0i64; 2];
    for detail in details {
        let index = match detail.modality.as_str() {
            "TEXT" => 0,
            "AUDIO" => 1,
            _ => return None,
        };
        if detail.token_count < 0 {
            return None;
        }
        counts[index] = counts[index].checked_add(detail.token_count)?;
    }
    let sum = counts[0].checked_add(counts[1])?;
    total.is_none_or(|n| n == sum).then_some(counts)
}

#[derive(Default, PartialEq, Clone, Copy, Debug)]
struct Tokens([i64; 6]);

impl Metadata {
    fn tokens(&self) -> Option<Tokens> {
        let [text, audio] = modalities(&self.prompt_tokens_details, self.prompt_token_count)?;
        let [out_text, out_audio] =
            modalities(&self.response_tokens_details, self.response_token_count)?;
        let [cache_text, cache_audio] = match (
            self.cached_content_token_count,
            self.cache_tokens_details.is_empty(),
        ) {
            (Some(n), true) if n > 0 && audio == 0 => [n, 0],
            (Some(n), true) if n > 0 && text == 0 => [0, n],
            _ => modalities(&self.cache_tokens_details, self.cached_content_token_count)?,
        };
        if self.tool_use_prompt_token_count != 0
            || self.thoughts_token_count < 0
            || cache_text > text
            || cache_audio > audio
        {
            return None;
        }
        let subtotal = text
            .checked_add(audio)?
            .checked_add(out_text)?
            .checked_add(out_audio)?;
        let total = subtotal.checked_add(self.thoughts_token_count)?;
        if self
            .total_token_count
            .is_some_and(|n| n != subtotal && n != total)
        {
            return None;
        }
        Some(Tokens([
            text,
            audio,
            out_text.checked_add(self.thoughts_token_count)?,
            out_audio,
            cache_text,
            cache_audio,
        ]))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    #[serde(alias = "usage_metadata")]
    usage_metadata: Option<Metadata>,
    #[serde(alias = "server_content")]
    server_content: Option<Content>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Content {
    #[serde(alias = "turn_complete")]
    turn_complete: bool,
    #[serde(alias = "model_turn")]
    model_turn: Option<serde::de::IgnoredAny>,
    #[serde(alias = "input_transcription")]
    input_transcription: Option<serde::de::IgnoredAny>,
}

pub(super) struct Charge {
    pub event_id: String,
    pub input: i64,
    pub output: i64,
    pub cached: i64,
    pub usd: i64,
    pub nok: i64,
}

pub(super) struct Meter {
    session: Uuid,
    sequence: u64,
    seen: Tokens,
    complete: bool,
    usd: u128,
    nok: u128,
}

impl Meter {
    pub fn new() -> Self {
        Self {
            session: Uuid::new_v4(),
            sequence: 0,
            seen: Tokens::default(),
            complete: false,
            // Round up to the first micro once per session and carry fractions
            // across frames and turns. Splitting a report cannot change its cost.
            usd: 999_999,
            nok: 999_999,
        }
    }

    pub fn observe(&mut self, frame: &Value, prices: &Prices) -> Result<Option<Charge>, ()> {
        let envelope = Envelope::deserialize(frame).map_err(|_| ())?;
        let content = envelope.server_content.unwrap_or_default();
        let counts = envelope
            .usage_metadata
            .map(|m| m.tokens().ok_or(()))
            .transpose()?;
        let new_content = content.model_turn.is_some() || content.input_transcription.is_some();
        let distinct_final = counts.is_some_and(|c| c != self.seen && c != Tokens::default());
        if self.complete
            && (if content.turn_complete {
                distinct_final
            } else {
                new_content
            })
        {
            self.seen = Tokens::default();
            self.complete = false;
        }
        self.complete |= content.turn_complete;
        let Some(snapshot) = counts else {
            return Ok(None);
        };
        let mut delta = Tokens::default();
        for ((seen, next), diff) in self.seen.0.iter_mut().zip(snapshot.0).zip(&mut delta.0) {
            if next > *seen {
                *diff = next - *seen;
                *seen = next;
            }
        }
        if delta == Tokens::default() {
            return Ok(None);
        }
        self.sequence = self.sequence.checked_add(1).ok_or(())?;
        let [it, ia, ot, oa, ct, ca] = delta.0;
        // Never charge an already recorded input again as a cache hit.
        // A retrospective change to the split cannot be priced as a positive delta.
        if ct > it || ca > ia {
            return Err(());
        }
        let billable = Tokens([it - ct, ia - ca, ot, oa, ct, ca]);
        let cached = ct.checked_add(ca).ok_or(())?;
        Ok(Some(Charge {
            event_id: format!("live:{}:{}", self.session, self.sequence),
            input: it.checked_add(ia).ok_or(())?,
            output: ot.checked_add(oa).ok_or(())?,
            cached,
            usd: prices.usd.charge(&billable, &mut self.usd).ok_or(())?,
            nok: prices.nok.charge(&billable, &mut self.nok).ok_or(())?,
        }))
    }
}
