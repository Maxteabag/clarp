// Shared by the Rust and Slint build scripts. Assemble only in OUT_DIR so
// feature catalogs stay independent and parallel builds never edit source.
pub fn catalogs() -> std::path::PathBuf {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../i18n");
    println!("cargo:rerun-if-changed={}", root.display());
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("i18n");
    for lang in std::fs::read_dir(root).unwrap().flatten() {
        let dir = lang.path().join("LC_MESSAGES");
        let base = dir.join("clarp-slint.po");
        if !base.is_file() {
            continue;
        }
        let mut po = std::fs::read_to_string(base).unwrap();
        let mut fragments: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().ends_with(".part.po"))
            .collect();
        fragments.sort();
        for fragment in fragments {
            po.push_str("\n\n");
            po.push_str(&std::fs::read_to_string(fragment).unwrap());
        }
        let target = output.join(lang.file_name()).join("LC_MESSAGES");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("clarp-slint.po"), po).unwrap();
    }
    output
}
