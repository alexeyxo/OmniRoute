use super::*;
use std::{
    fs,
    path::{Component, Path, PathBuf},
};
fn problem(n: u16, msg: impl AsRef<str>) -> Result<Response> {
    status(
        n,
        json!({"error":{"type":"invalid_request_error","message":msg.as_ref(),"code":if n==404{"model_not_found"}else{"bad_request"}}}),
    )
}
fn view(mut r: Value, detail: bool) -> Result<Value> {
    let mut out = json!({});
    for field in [
        "id",
        "name",
        "version",
        "description",
        "author",
        "status",
        "enabled",
        "hooks",
        "permissions",
        "installedAt",
        "updatedAt",
        "activatedAt",
        "license",
        "main",
        "source",
        "tags",
        "config",
        "configSchema",
        "pluginDir",
        "errorMessage",
    ] {
        if field == "license" && !detail {
            break;
        }
        let v = r[field].take();
        out[field] = if matches!(
            field,
            "hooks" | "tags" | "permissions" | "config" | "configSchema"
        ) && v.is_string()
        {
            serde_json::from_str(v.as_str().unwrap())?
        } else {
            v
        };
    }
    Ok(out)
}
fn directory() -> PathBuf {
    env::var_os("OMNIROUTE_PLUGINS_DIR")
        .filter(|x| !x.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".omniroute/plugins")
        })
}
fn manifest(path: &Path) -> Result<Value> {
    let file = path.join("plugin.json");
    ensure!(
        !path.is_symlink()
            && !file.is_symlink()
            && file.is_file()
            && file.metadata()?.len() < 1048576,
        "Missing or invalid plugin.json"
    );
    let m: Value = serde_json::from_slice(&fs::read(file)?)?;
    let name = m["name"].as_str().unwrap_or_default();
    let version = m["version"].as_str().unwrap_or_default();
    ensure!(
        (1..=100).contains(&name.len())
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            && version.split('.').count() == 3
            && version.split('.').all(|x| x.parse::<u32>().is_ok()),
        "Invalid plugin name or version"
    );
    let main = Path::new(m["main"].as_str().unwrap_or("index.js"));
    let mut target = path.to_owned();
    for part in main.components() {
        ensure!(matches!(part, Component::Normal(_)), "Invalid entry");
        target.push(part);
        ensure!(!target.is_symlink(), "Invalid entry")
    }
    ensure!(target.is_file(), "Entry point not found");
    ensure!(
        m.get("configSchema").is_none_or(Value::is_object)
            && m.get("hooks").is_none_or(Value::is_object),
        "Invalid manifest"
    );
    Ok(m)
}
fn register(db: &Connection, path: &Path, m: &Value) -> Result<usize> {
    let hooks = m["hooks"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| (v == true).then_some(k))
        .collect::<Vec<_>>();
    let permissions = m["requires"]
        .get("permissions")
        .cloned()
        .unwrap_or(json!([]));
    Ok(db.execute("INSERT INTO plugins(id,name,version,description,author,license,main,tags,manifest,config_schema,hooks,permissions,plugin_dir,installed_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?14,?14) ON CONFLICT(name) DO NOTHING",params![uuid::Uuid::new_v4().to_string(),m["name"].as_str(),m["version"].as_str(),m["description"].as_str(),m["author"].as_str(),m["license"].as_str().unwrap_or("MIT"),m["main"].as_str().unwrap_or("index.js"),m.get("tags").unwrap_or(&json!([])).to_string(),m.to_string(),m.get("configSchema").unwrap_or(&json!({})).to_string(),json!(hooks).to_string(),permissions.to_string(),path.to_string_lossy(),now()])?)
}
fn scan(db: &Connection, root: &Path) -> Result<Response> {
    let mut count = 0;
    let mut errors = vec![];
    if root.is_dir() && !root.is_symlink() {
        for e in fs::read_dir(root)? {
            let e = e?;
            if !e.file_type()?.is_dir() {
                continue;
            }
            match manifest(&e.path()) {
                Ok(m) => {
                    register(db, &e.path(), &m)?;
                    count += 1
                }
                Err(err) => errors
                    .push(json!({"name":e.file_name().to_string_lossy(),"error":err.to_string()})),
            }
        }
    }
    ok(json!({"discovered":count,"errors":errors}))
}
fn validate(schema: &Value, config: &Value) -> Option<String> {
    let fields = config.as_object()?;
    if fields.is_empty() {
        return None;
    }
    if schema.as_object().is_none_or(|s| s.is_empty()) {
        return Some("Plugin does not declare any configurable keys".into());
    }
    let mut errors = vec![];
    for (name, v) in fields {
        let f = &schema[name];
        match f["type"].as_str() {
            None => errors.push(format!("Unknown config key: {name}")),
            Some("string") if !v.is_string() => errors.push(format!("{name} must be a string")),
            Some("boolean") if !v.is_boolean() => errors.push(format!("{name} must be a boolean")),
            Some("number") => {
                if let Some(n) = v.as_f64() {
                    if f["min"].as_f64().is_some_and(|m| n < m) {
                        errors.push(format!("{name} must be >= {}", f["min"]))
                    }
                    if f["max"].as_f64().is_some_and(|m| n > m) {
                        errors.push(format!("{name} must be <= {}", f["max"]))
                    }
                } else {
                    errors.push(format!("{name} must be a number"))
                }
            }
            Some("select") if f["enum"].as_array().is_none_or(|l| !l.contains(v)) => {
                errors.push(format!(
                    "{name} must be one of: {}",
                    f["enum"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            }
            _ => {}
        }
    }
    (!errors.is_empty()).then(|| errors.join("; "))
}
fn copy_tree(from: &Path, to: &Path, budget: &mut u64, depth: u32) -> Result<()> {
    ensure!(depth < 24, "Plugin tree too deep");
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dest = to.join(entry.file_name());
        *budget = budget
            .checked_sub(1024)
            .ok_or_else(|| anyhow::anyhow!("Plugin too large"))?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &dest, budget, depth + 1)?
        } else {
            ensure!(kind.is_file(), "Plugin must contain only regular files");
            *budget = budget
                .checked_sub(entry.metadata()?.len())
                .ok_or_else(|| anyhow::anyhow!("Plugin too large"))?;
            fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}
fn install(db: &Connection, root: &Path, source: &str) -> Result<Response> {
    let refused = || {
        problem(
            400,
            "Plugin path must be an existing directory inside the plugin sources directory",
        )
    };
    let Some(parent) = root.parent() else {
        return refused();
    };
    let sources = parent.join("plugin-sources");
    if sources.is_symlink() || root.is_symlink() || source.contains("..") || source.is_empty() {
        return refused();
    }
    let Ok(base) = sources.canonicalize() else {
        return refused();
    };
    let candidate = base.join(source);
    let Ok(path) = candidate.canonicalize() else {
        return refused();
    };
    if path == base || !path.starts_with(&base) || !path.is_dir() || candidate.is_symlink() {
        return refused();
    }
    let failed = || problem(400, "Failed to install plugin");
    let Ok(m) = manifest(&path) else {
        return failed();
    };
    let name = m["name"].as_str().unwrap();
    let target = root.join(name);
    fs::create_dir_all(root)?;
    if target.try_exists()? || target.is_symlink() {
        return failed();
    }
    let stage = root.join(format!(".staging-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        copy_tree(&path, &stage, &mut 67108864, 0)?;
        ensure!(
            manifest(&stage)? == m && register(db, &target, &m)? == 1,
            "Manifest changed or already installed"
        );
        fs::rename(&stage, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
        return failed();
    }
    status(
        201,
        json!({"plugin":view(rows(db,"SELECT * FROM plugins WHERE name=?",[name])?.remove(0),false)?}),
    )
}
pub(super) fn handle(db: &Connection, i: &Input) -> Result<Response> {
    let root = directory();
    let name = i.param("name");
    if i.path() == "plugins/marketplace/install" {
        return marketplace(db, &root, i);
    }
    if i.path() == "plugins/scan" {
        return scan(db, &root);
    }
    if i.path() == "plugins" {
        if i.m == Method::POST {
            return install(db, &root, i.text("path"));
        }
        let s = i.query("status");
        if !matches!(s, "" | "installed" | "active" | "inactive" | "error") {
            return fail(400, "Invalid status");
        }
        let list = rows(
            db,
            "SELECT * FROM plugins WHERE ?1='' OR status=?1 ORDER BY name",
            [s],
        )?
        .into_iter()
        .map(|r| view(r, false))
        .collect::<Result<Vec<_>>>()?;
        return ok(json!({"plugins":list}));
    }
    let config = i.path().ends_with("/config");
    let Some(r) = rows(db, "SELECT * FROM plugins WHERE name=?", [name])?.pop() else {
        let msg = format!("Plugin '{name}' not found");
        return if config {
            problem(404, msg)
        } else if i.m == Method::DELETE {
            problem(400, "Failed to uninstall plugin")
        } else {
            fail(404, msg)
        };
    };
    let v = view(r, true)?;
    if config {
        if i.m == Method::GET {
            return ok(json!({"config":v["config"],"configSchema":v["configSchema"]}));
        }
        let c = &i.v["config"];
        if !c.is_object() {
            return problem(400, "Invalid request");
        }
        if let Some(err) = validate(&v["configSchema"], c) {
            return problem(400, err);
        }
        db.execute(
            "UPDATE plugins SET config=?,updated_at=? WHERE name=?",
            params![c.to_string(), now(), name],
        )?;
        return ok(json!({"success":true,"config":c}));
    }
    if i.m == Method::DELETE {
        let dir = Path::new(v["pluginDir"].as_str().unwrap_or_default());
        if dir.is_dir() {
            if root.is_symlink()
                || dir.is_symlink()
                || dir.parent() != Some(root.as_path())
                || dir.file_name().and_then(|s| s.to_str()) != Some(name)
            {
                return problem(400, "Failed to uninstall plugin");
            }
            let archive = root.parent().unwrap().join("uninstalled-plugins");
            ensure!(!archive.is_symlink(), "Unsafe archive");
            fs::create_dir_all(&archive)?;
            fs::rename(dir, archive.join(uuid::Uuid::new_v4().to_string()))?;
        }
        db.execute("DELETE FROM plugins WHERE name=?", [name])?;
        return ok(json!({"success":true,"message":format!("Plugin '{name}' uninstalled")}));
    }
    ok(json!({"plugin":v}))
}

// The release catalog ships entries without a download URL. Install only the
// bundled, version-matched assets. Never run a hook during installation.
fn marketplace(db: &Connection, root: &Path, i: &Input) -> Result<Response> {
    let name = i.text("name");
    if name.is_empty() {
        return problem(400, "Missing or invalid 'name' field");
    }
    if flags::disabled_by_default(db, "PLUGIN_MARKETPLACE_INTEGRITY_ENABLED")? {
        return problem(403, "Signed marketplace bundles are required");
    }
    let (manifest_json, code) = match name {
        "theme-manager" => (
            include_str!("../../../assets/examples/plugins/theme-manager/plugin.json"),
            include_bytes!("../../../assets/examples/plugins/theme-manager/index.mjs").as_slice(),
        ),
        "request-logger" => (
            include_str!("../../../assets/examples/plugins/request-logger/plugin.json"),
            include_bytes!("../../../assets/examples/plugins/request-logger/index.mjs").as_slice(),
        ),
        _ => return problem(404, "Plugin is not available in the bundled marketplace"),
    };
    let m: Value = serde_json::from_str(manifest_json)?;
    if m["name"] != name
        || i.v.get("version").is_some_and(|v| *v != m["version"])
        || !CATALOG["marketplace"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == name && p["version"] == m["version"])
    {
        return problem(400, "Plugin version unavailable");
    }
    let target = root.join(name);
    if root.is_symlink() || target.try_exists()? || target.is_symlink() {
        return problem(409, "Plugin already installed or unsafe path");
    }
    fs::create_dir_all(root)?;
    let stage = root.join(format!(".staging-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage)?;
    let result = (|| -> Result<()> {
        fs::write(stage.join("plugin.json"), manifest_json)?;
        fs::write(stage.join("index.mjs"), code)?;
        ensure!(
            manifest(&stage)? == m && register(db, &target, &m)? == 1,
            "Invalid or duplicate plugin"
        );
        fs::rename(&stage, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
        return problem(400, "Plugin installation failed");
    }
    status(201, json!({"name":name,"version":m["version"]}))
}
