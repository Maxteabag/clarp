//! Whole units, independent currency tariffs and one ceiling per call.
//! Provider usage never supplies a price or an identity.
use super::Service;
use serde::{Deserialize, Serialize};

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum Rate {
    Speech(u64),
    Chat(TokenRates),
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TokenRates {
    input: u64,
    output: u64,
    cached: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct ChatUsage {
    prompt_tokens: i64,
    completion_tokens: i64,
    prompt_tokens_details: PromptDetails,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_tokens: Option<i64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct PromptDetails {
    cached_tokens: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Units {
    pub input: i64,
    pub output: i64,
    pub cached: i64,
}

impl Units {
    pub fn speech(input: i64) -> Option<Self> {
        (input > 0).then_some(Self {
            input,
            output: 0,
            cached: 0,
        })
    }
}

impl ChatUsage {
    pub fn units(self) -> Option<Units> {
        let input = self.prompt_tokens;
        let output = self.completion_tokens;
        let cached = self.prompt_tokens_details.cached_tokens;
        let total = input.checked_add(output)?;
        (input >= 0
            && output >= 0
            && (0..=input).contains(&cached)
            && total > 0
            && self.total_tokens.is_none_or(|n| n == total))
        .then_some(Units {
            input,
            output,
            cached,
        })
    }
}

impl Rate {
    pub fn valid(&self, service: Service) -> bool {
        match (self, service) {
            (Self::Speech(rate), Service::Stt | Service::Tts) => *rate > 0,
            (Self::Chat(r), Service::Chat) => r.input > 0 && r.output > 0,
            _ => false,
        }
    }

    pub fn micros(&self, service: Service, units: Units) -> Option<i64> {
        let charge = |n: i64, rate: u64| u128::try_from(n).ok()?.checked_mul(rate.into());
        let (numerator, denominator) = match (self, service) {
            (Self::Speech(rate), Service::Stt) => (charge(units.input, *rate)?, 60_000),
            (Self::Speech(rate), Service::Tts) => (charge(units.input, *rate)?, 1_000_000),
            (Self::Chat(r), Service::Chat) => {
                let ordinary = units.input.checked_sub(units.cached)?;
                let total = charge(ordinary, r.input)?
                    .checked_add(charge(units.cached, r.cached)?)?
                    .checked_add(charge(units.output, r.output)?)?;
                (total, 1_000_000)
            }
            _ => return None,
        };
        i64::try_from(numerator.div_ceil(denominator)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_prompt_replaces_ordinary_input_and_rounding_happens_once() {
        let rate = Rate::Chat(TokenRates {
            input: 200_001,
            output: 300_001,
            cached: 100_001,
        });
        let units = Units {
            input: 2,
            output: 1,
            cached: 1,
        };
        assert_eq!(rate.micros(Service::Chat, units), Some(1));
        let all_cached = Units { cached: 2, ..units };
        let rate = Rate::Chat(TokenRates {
            input: 1_000_000,
            output: 2_000_000,
            cached: 0,
        });
        assert_eq!(rate.micros(Service::Chat, all_cached), Some(2));
        assert_eq!(rate.micros(Service::Chat, units), Some(3));
    }

    #[test]
    fn speech_scales_and_overflow_are_exact() {
        let unit = Units::speech(1).unwrap();
        let rate = Rate::Speech(60_001);
        assert_eq!(rate.micros(Service::Stt, unit), Some(2));
        assert_eq!(rate.micros(Service::Tts, unit), Some(1));
        assert_eq!(Units::speech(-1), None);
        assert_eq!(Units::speech(0), None);
        let large = Units::speech(i64::MAX).unwrap();
        assert_eq!(
            Rate::Speech(60_000).micros(Service::Stt, large),
            Some(i64::MAX)
        );
        assert_eq!(rate.micros(Service::Stt, large), None);
        assert_eq!(Rate::Speech(u64::MAX).micros(Service::Tts, large), None);
    }

    #[test]
    fn chat_counters_must_be_unambiguous() {
        let report = ChatUsage {
            prompt_tokens: 10,
            completion_tokens: 4,
            prompt_tokens_details: PromptDetails { cached_tokens: 2 },
            total_tokens: Some(14),
        };
        assert!(report.units().is_some());
        for bad in [
            ChatUsage {
                prompt_tokens: -1,
                ..report
            },
            ChatUsage {
                completion_tokens: -1,
                ..report
            },
            ChatUsage {
                total_tokens: Some(13),
                ..report
            },
            ChatUsage {
                prompt_tokens: i64::MAX,
                ..report
            },
            ChatUsage {
                prompt_tokens_details: PromptDetails { cached_tokens: 11 },
                ..report
            },
            ChatUsage {
                prompt_tokens_details: PromptDetails { cached_tokens: -1 },
                ..report
            },
        ] {
            assert!(bad.units().is_none());
        }
    }
}
