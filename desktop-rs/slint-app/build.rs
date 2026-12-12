fn main() {
    // Fluent follows a colour scheme set at runtime from the reading theme.
    // Selector-driven checks need Slint's element metadata. Keep ordinary
    // releases and release timing probes free of that test-only overhead.
    let elements = std::env::var("PROFILE").is_ok_and(|p| p == "debug")
        || std::env::var_os("CARGO_FEATURE_E2E_ELEMENTS").is_some();
    // Translations (docs/i18n.md): `@tr("English")` keyed by its English
    // alone, as Rust's `tr!` is, from desktop-rs/i18n/<lang>/LC_MESSAGES/clarp-slint.po.
    println!("cargo:rerun-if-changed=../i18n");
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_debug_info(elements)
        .with_bundled_translations("../i18n")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("app.slint compiles");
}
