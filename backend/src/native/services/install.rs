//! Install from fixed package coordinates in a private staging directory.
//! Never execute package lifecycle scripts or a command supplied by the request.
use super::*;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::{fs, process::Command};
const PIN: &str = "1.14.1";
fn version(s: &str) -> bool {
    s.len() <= 128
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}
async fn npm(dir: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("npm");
    cmd.args(args)
        .env_remove("NODE_OPTIONS")
        .env("npm_config_ignore_scripts", "true")
        .current_dir(dir)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    let out = tokio::time::timeout(Duration::from_secs(180), cmd.output()).await??;
    ensure!(out.status.success(), "npm failed");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}
pub(super) async fn latest(spec: &Spec, dir: &Path) -> Result<String> {
    let tag = match spec.id {
        "singbox" => PIN.to_owned(),
        "cliproxy" => {
            let bytes = versions::download(
                "https://api.github.com/repos/router-for-me/CLIProxyAPI/releases/latest".into(),
                2_000_000,
            )
            .await?;
            let release: Value = serde_json::from_slice(&bytes)?;
            release["tag_name"]
                .as_str()
                .unwrap_or_default()
                .trim_start_matches('v')
                .into()
        }
        _ => npm(dir, &["view", spec.package, "version"]).await?,
    };
    ensure!(version(&tag), "Invalid release");
    Ok(tag)
}
async fn singbox(stage: &Path, ver: &str) -> Result<()> {
    ensure!(ver == PIN, "No pinned checksum");
    let (platform, digest) = match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => (
            "darwin-arm64",
            "b9024642ef7b4848252df5469b7f60ef3c18bb5e217a16a0934f0174f8ad11b4",
        ),
        ("macos", "x86_64") => (
            "darwin-amd64",
            "b34381b047106fe84895df14f7aaae06f3182130b728006944deb0d59d8590c3",
        ),
        ("linux", "aarch64") => (
            "linux-arm64",
            "6060b42fa84c5dcaeae1799af7f61b0f1ae4855d9d5ddc9e02baba17154b3ae2",
        ),
        ("linux", "x86_64") => (
            "linux-amd64",
            "12cb2816b52febb356f6a885b740cc8758c3f30b8ae0ca8edba80f0d2d35343f",
        ),
        _ => anyhow::bail!("Unsupported platform"),
    };
    let bytes=versions::download(format!("https://github.com/SagerNet/sing-box/releases/download/v{ver}/sing-box-{ver}-{platform}.tar.gz"),100*1024*1024).await?;
    let binary = tokio::task::spawn_blocking(move || {
        // Only the isolated cargo-test server can use the inert local fixture.
        #[cfg(test)]
        let fixture = std::env::var_os("FIXTURE_ORIGIN")
            .and_then(|_| std::env::var("SINGBOX_TEST_SHA256").ok());
        #[cfg(test)]
        let digest = fixture.as_deref().unwrap_or(digest);
        versions::unpack(bytes, digest, &["sing-box"])
    })
    .await??;
    let file = stage.join("sing-box");
    fs::write(&file, binary).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(file, std::fs::Permissions::from_mode(0o700)).await?;
    }
    Ok(())
}
async fn prepare(spec: &Spec, stage: &Path, ver: &str) -> Result<(String, Vec<&'static str>)> {
    match spec.id {
        "cliproxy" => {
            let bin = versions::install(stage.to_path_buf(), ver).await?;
            fs::rename(bin, stage.join(spec.entry)).await?;
            Ok((ver.into(), vec![spec.entry]))
        }
        "singbox" => {
            singbox(stage, ver).await?;
            fs::write(
                stage.join("package.json"),
                serde_json::to_vec_pretty(&json!({
                    "name":"omniroute-singbox-host","version":ver,"private":true
                }))?,
            )
            .await?;
            let mut files = vec![spec.entry, "package.json"];
            let config = stage.parent().unwrap().join("config.json");
            ensure!(!config.is_symlink(), "Symlinked service configuration");
            if !config.try_exists()? {
                let config = json!({
                    "log":{"level":"warn","timestamp":true},
                    "inbounds":[
                        {"type":"mixed","tag":"mixed-in","listen":"127.0.0.1","listen_port":spec.port+1}
                    ],
                    "outbounds":[{"type":"direct","tag":"direct"}]
                });
                fs::write(
                    stage.join("config.json"),
                    serde_json::to_vec_pretty(&config)?,
                )
                .await?;
                files.push("config.json");
            }
            Ok((ver.into(), files))
        }
        _ => {
            fs::write(stage.join("package.json"), br#"{"private":true}"#).await?;
            let pkg = format!("{}@{ver}", spec.package);
            let mut args = vec![
                "install",
                "--ignore-scripts",
                "--no-audit",
                "--no-fund",
                "--no-save",
                "--package-lock=false",
                "--",
                &pkg,
            ];
            let mut files = vec!["node_modules"];
            if spec.id == "llmlingua" {
                args.extend(["@huggingface/transformers", "js-tiktoken"]);
                fs::write(stage.join("server.mjs"), include_str!("llmlingua.mjs")).await?;
                files.push("server.mjs");
            }
            npm(stage, &args).await?;
            let raw = fs::read(
                stage
                    .join("node_modules")
                    .join(spec.package)
                    .join("package.json"),
            )
            .await?;
            let metadata: Value = serde_json::from_slice(&raw)?;
            let installed = metadata["version"].as_str().unwrap_or_default();
            ensure!(
                version(installed) && metadata["name"] == spec.package,
                "Invalid package"
            );
            ensure!(
                stage.join(spec.entry).canonicalize()?.starts_with(stage),
                "Missing entry"
            );
            Ok((installed.into(), files))
        }
    }
}
struct Swap {
    root: PathBuf,
    stage: PathBuf,
    changed: Vec<&'static str>,
    commit: bool,
}
impl Swap {
    fn replace(&mut self, key: &'static str) -> Result<()> {
        let target = self.root.join(key);
        ensure!(!target.is_symlink(), "Symlinked target");
        if target.exists() {
            std::fs::rename(&target, self.stage.join(format!("old-{key}")))?;
        }
        self.changed.push(key);
        std::fs::rename(self.stage.join(key), target)?;
        Ok(())
    }
}
impl Drop for Swap {
    fn drop(&mut self) {
        if !self.commit {
            for key in self.changed.iter().rev() {
                let dest = self.root.join(key);
                if dest.exists() && std::fs::rename(&dest, self.stage.join(key)).is_err() {
                    return;
                }
                let old = self.stage.join(format!("old-{key}"));
                if old.exists() && std::fs::rename(old, dest).is_err() {
                    return;
                }
            }
        }
        let stage = self.stage.clone();
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_dir_all(stage);
        });
    }
}
pub(super) async fn run(app: &App, i: usize, update: bool, version: &str) -> Result<Value> {
    let now = std::time::Instant::now();
    let server = app.server.as_ref().unwrap();
    let spec = &SERVICES[i];
    let mut slot = server.services.slots[i].lock().await;
    slot.reap()?;
    let data = server.data.canonicalize()?;
    let dir = launch::local_dir(
        &data,
        &if spec.id == "cliproxy" {
            "bin".to_string()
        } else {
            format!("services/{}", spec.id)
        },
    )?;
    let old = spec.version(&data).or(app
        .store
        .run(move |db| {
            Ok(db
                .query_row(
                    "SELECT installed_version FROM version_manager WHERE tool=?",
                    [spec.id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
        .await?);
    let stage = dir.join(format!(".install-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage).await?;
    let mut swap = Swap {
        root: dir.clone(),
        stage,
        changed: vec![],
        commit: false,
    };
    let ver = if version == "latest" {
        latest(spec, &swap.stage).await?
    } else {
        version.to_owned()
    };
    if update && old.as_ref() == Some(&ver) && dir.join(spec.entry).is_file() {
        return Ok(json!({"updated":false,"installedVersion":old,"latestVersion":ver}));
    }
    let (installed, files) = prepare(spec, &swap.stage, &ver).await?;
    let running = slot.running();
    if running {
        slot.stop().await?
    }
    let result = async {
        for file in files {
            swap.replace(file)?;
        }
        let path = dir.join(spec.entry);
        let current = installed.clone();
        app.store.run(move |db| {
            let sql = "INSERT INTO version_manager(tool,installed_version,binary_path,status,port)
                VALUES(?,?,?,?,?) ON CONFLICT(tool) DO UPDATE SET
                status=excluded.status,installed_version=excluded.installed_version,
                binary_path=excluded.binary_path,error_message=NULL,pid=NULL,updated_at=datetime('now')";
            db.execute(sql,params![spec.id,current,path.to_string_lossy(),if matches!(spec.id,"cliproxy"|"singbox") {"stopped"}else{"installed"},spec.port()])?;
            Ok(())
        }).await?;
        swap.commit = true;
        Ok::<_,anyhow::Error>(())
    }.await;
    drop(swap);
    slot.seen = false;
    slot.error = None;
    if running {
        if slot.start(app, i, spec).await.is_err() {
            slot.seen = true;
            slot.error = Some("Service restart failed".into());
        }
        slot.persist(app, spec).await?;
    }
    result?;
    Ok(if update {
        json!({"updated":true,"oldVersion":old,"newVersion":installed})
    } else {
        json!({"ok":true,"installedVersion":installed,"installPath":dir,"durationMs":now.elapsed().as_millis()})
    })
}
pub(super) async fn handle(
    app: App,
    i: usize,
    update: bool,
    h: HeaderMap,
    b: axum::body::Bytes,
) -> Response {
    if !auth::valid(&app, &h) {
        return denied();
    }
    let data = if b.is_empty() || update {
        json!({})
    } else {
        let Ok(v) = serde_json::from_slice::<Value>(&b) else {
            return service_error(StatusCode::BAD_REQUEST, "Invalid JSON body");
        };
        v
    };
    let ver = data
        .get("version")
        .map_or("latest", |v| v.as_str().unwrap_or_default());
    if !data.is_object() || !version(ver) {
        return service_error(
            StatusCode::BAD_REQUEST,
            "Invalid version: only letters, digits and . _ + - are allowed",
        );
    }
    let v = ver.to_string();
    match tokio::spawn(async move { run(&app, i, update, &v).await }).await {
        Ok(Ok(value)) => Json(value).into_response(),
        _ => service_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Service installation failed",
        ),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions_are_not_paths() {
        for s in ["-g", "file:/bad", "../a", "a@b", "a b"] {
            assert!(!version(s))
        }
        assert!(version("1.2.3-beta.2"))
    }
}
