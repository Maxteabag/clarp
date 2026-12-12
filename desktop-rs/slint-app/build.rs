#[path = "../i18n/fragments.rs"]
mod fragments;

fn main() {
    let tokens = beauty_compiler::generate::prepare(std::path::Path::new("ui"));
    // Fluent follows a colour scheme set at runtime from the reading theme.
    // Debug builds carry the element tree's debug info, which the checks
    // need to find the transcript's rows on screen (scroll_checks.rs).
    let debug = std::env::var("PROFILE").is_ok_and(|p| p == "debug");
    // Translations (docs/i18n.md): `@tr("English")` keyed by its English
    // alone, as Rust's `tr!` is, from desktop-rs/i18n/<lang>/LC_MESSAGES/clarp-slint.po.
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_library_paths(std::collections::HashMap::from([("beauty".into(), tokens)]))
        .with_debug_info(debug)
        .with_bundled_translations(fragments::catalogs())
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("app.slint compiles");
}
