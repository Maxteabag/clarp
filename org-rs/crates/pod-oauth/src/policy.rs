//! Constraints that apply in addition to the connector catalog. The server
//! supplies these from the authenticated member's current organization policy.
use super::*;

#[derive(Default, Serialize, PartialEq, Eq)]
pub struct Policy {
    pub revision: u64,
    pub denied: Vec<String>,
    pub guarded: Vec<String>,
    pub allow_lists: Vec<Vec<String>>,
    pub denied_domains: Vec<String>,
}

impl Policy {
    pub fn permits(&self, name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        !self.denied.iter().any(|pattern| {
            let p = pattern.trim().to_ascii_lowercase();
            match p.strip_suffix('*') {
                Some(prefix) => lower.starts_with(prefix),
                None => lower == p,
            }
        }) && self
            .allow_lists
            .iter()
            .all(|list| list.is_empty() || list.iter().any(|n| n == name))
    }

    pub fn requires_approval(&self, name: &str) -> bool {
        self.guarded
            .iter()
            .any(|n| n.trim().eq_ignore_ascii_case(name))
    }

    pub fn allow_url(&self, raw: &str) -> Result<()> {
        let url = url::Url::parse(raw).map_err(|_| Error::Invalid)?;
        let host = url
            .host_str()
            .ok_or(Error::Invalid)?
            .trim_end_matches('.')
            .to_ascii_lowercase();
        for entry in &self.denied_domains {
            let name = entry
                .trim()
                .trim_start_matches("*.")
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if name == "*" || host == name || host.ends_with(&format!(".{name}")) {
                return Err(Error::Forbidden);
            }
        }
        Ok(())
    }
}
