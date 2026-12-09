use std::collections::HashMap;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=../slint-app/ui");
    println!("cargo:rerun-if-changed=../i18n");
    let mut libs = HashMap::new();
    libs.insert("clarp-ui".into(), PathBuf::from("../slint-app/ui"));
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_library_paths(libs)
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer)
        .with_debug_info(true);
    slint_build::compile_with_config("ui/lab.slint", config).expect("lab.slint compiles");
}
