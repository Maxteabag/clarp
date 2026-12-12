//! The Host operator pins the Worker and the one voice it may bill for.
//! A phone may confirm the origin, never choose an outbound destination.

use url::{Host, Url};

use super::{Error, Result};

pub(super) struct Settings {
    pub origin: String,
    pub provider: String,
    pub model: String,
    pub language: String,
}

fn origin(raw: &str, test: bool) -> Result<String> {
    let url = Url::parse(raw).map_err(|_| Error::Origin)?;
    let allowed = match (test, url.scheme(), url.host()) {
        (true, "http", Some(Host::Ipv4(ip))) => ip.is_loopback(),
        (true, "http", Some(Host::Ipv6(ip))) => ip.is_loopback(),
        (false, "https", Some(Host::Domain(name))) => {
            name.contains('.')
                && !name.trim_end_matches('.').ends_with(".localhost")
                && name.trim_end_matches('.') != "localhost"
        }
        _ => false,
    };
    let canonical = url.origin().ascii_serialization();
    if !allowed || raw.strip_suffix('/').unwrap_or(raw) != canonical {
        return Err(Error::Origin);
    }
    Ok(canonical)
}

impl Settings {
    pub fn load() -> Result<Self> {
        Self::read(|name| std::env::var(format!("CLARP_AUDIO_CENTRAL_{name}")).ok())
    }

    fn read(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let origin = match (get("URL"), get("TEST_URL")) {
            (Some(raw), None) => origin(&raw, false)?,
            (None, Some(raw)) => origin(&raw, true)?,
            _ => return Err(Error::Origin),
        };
        let provider = get("PROVIDER").unwrap_or_else(|| "deepgram".into());
        let (default, locale) = match provider.as_str() {
            "deepgram" => (clarp_voice::profile::DEFAULT_DEEPGRAM_MODEL, "en-US"),
            "google" => ("nb-NO-Chirp3-HD-Aoede", "nb-NO"),
            "azure" => ("nb-NO-PernilleNeural", "nb-NO"),
            "cartesia" => ("", "en-US"),
            _ => return Err(Error::Voice),
        };
        let model = get("MODEL").unwrap_or_else(|| default.into());
        let language = get("LANGUAGE").unwrap_or_else(|| locale.into());
        let valid = match provider.as_str() {
            "deepgram" => model.starts_with("flux-") && model.len() > 5,
            "cartesia" => !model.is_empty(),
            _ => model == default && language.eq_ignore_ascii_case(locale),
        };
        if !valid || !identifier(&model) || !language_tag(&language) {
            return Err(Error::Voice);
        }
        Ok(Self {
            origin,
            provider,
            model,
            language,
        })
    }

    pub fn matches(&self, given: &str) -> bool {
        given.strip_suffix('/').unwrap_or(given) == self.origin
    }
}

fn identifier(value: &str) -> bool {
    value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// Accept the provider language, optional script and optional region subset of BCP 47.
fn language_tag(value: &str) -> bool {
    let alpha = |s: &str| s.bytes().all(|b| b.is_ascii_alphabetic());
    let mut parts = value.split('-').peekable();
    let Some(lang) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&lang.len()) || !alpha(lang) {
        return false;
    }
    parts.next_if(|s| s.len() == 4 && alpha(s));
    parts.next_if(|s| {
        (s.len() == 2 && alpha(s)) || (s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
    });
    parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_exact_operator_origin_or_explicit_test_listener() {
        for bad in [
            "http://127.0.0.1:8000",
            "https://127.1",
            "https://[::1]",
            "https://localhost",
            "https://a.localhost",
            "https://user@voice.example",
            "https://voice.example/..",
            "https://voice.example?x",
            "https://voice.example/#x",
        ] {
            assert!(origin(bad, false).is_err());
        }
        assert!(origin("http://voice.example", true).is_err());
        assert!(origin("http://127.0.0.1:8080/", true).is_ok());
        assert!(origin("https://voice.example/", false).is_ok());
    }

    #[test]
    fn managed_model_and_language_are_constrained() {
        for (provider, model, lang, valid) in [
            ("elevenlabs", "voice", "en", false),
            ("cartesia", "", "en", false),
            ("cartesia", "voice-id", "nb-NO", true),
            ("google", "nb-NO-Chirp3-HD-Aoede", "en-US", false),
            ("azure", "nb-NO-PernilleNeural", "nb-NO", true),
            ("deepgram", "flux-haley-en", "en_US", false),
            ("deepgram", "other", "en-US", false),
        ] {
            let settings = Settings::read(|key| {
                Some(
                    match key {
                        "URL" => "https://voice.example",
                        "PROVIDER" => provider,
                        "MODEL" => model,
                        "LANGUAGE" => lang,
                        _ => return None,
                    }
                    .to_owned(),
                )
            });
            assert_eq!(settings.is_ok(), valid);
        }
    }
}
