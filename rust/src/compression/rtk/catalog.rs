use super::*;
use axum::http::StatusCode;
use std::{
    fs,
    io::{self, Write},
    path::Path,
    sync::Mutex,
};

const TOML: &str = "rtk-toml-v1";
const JSON: &str = "omniroute-json";
const FAILED: &str = "one or more inline tests failed";
const CONFLICT: &str = "filters.toml already exists; confirm overwrite to replace it";
const UNTRUSTED: &str = "Project RTK filters are untrusted and were skipped";
const CHANGED: &str = "Project RTK filters changed after trust and were skipped";

fn json_pack(content: &str) -> Result<Vec<Value>, String> {
    let input: Value =
        serde_json::from_str(content).map_err(|_| "Invalid JSON syntax".to_owned())?;
    let pack = input
        .as_array()
        .map_or(std::slice::from_ref(&input), Vec::as_slice);
    pack.iter()
        .map(|entry| {
            validate::json(entry)?;
            let name = entry.get("label").unwrap_or(&entry["name"]);
            let types = entry
                .get("commandTypes")
                .unwrap_or(&entry["match"]["outputTypes"]);
            Ok(
                json!({"id":entry["id"],"name":name,"description":string(&entry["description"]),
            "commandTypes":entries(types),"category":entry["category"],
            "priority":entry["priority"].as_f64().unwrap_or(50.) as i64,"definition":entry}),
            )
        })
        .collect()
}

fn project_hash(dir: &Path, format: &str) -> Option<String> {
    let trust: Value = serde_json::from_slice(&fs::read(dir.join("trust.json")).ok()?).ok()?;
    let hash = if format == TOML {
        trust["filtersTomlSha256"].as_str()
    } else {
        trust["filtersSha256"]
            .as_str()
            .or_else(|| trust["trustedFiltersSha256"].as_str())
    };
    hash.filter(|s| !s.is_empty()).map(str::to_owned)
}

fn load(project: &Path, data: &Path, trust_project: bool) -> (Vec<Value>, Vec<Value>) {
    let mut filters = vec![];
    let mut diagnostics = vec![];
    // Custom files have precedence over lower layers even if their priority
    // number is smaller. Equal ids can exist in more than one layer.
    for (source, dir) in [("project", project), ("global", data)] {
        for (format, name) in [(TOML, "filters.toml"), (JSON, "filters.json")] {
            let path = dir.join(name);
            if !path.exists() {
                continue;
            }
            let mut warn = |message: &str| {
                diagnostics.push(json!({
                    "source":source,"format":format,"path":path,"level":"warning","message":message
                }))
            };
            let trusted = trust_project
                || source == "global"
                || std::env::var("OMNIROUTE_RTK_TRUST_PROJECT_FILTERS").as_deref() == Ok("1");
            let hash = if trusted {
                None
            } else {
                project_hash(dir, format)
            };
            if !trusted && hash.is_none() {
                warn(UNTRUSTED);
                continue;
            }
            let content = match fs::read_to_string(&path) {
                Ok(content) => content,
                Err(e) => {
                    warn(&format!("Invalid custom RTK filter skipped: {e}"));
                    continue;
                }
            };
            if hash.is_some_and(|h| h != digest(&content)) {
                warn(CHANGED);
                continue;
            }
            let parsed = if format == TOML {
                document::parse(&content).and_then(|(result, doc)| {
                    if result["passed"] != true {
                        return Err(FAILED.to_owned());
                    }
                    for message in entries(&result["warnings"]) {
                        warn(string(message))
                    }
                    Ok(entries(&result["filters"])
                        .iter()
                        .map(|f| {
                            json!({
                                "id":f["id"],"name":f["id"],"description":f["description"],
                                "priority":50,"category":f["category"],"commandTypes":[],
                                "definition":doc["filters"][string(&f["id"])]
                            })
                        })
                        .collect())
                })
            } else {
                json_pack(&content)
            };
            match parsed {
                Ok(mut pack) => {
                    pack.sort_by(|a, b| {
                        b["priority"]
                            .as_i64()
                            .cmp(&a["priority"].as_i64())
                            .then_with(|| COLLATOR.compare(string(&a["id"]), string(&b["id"])))
                    });
                    for mut f in pack {
                        f["source"] = json!(source);
                        f["sourceFormat"] = json!(format);
                        filters.push(f)
                    }
                }
                Err(message) => warn(&format!("Invalid custom RTK filter skipped: {message}")),
            }
        }
    }
    (filters, diagnostics)
}

pub(super) fn custom(data: &Path, config: &Value) -> Vec<Value> {
    if config["customFiltersEnabled"] == false {
        return vec![];
    }
    let Ok(cwd) = std::env::current_dir() else {
        return vec![];
    };
    load(
        &cwd.join(".rtk"),
        &data.join("rtk"),
        config["trustProjectFilters"] == true,
    )
    .0
}

fn catalog(project: &Path, data: &Path) -> Value {
    let (mut filters, diagnostics) = load(project, data, false);
    for f in &mut filters {
        f.as_object_mut().unwrap().remove("definition");
    }
    filters.extend_from_slice(entries(&RTK["builtin"]));
    json!({"filters":filters,"diagnostics":diagnostics})
}

pub(in crate::compression) async fn filters(State(app): State<App>) -> Response {
    let Some(server) = &app.server else {
        return unsupported();
    };
    let data = server.data.join("rtk");
    let Ok(project) = std::env::current_dir() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    match tokio::task::spawn_blocking(move || catalog(&project.join(".rtk"), &data)).await {
        Ok(v) => Json(v).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn write_file(dir: &Path, name: &str, bytes: &[u8], replace: bool) -> io::Result<()> {
    let dest = dir.join(name);
    let tmp = dir.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // A second install must not replace a file created after our check.
        if replace {
            fs::rename(&tmp, &dest)
        } else {
            fs::hard_link(&tmp, &dest)
        }
    })();
    let _ = fs::remove_file(tmp);
    result
}

fn install(dir: &Path, content: &str, overwrite: bool) -> io::Result<bool> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK
        .lock()
        .map_err(|_| io::Error::other("RTK installation unavailable"))?;
    fs::create_dir_all(dir)?;
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("Invalid RTK directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let target = dir.join("filters.toml");
    let exists = target.try_exists()?;
    if exists {
        if !overwrite {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if !fs::symlink_metadata(&target)?.is_file() {
            return Err(io::Error::other("Invalid RTK file"));
        }
        write_file(dir, "filters.toml.bak", &fs::read(&target)?, true)?;
    }
    write_file(dir, "filters.toml", content.as_bytes(), exists)?;
    Ok(exists)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    action: String,
    content: String,
    #[serde(default)]
    overwrite: bool,
}
fn bad(message: &str) -> Response {
    (StatusCode::BAD_REQUEST,Json(json!({"error":{"message":message,"type":"invalid_request_error","code":"bad_request"}}))).into_response()
}
fn failure() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":{"message":"Failed to process RTK TOML filter import","type":"server_error","code":"internal_server_error"}}))).into_response()
}
fn process(dir: &Path, request: Import) -> Response {
    let mut result = match document::parse(&request.content) {
        Ok((v, _)) => v,
        Err(m) => return bad(&m),
    };
    if request.action == "install" {
        if result["passed"] != true {
            return bad(FAILED);
        }
        match install(dir, &request.content, request.overwrite) {
            Ok(backup) => {
                result["installedPath"] = json!("rtk/filters.toml");
                result["backupCreated"] = json!(backup);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return bad(CONFLICT),
            Err(_) => return failure(),
        }
    }
    Json(result).into_response()
}
pub(in crate::compression) async fn import(State(app): State<App>, body: Bytes) -> Response {
    let Some(server) = &app.server else {
        return unsupported();
    };
    let Ok(raw) = serde_json::from_slice::<Value>(&body) else {
        return bad("Invalid JSON body");
    };
    let request = match serde_json::from_value::<Import>(raw) {
        Ok(v)
            if matches!(v.action.as_str(), "validate" | "install")
                && !v.content.is_empty()
                && v.content.encode_utf16().count() <= document::MAX_BYTES =>
        {
            v
        }
        _ => return bad("Invalid RTK TOML import request"),
    };
    let dir = server.data.join("rtk");
    tokio::task::spawn_blocking(move || process(&dir, request))
        .await
        .unwrap_or_else(|_| failure())
}
