use std::{env, path::PathBuf};

fn main() {
    // Keep the original sqlite3ext-sys 0.0.1 ABI headers, without linking its
    // second SQLite amalgamation into the extension and CLI.
    println!("cargo:rerun-if-changed=include/sqlite3.h");
    println!("cargo:rerun-if-changed=include/sqlite3ext.h");
    bindgen::Builder::default()
        .header("include/sqlite3ext.h")
        .generate()
        .expect("generate SQLite extension bindings")
        .write_to_file(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("bindings.rs"))
        .expect("write SQLite extension bindings");
}
