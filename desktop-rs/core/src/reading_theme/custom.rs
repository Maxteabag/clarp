//! One replaceable Studio slot per desktop UI thread. Only validated values
//! enter the slot. Editing a draft never changes the catalog.
use super::{Object, Value, builtin_grammar, default_theme_id, theme, themes};
use crate::settings::Settings;
use beauty_compiler::{Verified, grammar::Grammar};
use std::{borrow::Cow, cell::RefCell};

pub const CUSTOM_KEY: &str = "appearance/studioTheme";
pub const CUSTOM_ID: &str = "custom";

thread_local! {
    static SLOT: RefCell<Option<Verified>> = const { RefCell::new(None) };
}

impl Settings {
    /// Validate without publishing. Only the reserved id can enter the slot.
    pub(crate) fn validate_studio(value: &Value) -> Result<Verified, String> {
        let spec = value.as_object().ok_or("Studio theme must be an object")?;
        let mut verified = beauty_compiler::validate(spec.clone())?;
        verified.spec.insert("id".into(), Value::from(CUSTOM_ID));
        Ok(verified)
    }

    /// A successful transaction can publish the exact value it validated
    /// without another fallible compilation after the file was replaced.
    pub(crate) fn publish_studio(verified: Verified) {
        SLOT.with_borrow_mut(|slot| *slot = Some(verified));
    }
}

pub fn restore(value: Option<&Value>) -> Result<(), String> {
    let replacement = value.map(Settings::validate_studio).transpose()?;
    SLOT.with_borrow_mut(|slot| *slot = replacement);
    Ok(())
}

pub fn effective(id: &str) -> Cow<'static, Object> {
    if id == CUSTOM_ID
        && let Some(t) = custom()
    {
        return Cow::Owned(t);
    }
    Cow::Borrowed(theme(id))
}

fn custom() -> Option<Object> {
    SLOT.with_borrow(|slot| slot.as_ref().map(|t| t.spec.clone()))
}

pub fn available() -> impl Iterator<Item = Cow<'static, Object>> {
    themes()
        .iter()
        .map(Cow::Borrowed)
        .chain(custom().map(Cow::Owned))
}

pub(super) fn installed() -> bool {
    SLOT.with_borrow(Option::is_some)
}

pub fn paint(id: &str) -> beauty_compiler::paint::Paint {
    if id == CUSTOM_ID
        && let Some(p) = SLOT.with_borrow(|s| s.as_ref().map(|t| t.paint))
    {
        return p;
    }
    super::generated::colors(id)
        .unwrap_or_else(|| super::generated::colors(default_theme_id()).unwrap())
}

pub fn grammar(id: &str) -> Grammar {
    if id == CUSTOM_ID
        && let Some(g) = SLOT.with_borrow(|s| s.as_ref().map(|t| t.grammar))
    {
        return g;
    }
    builtin_grammar(id).unwrap_or_else(|| builtin_grammar(default_theme_id()).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_is_replaceable_and_bad_reload_keeps_the_last_verified_theme() {
        let mut spec = theme("swiss-editorial").clone();
        restore(Some(&Value::Object(spec.clone()))).unwrap();
        assert_eq!(effective(CUSTOM_ID)["id"], CUSTOM_ID);
        assert_eq!(grammar(CUSTOM_ID), grammar("swiss-editorial"));
        spec.remove("text");
        assert!(restore(Some(&Value::Object(spec))).is_err());
        assert_eq!(effective(CUSTOM_ID)["label"], "Swiss Editorial");
        assert_eq!(available().count(), themes().len() + 1);
        restore(None).unwrap();
        assert_eq!(available().count(), themes().len());
        assert_eq!(effective(CUSTOM_ID)["id"], default_theme_id());
    }
}
