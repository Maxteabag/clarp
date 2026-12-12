//! Read one synchronized skill in memory. This operation never resolves a
//! caller path, reads another agent's workspace or installs global links.
use super::{OrgSkill, OrgState};
use crate::bound_privacy::Reader;
use crate::tools::ToolAnswer;
use serde_json::json;

impl OrgState {
    fn skill(&self, name: &str) -> Option<OrgSkill> {
        let cache = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bundle = cache.as_ref()?;
        bundle
            .skills
            .iter()
            .find(|skill| {
                skill.name == name
                    && skill.enabled
                    && matches!(skill.policy.as_str(), "required" | "approved")
                    && (matches!(skill.scope.as_str(), "org" | "personal")
                        || skill
                            .scope
                            .strip_prefix("group:")
                            .is_some_and(|group| bundle.groups.iter().any(|g| g == group)))
            })
            .cloned()
    }

    pub(crate) fn show_skill(&self, reader: Option<Reader>, args: &[String]) -> ToolAnswer {
        let words = args.iter().map(String::as_str).collect::<Vec<_>>();
        let (name, compact) = match words.as_slice() {
            [name] => (name, false),
            [name, "--json"] => (name, true),
            _ => return ToolAnswer::said(2, "usage: pod-admin skills show NAME [--json]"),
        };
        let result = match reader {
            Some(Reader::Agent { .. } | Reader::Owner) => self.skill(name),
            _ => None,
        };
        let Some(skill) = result else {
            return ToolAnswer::printed(1, json!({"error":"skill_unavailable"}).to_string());
        };
        let value = json!(skill);
        let text = if compact {
            value.to_string()
        } else {
            format!("{value:#}")
        };
        ToolAnswer::printed(0, text)
    }
}
