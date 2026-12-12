use super::{check_scope, check_text, valid_slug};
use org_core::ApiError;
use serde::{Deserialize, Serialize};

pub const MAX_CONTENT: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub consent: bool,
    pub scope: String,
    pub name: String,
    #[serde(default = "initial_version")]
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub content: String,
}

fn initial_version() -> String {
    "1.0.0".into()
}

fn invalid() -> ApiError {
    ApiError::bad_request(
        "invalid_draft",
        "invalid skill name, version, description or Markdown",
    )
}

fn description_ok(value: &str) -> bool {
    value.len() <= 512 && !value.contains(['\r', '\n'])
}

impl Draft {
    /// Accept either a complete SKILL.md or a plain Markdown workflow.
    /// Present exactly the bytes reviewers will approve, including front matter.
    pub fn prepare(mut self) -> Result<Self, ApiError> {
        if !self.consent {
            return Err(ApiError::bad_request(
                "consent_required",
                "explicit consent required",
            ));
        }
        check_scope(&self.scope)?;
        if self.content.len() > MAX_CONTENT
            || self.content.trim().is_empty()
            || !valid_slug(&self.name)
            || !description_ok(&self.description)
            || self.version.split('.').count() != 3
            || !self
                .version
                .split('.')
                .all(|v| !v.is_empty() && v.len() <= 4 && v.bytes().all(|c| c.is_ascii_digit()))
        {
            return Err(invalid());
        }
        for field in [
            &self.name,
            &self.description,
            &self.content,
            &self.scope,
            &self.version,
        ] {
            check_text(field)?;
        }
        if self.content.trim_start().starts_with("---") {
            self.read_header()?;
        } else {
            if self.description.trim().is_empty() {
                self.description = self.name.replace('-', " ");
            }
            self.content = format!(
                "---\nname: {}\ndescription: {}\n---\n{}",
                self.name,
                serde_json::to_string(&self.description)?,
                self.content
            );
        }
        if self.content.len() > MAX_CONTENT {
            return Err(invalid());
        }
        Ok(self)
    }

    // Only scalar name/description metadata is supported. Extra YAML could
    // add tools, hooks, alternate identities or hidden multiline instructions.
    fn read_header(&mut self) -> Result<(), ApiError> {
        let mut lines = self.content.lines();
        if lines.next() != Some("---") {
            return Err(invalid());
        }
        let mut name = None;
        let mut description = None;
        loop {
            let line = lines.next().ok_or_else(invalid)?;
            if line == "---" {
                break;
            }
            let (key, value) = line.split_once(':').ok_or_else(invalid)?;
            let value = value.trim();
            let scalar: String = if value.starts_with('"') {
                serde_json::from_str(value).map_err(|_| invalid())?
            } else if let Some(s) = value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                s.replace("''", "'")
            } else if value.starts_with(|c: char| "!&*|>{[%-".contains(c)) || value.contains(" #") {
                return Err(invalid());
            } else {
                value.to_owned()
            };
            match key {
                "name" if name.is_none() => name = Some(scalar),
                "description" if description.is_none() => description = Some(scalar),
                _ => return Err(invalid()),
            }
        }
        if name.as_deref() != Some(&self.name) || !lines.any(|s| !s.trim().is_empty()) {
            return Err(invalid());
        }
        let desc = description.ok_or_else(invalid)?;
        if desc.trim().is_empty()
            || !description_ok(&desc)
            || (!self.description.is_empty() && self.description != desc)
        {
            return Err(invalid());
        }
        check_text(&desc)?;
        self.description = desc;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(content: &str) -> Draft {
        Draft {
            scope: "group:ops".into(),
            name: "review".into(),
            consent: true,
            description: String::new(),
            version: initial_version(),
            content: content.into(),
        }
    }

    #[test]
    fn renders_plain_workflows_once() {
        let prepared = draft("Inspect the logs.").prepare().unwrap();
        let again = draft(&prepared.content).prepare().unwrap();
        assert_eq!(again.content, prepared.content);
        assert_eq!(again.description, "review");
    }

    #[test]
    fn rejects_identity_changes_extra_actions_and_invalid_metadata() {
        for body in [
            "---\nname: other\ndescription: read\n---\nbody",
            "---\nname: review\ndescription: read\nhooks: []\n---\nbody",
            "---\nname: review\ndescription: read\n---\n",
            "---\nname: review\ndescription: read\nname: review\n---\nbody",
            "---\nname: review\ndescription: read\nbody",
        ] {
            assert!(draft(body).prepare().is_err());
        }
    }
}
