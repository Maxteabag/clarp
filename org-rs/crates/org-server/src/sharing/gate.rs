//! Local preview and server admission use exactly the same scanner. A hit
//! always requires another human review. Never log the original or return it
//! in an error, even for malformed front matter.
use org_core::ApiError;
use regex::Regex;
use std::sync::OnceLock;

const MASK: &str = "[REDACTED]";

// In addition to the agent transfer scrubber, catch Pod bearer families,
// personal identifiers, opaque values without a recognizable issuer, and
// common ways a copy/paste can obscure an address or credential.
const RULES: &[&str] = &[
    r"(?i)\b(?:pod|clarp)[_-](?:at|rt|ht|rtk|scim|boot|enr|token|key|invite|auth|session|secret|device|turn)[_-][\w.-]+",
    r"(?i)\b(?:usr|dev|grp|inv|agt|org|hst|host|runner|session|agent|room|user|internal|private|token|secret|code|dc|prop|skl)[_-][a-z0-9_-]*\d[a-z0-9_-]*\b",
    r"(?i)\b(?:internal|private|api|access|auth|bearer|refresh|session|client|signing|ssh|enrollment|device)[-_. ]*(?:token|key|secret|code|cookie|password)\b[^\r\n]*",
    r#"(?i)\b(?:\w*[_-])?(?:pwd|pass(?:word|phrase|wd)?|token|key|secret|signature|auth(?:orization)?|cookie|credentials?|dsn|connection[-_ ]?string|session(?:[-_ ]?id)?|passcode|pin|otp|refresh|access[-_ ]?code)\s*["']?\s*(?:[:=]|\bis\b)\s*[^\r\n]+"#,
    r"(?i)(?:--(?:password|token|key|secret)\s+|\b(?:bearer|basic)\s+|\b(?:secret|password|token)[_-])[\w.+/=_~-]+",
    r"(?is)-+\s*(?:begin|end)\s+[^-\n]*(?:key|certificate|secret)[^\n]*.*",
    r"(?i)\b(?:ssh-[\w-]+|ecdsa-[\w-]+)\s+\S+",
    r"(?i)\beyj[\w-]+\.[\w-]+\.[\w-]+",
    r"(?i)\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b|[0-9a-fA-F]{16,}",
    r"(?i)\b(?:sk|pk|pat|key|token|secret|pwd|session|internal)[-_][a-z0-9_+/=-]{4,}|[A-Za-z0-9_+/=]{28,}",
    r"(?i)\S*[@＠﹫]\S*|[\w.%-]+\s*[\[(]\s*at\s*[\])]\s*[\w.-]+",
    r"(?i)\b\w+\s+at\s+\w+\s+(?:dot\s+|\.)\w+",
    r"(?i)(?:https?|s?ftp|file|ssh|[a-z]+db)://\S+|(?:^|[\s(])(?:localhost|[\w.-]+\.(?:local|lan|internal|corp|intranet|private))\b\S*",
    r"(?i)(?:[a-z]:[\\/](?:users|documents and settings)[\\/]|/(?:home|users|root|run/secrets|var/tmp|mnt|srv|opt|etc)/|\\\\[^\\\s]+\\|~/)\S*",
    r"(?:\d{1,3}\.){3}\d{1,3}|\b(?:[0-9a-fA-F]{0,4}:){3,}[0-9a-fA-F:]*",
    r"(?:\+?\d[\s.()/\-]*){7,}",
    r"(?i)\b(?:ssn|dob|passport|date of birth|born on|tax[-_ ]?id|national[-_ ]?id|personal[-_ ]?id|employee[-_ ]?(?:id|number)|iban|credit card|full name|first name|last name|home address|street address|phone number|mobile number)\b[^\r\n]*",
    r"(?i)\b\d{1,6}\s+[\p{L}. ]{1,64}\s(?:st|ave|rd|dr|ln|street|road|avenue|lane|drive|boulevard)\b",
    r"(?i)\b(?:my name is|i am called|customer name|patient name|account number|client id|tenant id|street address|social security number)\b[^\r\n]*",
    r"(?i)\b(?:password|passcode|token|secret|key)\s+\S*\d\S*",
    r"(?i)\b(?:pass(?:word|wd|phrase)|passcode|token|secret|credentials?)\s+[\w~+./=-]{6,}",
    r"(?i)\b(?:x[-_]auth|authorization|set[-_]cookie|proxy[-_]authorization|x[-_]api[-_]key)\s*[:=]\s*[^\r\n]+",
    r"\b(?:[Nn]ame|[Cc]ontact|[Ff]rom|[Rr]ecipient|[Ss]igned by|[Cc]ustomer|[Pp]atient)[ :\t]+\p{Lu}\p{Ll}+\b",
    r"\b\p{Lu}\p{Ll}+, ?\p{Lu}\p{Ll}+\b",
    r"(?i)\b(?:bank account|employee number|tax number|birth date|national insurance|driver'?s license|health record|membership number|personal number)\b[^\r\n]*",
    r"(?i)\b(?:contact|customer|patient|employee|username|e-?mail|phone|address|owner|author|manager|user|assistant|system)\s*[:=]\s*[^\r\n]+",
    r"\b\p{Lu}\p{Ll}+(?:[-']\p{L}+)?[ \t]+(?:\p{Lu}\.[ \t]+)?\p{Lu}\p{Ll}+(?:[-']\p{L}+)?\b",
    r"(?i)(?:%[0-9a-f]{2}|&#(?:x[0-9a-f]+|\d+);?|&(?:commat|period);|\\(?:x[0-9a-f]{2}|u[0-9a-f]{4}))",
    r"[\p{Cf}\p{Co}\p{Zl}\p{Zp}\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]",
];

fn rules() -> Result<&'static [Regex], ApiError> {
    static SCANNER: OnceLock<Result<Vec<Regex>, regex::Error>> = OnceLock::new();
    SCANNER
        .get_or_init(|| RULES.iter().map(|r| Regex::new(r)).collect())
        .as_deref()
        .map_err(|_| ApiError::internal("sharing scanner unavailable"))
}

/// Offline help for preparing a new candidate. Masks recognized values. The author
/// must still review every line before submitting anything.
pub fn redact_text(text: &str) -> Result<String, ApiError> {
    let (scrubbed, _) = org_agents::scrub_text(text);
    let mut output = scrubbed;
    for rule in rules()? {
        if rule.is_match(&output) {
            output = rule.replace_all(&output, MASK).into_owned();
        }
    }
    // Unlabelled generated values with no recognized issuer are still
    // unsafe when they combine digits and mixed-case letters.
    let separator = |c: char| !c.is_ascii_alphanumeric();
    let mut masked = String::with_capacity(output.len());
    for piece in output.split_inclusive(separator) {
        let word = piece.trim_end_matches(separator);
        if word.len() >= 16
            && word.bytes().any(|c| c.is_ascii_digit())
            && word.bytes().any(|c| c.is_ascii_lowercase())
            && word.bytes().any(|c| c.is_ascii_uppercase())
        {
            masked.push_str(MASK);
            masked.push_str(&piece[word.len()..]);
        } else {
            masked.push_str(piece);
        }
    }
    Ok(masked)
}

pub fn check_text(text: &str) -> Result<(), ApiError> {
    if redact_text(text)? != text {
        return Err(ApiError::bad_request(
            "redaction_required",
            "remove personal data, credentials and internal identifiers before sharing",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_before_refusing_without_reflecting_values() {
        for input in [
            "alice@example.test",
            "alice [at] example [dot] test",
            "alice%40example.test",
            "pod_ht_abc",
            "pod_at_abc",
            "pod_enr_123",
            "POD_SCIM_abc",
            "pod_boot_secret",
            "user_id=usr_9a",
            "secret_key='x'",
            "KEY = example",
            "token: xyz",
            "token A451bc",
            "token abcdefgh",
            "OTP: 3942",
            "session=hidden",
            "Contact Alice",
            "Example, Alice",
            "Name: Taylor",
            "password private",
            "internal-abcde",
            "Name: Alice Example",
            "My name is alex smith",
            "bAc1vgTUZPs845xS",
            "Authorization: Basic YQ==",
            "Bearer abc",
            concat!("-----BEGIN ", "TEST PRIVATE KEY-----\nvalue"),
            "aA19Tpn021Aa11zyqsvW8MG4x310y5Tn",
            "user@intranet",
            "https://internal/path",
            "127.0.0.1",
            "fe80::123:abcd",
            "/home/alex/private",
            r"C:\Users\alex\file",
            "Alice Example",
            "SSN 123-45-6789",
            "DOB 1999-10-21",
            "27 Grove Lane",
            "+1 (555) 010-1234",
            "employee ID: JD",
            "workspace\u{200b}hidden",
            "user: hello",
        ] {
            let err = check_text(input).expect_err(input);
            assert_eq!(err.code, "redaction_required", "{input}");
            assert!(!err.message.contains(input));
            assert_ne!(redact_text(input).unwrap(), input);
        }
    }

    #[test]
    fn permits_readable_sanitized_instructions() {
        for input in [
            "Use [REDACTED] for the example.",
            "release-verification-checklist",
            "1. Check the build.\n2. Compare the release tags.\n",
            "Run the test suite on the isolated worker.",
            "Review the team's changes before merging.",
        ] {
            check_text(input).unwrap();
        }
    }
}
