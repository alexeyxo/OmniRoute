use std::{env, fs, path::PathBuf};
fn main() {
    let dir = fs::canonicalize("schema").unwrap();
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "sql"))
        .collect();
    files.sort();
    let mut code = String::from("&[");
    for path in files {
        let (version, name) = path
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .split_once('_')
            .unwrap();
        code.push_str(&format!("({version:?},{name:?},include_str!({path:?})),\n"));
    }
    code.push(']');
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("migrations.rs"),
        code,
    )
    .unwrap();
}
