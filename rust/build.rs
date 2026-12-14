use std::{env, fs, path::PathBuf};
fn main() {
    index_docs();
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

// Index the public Markdown sections selected by Fumadocs. Never follow symlinks
// or include operator-only documents in the server binary.
fn index_docs() {
    use std::path::Path;
    fn walk(dir: &Path, exclude: &[&str], pages: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_symlink() {
                continue;
            }
            if path.is_dir() {
                walk(&path, exclude, pages);
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("md") {
                continue;
            }
            let name = path
                .strip_prefix("../docs")
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if exclude.contains(&name.as_str()) {
                continue;
            }
            let body = fs::read_to_string(&path).unwrap();
            let title = body
                .lines()
                .take(15)
                .find_map(|l| l.strip_prefix("title: "))
                .or_else(|| body.lines().find_map(|l| l.strip_prefix("# ")))
                .unwrap_or(&name)
                .trim_matches(['"', '\'']);
            let mut headings = Vec::new();
            let mut fence = false;
            for line in body.lines() {
                if line.trim_start().starts_with("```") {
                    fence = !fence
                }
                if !fence && line.starts_with("##") {
                    headings.push(line.trim_start_matches('#').trim());
                }
            }
            let slug = name.trim_end_matches(".md").trim_end_matches("/index");
            let mut crumbs = vec!["Docs".to_string()];
            let mut section = PathBuf::from("../docs");
            for part in slug.split('/').take(slug.matches('/').count()) {
                section.push(part);
                let meta = section.join("meta.json");
                let label = (!meta.is_symlink())
                    .then(|| fs::read_to_string(meta).ok())
                    .flatten()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| v["title"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| part.to_owned());
                crumbs.push(label);
            }
            pages.push(format!(
                "Doc{{url:\"/docs/{slug}\",title:{title:?},headings:&{headings:?},breadcrumbs:&{crumbs:?}}},"
            ))
        }
    }
    println!("cargo:rerun-if-changed=../source.config.ts");
    let config = fs::read_to_string("../source.config.ts").unwrap();
    let patterns = config
        .lines()
        .map(|s| s.trim().trim_end_matches(',').trim_matches('"'))
        .collect::<Vec<_>>();
    let exclude = patterns
        .iter()
        .filter_map(|s| s.strip_prefix("!./"))
        .collect::<Vec<_>>();
    let mut pages = vec![];
    for p in patterns
        .iter()
        .filter_map(|s| s.strip_prefix("./")?.strip_suffix("/**/*.md"))
    {
        let dir = Path::new("../docs").join(p);
        println!("cargo:rerun-if-changed={}", dir.display());
        walk(&dir, &exclude, &mut pages);
    }
    pages.sort();
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("docs.rs"),
        format!("&[{}]", pages.join("\n")),
    )
    .unwrap();
}
