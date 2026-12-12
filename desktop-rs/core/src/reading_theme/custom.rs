//! One replaceable Studio slot per desktop UI thread. Only validated values
//! enter the slot. Editing a draft never changes the catalog.
use super::{Object, Value, builtin_grammar, default_theme_id, theme, themes};
use beauty_compiler::{Verified, grammar::Grammar};
use std::{borrow::Cow, cell::RefCell};

pub const CUSTOM_KEY: &str = "appearance/studioTheme";
pub const CUSTOM_ID: &str = "custom";

thread_local! {
    static SLOT: RefCell<Option<Verified>> = const { RefCell::new(None) };
}

pub fn restore(value: Option<&Value>) -> Result<(), String> {
    let replacement = value
        .map(|v| {
            let spec = v.as_object().ok_or("Studio theme must be an object")?;
            beauty_compiler::validate(spec.clone())
        })
        .transpose()?;
    SLOT.with_borrow_mut(|slot| {
        *slot = replacement.map(|mut t| {
            t.spec.insert("id".into(), Value::from(CUSTOM_ID));
            t
        });
    });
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
