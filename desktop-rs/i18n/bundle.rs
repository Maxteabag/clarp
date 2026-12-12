//! Assemble the same gettext input for Rust and Slint without editing the
//! checked-in catalogs. Additional sections contain entries only, no header.
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub fn assemble() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../i18n");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("i18n");
    println!("cargo:rerun-if-changed={}", root.display());
    for dir in fs::read_dir(&root).unwrap() {
        let dir = dir.unwrap();
        let messages = dir.path().join("LC_MESSAGES");
        let main = messages.join("clarp-slint.po");
        if !main.is_file() {
            continue;
        }
        let mut catalog = fs::read_to_string(main).unwrap();
        let section = messages.join("org-console.po");
        if section.is_file() {
            catalog.push_str("\n\n");
            catalog.push_str(&fs::read_to_string(section).unwrap());
        }
        let destination = out.join(dir.file_name()).join("LC_MESSAGES");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("clarp-slint.po"), catalog).unwrap();
    }
    out
}
