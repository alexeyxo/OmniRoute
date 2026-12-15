use super::*;
use std::{fs, io, path::Path as FsPath, sync::LazyLock};
use tokio::sync::Mutex;

const START: &str = "<!-- skill:custom-start -->";
const END: &str = "<!-- skill:custom-end -->";
static TEMPLATES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../assets/skill-files.json")).expect("skill templates")
});
static WRITER: Mutex<()> = Mutex::const_new(());

fn validate(data: &Value) -> std::result::Result<(), String> {
    fn wrong(expected: &str, v: &Value) -> String {
        let kind = match v {
            Value::Object(_) => "object",
            Value::String(_) => "string",
            Value::Number(_) => "number",
            Value::Bool(_) => "boolean",
            Value::Null => "null",
            Value::Array(_) => "array",
        };
        format!("Invalid input: expected {expected}, received {kind}")
    }
    if !data.is_object() && !data.is_null() {
        return Err(wrong("object", data));
    }
    for key in ["dryRun", "prune"] {
        if let Some(v) = data.get(key).filter(|v| !v.is_boolean()) {
            return Err(wrong("boolean", v));
        }
    }
    if let Some(v) = data.get("onlyIds") {
        let list = v.as_array().ok_or_else(|| wrong("array", v))?;
        if let Some(invalid) = list.iter().find(|v| !v.is_string()) {
            return Err(wrong("string", invalid));
        }
    }
    Ok(())
}

fn original(path: &FsPath, dir: bool) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(m) if (dir && m.is_dir()) || (!dir && m.is_file()) => Ok(true),
        Ok(_) => Err(io::Error::other("Unexpected file type or symlink")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
fn save(path: &FsPath, text: &str) -> io::Result<()> {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".skill-{}.tmp", Uuid::new_v4()));
    let mut handle = fs::File::create_new(&tmp)?;
    use std::io::Write;
    let result = handle
        .write_all(text.as_bytes())
        .and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
fn update(root: &FsPath, id: &str, dry: bool) -> io::Result<bool> {
    let dir = root.join(id);
    original(&dir, true)?;
    let path = dir.join("SKILL.md");
    let refs = dir.join("references");
    original(&refs, true)?;
    let reference = refs.join("endpoints.md");
    let old = if original(&path, false)? {
        Some(fs::read_to_string(&path)?)
    } else {
        None
    };
    let old_ref = if original(&reference, false)? {
        Some(fs::read_to_string(&reference)?)
    } else {
        None
    };
    let template = &TEMPLATES[id];
    let mut text = template["main"]
        .as_str()
        .ok_or_else(|| io::Error::other("No release template"))?
        .to_string();
    if let Some(value) = old.as_deref()
        && let (Some(a), Some(b)) = (value.find(START), value.find(END))
        && b > a
    {
        text.push('\n');
        text.push_str(&value[a..b + END.len()]);
        text.push('\n');
    }
    let next_ref = template["reference"].as_str();
    if old.as_deref() == Some(&text) && old_ref.as_deref() == next_ref {
        return Ok(false);
    }
    if !dry {
        save(&path, &text)?;
        if let Some(doc) = next_ref {
            save(&reference, doc)?
        } else if old_ref.is_some() {
            fs::remove_file(reference)?
        }
    }
    Ok(true)
}
fn generate(root: &FsPath, body: &Value) -> io::Result<Value> {
    let dry = body["dryRun"] != false;
    let selected = body["onlyIds"].as_array();
    let mut report =
        json!({"generated":[],"unchanged":[],"pruned":[],"orphansDetected":[],"errors":[]});
    let mut add = |key: &str, v: Value| report[key].as_array_mut().unwrap().push(v);
    if original(root, true)? && body["prune"] == true {
        let mut entries = fs::read_dir(root)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            if find(&id).is_some() {
                continue;
            }
            add("orphansDetected", json!(id));
            if !dry {
                match fs::remove_dir_all(entry.path()) {
                    Ok(()) => add("pruned", json!(id)),
                    Err(e) => add(
                        "errors",
                        json!({"id":id,"error":format!("Failed to prune: {e}")}),
                    ),
                }
            }
        }
    }
    for skill in entries() {
        let id = skill["id"].as_str().unwrap();
        if selected.is_some_and(|ids| !ids.contains(&skill["id"])) {
            continue;
        }
        match update(root, id, dry) {
            Ok(true) => add("generated", json!(id)),
            Ok(false) => add("unchanged", json!(id)),
            Err(e) => add("errors", json!({"id":id,"error":e.to_string()})),
        }
    }
    Ok(report)
}
pub(in crate::agents) async fn handle(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    raw: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Authentication required");
    }
    let Ok(body) = serde_json::from_slice::<Value>(&raw) else {
        return fail(StatusCode::BAD_REQUEST, "Request body must be valid JSON");
    };
    if let Err(e) = validate(&body) {
        return fail(StatusCode::BAD_REQUEST, &e);
    }
    match tokio::task::spawn_blocking(move || {
        let _guard = WRITER.blocking_lock();
        generate(FsPath::new("skills"), &body)
    })
    .await
    {
        Ok(Ok(result)) => Json(result).into_response(),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "Generator failed"),
    }
}

#[test]
fn generate_only_in_isolated_tree() -> io::Result<()> {
    let temp = std::env::temp_dir().join(format!("omni-skill-test-{}", Uuid::new_v4()));
    let root = temp.join("skills");
    let id = entries()[0]["id"].as_str().unwrap();
    let preview = generate(&root, &json!({}))?;
    assert_eq!(
        preview["generated"].as_array().unwrap().len(),
        entries().len()
    );
    assert!(!temp.exists());
    let options = json!({"dryRun":false,"onlyIds":[id,"unknown"]});
    assert_eq!(generate(&root, &options)?["generated"], json!([id]));
    let dir = root.join(id);
    let path = dir.join("SKILL.md");
    let text = fs::read_to_string(&path)?;
    let custom = format!("\n{START}\nlocal edits\n{END}\n");
    fs::write(&path, format!("changed{custom}"))?;
    fs::create_dir(root.join("orphan"))?;
    let dry = generate(&root, &json!({"prune":true,"onlyIds":[]}))?;
    assert_eq!(dry["orphansDetected"], json!(["orphan"]));
    assert!(root.join("orphan").exists());
    let result = generate(&root, &json!({"prune":true,"dryRun":false,"onlyIds":[id]}))?;
    assert_eq!(result["pruned"], json!(["orphan"]));
    assert_eq!(fs::read_to_string(&path)?, text + &custom);
    assert_eq!(generate(&root, &options)?["unchanged"], json!([id]));
    #[cfg(unix)]
    {
        let outside = temp.join("outside");
        fs::write(&outside, "keep")?;
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&outside, &path)?;
        assert_eq!(generate(&root, &options)?["errors"][0]["id"], id);
        assert_eq!(fs::read_to_string(outside)?, "keep");
    }
    fs::remove_dir_all(temp)
}
