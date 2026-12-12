//! Data shared by the Appearance row and the searchable theme picker.
//! Read the preset itself so that previews never change the live palette.

use clarp_core::json::{Object, string};
use clarp_core::reading_theme;
use serde_json::Value;

use super::Choice;
use crate::{App, ThemeSample};

fn label(theme: &Object) -> String {
    reading_theme::local(&string(theme, "label"))
}

pub(super) fn current_label(app: &App) -> String {
    label(&reading_theme::effective(&app.engine.borrow().reading_theme()))
}

fn tagline(theme: &Object) -> String {
    let text = theme
        .get("tagline")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| theme.get("detail").and_then(Value::as_str))
        .unwrap_or_default();
    reading_theme::local(text)
}

// Keep the richer description searchable even when a shorter tagline is shown.
pub(super) fn choices(app: &App) -> Vec<Choice> {
    choices_for_mode(clarp_core::prefs::keyboard_focus(app.engine.borrow().settings()))
}

fn choices_for_mode(keyboard_focus: bool) -> Vec<Choice> {
    let default = reading_theme::default_theme_id_for_mode(keyboard_focus);
    reading_theme::available()
        .map(|t| {
            let mut option = choice(&t);
            if option.value == default {
                // The picker uses the preview's tagline in place of the description.
                option.label.push_str(" · ");
                // i18n: Theme picker, beside the theme restored by Delete in the current mode
                option.label.push_str(&clarp_core::tr!("The default"));
            }
            option
        })
        .collect()
}

fn choice(theme: &Object) -> Choice {
    let id = string(theme, "id");
    let family = crate::view::theme_font(theme);
    let mut words = tagline(theme);
    let detail = reading_theme::local(&string(theme, "detail"));
    if detail != words {
        words.push(' ');
        words.push_str(&detail);
    }
    words.push(' ');
    words.push_str(&id);
    words.push_str(
        if theme.get("light").and_then(Value::as_bool) == Some(true) {
            " light"
        } else {
            " dark"
        },
    );
    if let Some(grammar) = theme.get("grammar") {
        for key in ["material", "rhythm", "stream", "chrome"] {
            if let Some(value) = grammar.get(key).and_then(Value::as_str) {
                words.push(' ');
                words.push_str(value);
            }
        }
    }
    Choice::new(id, format!("{} · {family}", label(theme))).about(words)
}

pub(crate) fn sample(id: &str) -> ThemeSample {
    preview(&reading_theme::effective(id))
}

pub(crate) fn preview(theme: &Object) -> ThemeSample {
    let color = |key: &str| {
        theme
            .get(key)
            .and_then(Value::as_str)
            .and_then(crate::view::color)
            .unwrap_or_default()
    };
    ThemeSample {
        present: true,
        tagline: tagline(theme).into(),
        family: crate::view::theme_font(theme).into(),
        paper: color("window"),
        raised: color("raised"),
        edge: color("border"),
        ink: color("text"),
        accent: color("accent"),
        link: color("link"),
        success: color("success"),
        radius: theme
            .get("radius")
            .and_then(Value::as_f64)
            .unwrap_or_default() as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_marks_the_theme_that_delete_restores_in_this_mode() {
        // i18n: Theme picker, marks the choice restored by Delete
        let marker = clarp_core::tr!("The default");
        for (keyboard, expected) in [(false, "studio-dark"), (true, "terminal")] {
            let marked: Vec<_> = choices_for_mode(keyboard)
                .into_iter()
                .filter(|choice| choice.label.ends_with(marker.as_str()))
                .map(|choice| choice.value)
                .collect();
            assert_eq!(marked, [expected]);
        }
    }

    #[test]
    fn a_large_picker_finds_the_last_theme_by_grammar_and_preserves_its_target() {
        let options: Vec<_> = (0..32)
            .map(|n| {
                let mut theme = Object::new();
                let last = n == 31;
                theme.insert("id".into(), Value::from(format!("edition-{n}")));
                theme.insert("detail".into(), Value::from("Dawn"));
                theme.insert("label".into(), Value::from("Newsprint"));
                let material = if last { "glass" } else { "flat" };
                theme.insert(
                    "grammar".into(),
                    serde_json::json!({"material": material, "rhythm": "airy"}),
                );
                let c = choice(&theme);
                (c.value, c.label, c.description, last)
            })
            .collect();
        let all = crate::switcher::picker("reading-theme", &options, "");
        assert_eq!(all.len(), 32);
        let found = crate::switcher::picker("reading-theme", &options, "airy glass");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target, "settingpick:reading-theme:edition-31");
        assert!(!found[0].value.is_empty());
    }

    #[test]
    fn picker_preserves_catalogue_order_and_sample_identity() {
        let options: Vec<_> = reading_theme::themes()
            .iter()
            .map(choice)
            .map(|c| (c.value, c.label, c.description, false))
            .collect();
        let rows = crate::switcher::picker("reading-theme", &options, "");
        assert_eq!(rows.len(), reading_theme::themes().len());
        for (theme, row) in reading_theme::themes().iter().zip(rows) {
            let id = row
                .target
                .strip_prefix("settingpick:reading-theme:")
                .unwrap();
            assert_eq!(id, string(theme, "id"));
            let preview = sample(id);
            assert!(preview.present && !preview.tagline.is_empty());
            assert!(row.label.contains(preview.family.as_str()));
            assert_eq!(
                preview.accent,
                crate::view::color(&string(theme, "accent")).unwrap()
            );
        }
    }
}
