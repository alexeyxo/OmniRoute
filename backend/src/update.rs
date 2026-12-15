// Updates are operator-pinned native distributions. The HTTP request cannot
// choose a URL, executable, checksum, destination or command line.
use super::*;
use anyhow::Context;
use axum::http::{HeaderMap, Method};
use semver::Version;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

pub enum Shutdown {
    Stop,
    Restart,
    Update(Installed),
}
pub struct Prepared {
    root: PathBuf,
    stage: PathBuf,
}
impl Drop for Prepared {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.stage);
    }
}
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const ENTRIES: &[&str] = &[
    "omniroute",
    "dashboard",
    "README.md",
    "LICENSE",
    "routes.csv",
    "methods.csv",
    "example.json",
];
struct Release {
    path: PathBuf,
    root: PathBuf,
    sha: String,
    version: Version,
}
impl Release {
    fn portable() -> bool {
        env::current_exe().ok().is_some_and(|exe| {
            exe.file_name().is_some_and(|n| n == "omniroute")
                && exe
                    .parent()
                    .is_some_and(|root| root.join("dashboard/index.html").is_file())
                && env::var_os("OMNIROUTE_UI").is_none()
        })
    }
    fn configured() -> Result<Self> {
        ensure!(cfg!(unix), "Native replacement requires Unix");
        let exe = env::current_exe()?;
        let root = exe
            .parent()
            .context("Missing installation directory")?
            .to_owned();
        ensure!(
            Self::portable(),
            "Automatic updates are unavailable in this source installation"
        );
        let path = PathBuf::from(
            env::var_os("OMNIROUTE_UPDATE_PACKAGE").context("Set OMNIROUTE_UPDATE_PACKAGE")?,
        );
        ensure!(
            path.is_absolute() && path.is_file(),
            "Expected an absolute path to a native release"
        );
        let sha = env::var("OMNIROUTE_UPDATE_SHA256")
            .context("Missing update checksum")?
            .to_lowercase();
        ensure!(
            sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid update checksum"
        );
        let version = Version::parse(
            &env::var("OMNIROUTE_UPDATE_VERSION").context("Missing update version")?,
        )?;
        Ok(Self {
            root,
            path,
            sha,
            version,
        })
    }
    fn newer(&self) -> bool {
        self.version
            .cmp_precedence(&Version::parse(CURRENT).unwrap())
            .is_gt()
    }
    fn prepare(self) -> Result<Prepared> {
        ensure!(self.newer(), "The candidate version is not newer");
        let mut data = vec![];
        const LIMIT: u64 = 128 * 1024 * 1024;
        fs::File::open(self.path)?
            .take(LIMIT + 1)
            .read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 <= LIMIT && hex::encode(Sha256::digest(&data)) == self.sha,
            "Package checksum or size mismatch"
        );
        let stage = self
            .root
            .join(format!(".omniroute-stage-{}", uuid::Uuid::new_v4()));
        private_dir(&stage)?;
        let prepared = Prepared {
            root: self.root,
            stage,
        };
        let decoder = flate2::read::GzDecoder::new(data.as_slice());
        let mut archive = tar::Archive::new(decoder.take(512 * 1024 * 1024));
        let mut total = 0u64;
        for (n, item) in archive.entries()?.enumerate() {
            let mut item = item?;
            let path = item.path()?.to_path_buf();
            ensure!(
                n < 20000
                    && path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && (path.starts_with("dashboard")
                        || ENTRIES.iter().any(|name| path == Path::new(name))),
                "Unexpected archive member"
            );
            let dest = prepared.stage.join(&path);
            let kind = item.header().entry_type();
            if kind.is_dir() {
                ensure!(path.starts_with("dashboard"), "Invalid folder");
                fs::create_dir_all(&dest)?;
                continue;
            }
            ensure!(kind.is_file(), "Unsupported archive member");
            total = total.checked_add(item.size()).context("Integer overflow")?;
            ensure!(total <= 512 * 1024 * 1024, "Expanded package too large");
            fs::create_dir_all(dest.parent().unwrap())?;
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&dest)?;
            let size = std::io::copy(&mut item, &mut file)?;
            ensure!(size == item.size(), "Truncated file");
            file.sync_all()?;
        }
        let exe = prepared.stage.join("omniroute");
        ensure!(
            exe.is_file() && prepared.stage.join("dashboard/index.html").is_file(),
            "Incomplete distribution"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
        }
        let check = Command::new(exe).env_clear().arg("--version").output()?;
        ensure!(
            check.status.success()
                && String::from_utf8(check.stdout)?.trim() == format!("omniroute {}", self.version),
            "Package version mismatch"
        );
        Ok(prepared)
    }
}
fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}
// Until exec replaces the process, abandoning the pending restart must restore
// the previous distribution (including cancellation during spawn_blocking).
pub struct Installed {
    prepared: Prepared,
    backup: PathBuf,
    moves: Vec<(PathBuf, PathBuf)>,
}
impl Prepared {
    fn install(self) -> Result<Installed> {
        let backup = self
            .root
            .join(format!(".omniroute-previous-{}", uuid::Uuid::new_v4()));
        private_dir(&backup)?;
        let mut change = Installed {
            prepared: self,
            backup,
            moves: Vec::new(),
        };
        for name in ENTRIES {
            let target = change.prepared.root.join(name);
            let source = change.prepared.stage.join(name);
            if !source.try_exists()? {
                continue;
            }
            if target.try_exists()? {
                let old = change.backup.join(name);
                fs::rename(&target, &old)?;
                change.moves.push((old, target.clone()));
            }
            fs::rename(&source, &target)?;
            change.moves.push((target, source));
        }
        Ok(change)
    }
}
impl Drop for Installed {
    fn drop(&mut self) {
        if !self.prepared.stage.exists()
            && let Err(e) = private_dir(&self.prepared.stage)
        {
            eprintln!(
                "Could not prepare rollback: {e}. Backup retained at {}",
                self.backup.display()
            );
            return;
        }
        for (from, to) in self.moves.iter().rev() {
            if let Err(e) = fs::rename(from, to) {
                eprintln!(
                    "Rollback failed: {e}. Backup retained at {}",
                    self.backup.display()
                );
                return;
            }
        }
        let _ = fs::remove_dir(&self.backup);
    }
}
impl Installed {
    pub fn activate(self, port: u16) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            eprintln!("Previous release retained in {}", self.backup.display());
            let _ = fs::remove_dir(&self.prepared.stage);
            // A successful exec does not run Drop. On an error, Drop rolls back.
            Err(Command::new(self.prepared.root.join("omniroute"))
                .arg("--server")
                .env("API_PORT", port.to_string())
                .exec()
                .into())
        }
        #[cfg(not(unix))]
        anyhow::bail!("Unsupported platform")
    }
}
pub async fn handle(State(app): State<App>, method: Method, headers: HeaderMap) -> Response {
    if !auth::valid(&app, &headers) {
        return error(StatusCode::UNAUTHORIZED, "Sign in before updating");
    }
    let release = Release::configured();
    if method == Method::GET {
        let latest = release
            .as_ref()
            .map(|r| r.version.to_string())
            .unwrap_or_else(|_| "unavailable".into());
        return Json(json!({"installedVersion":null,"restartRequired":false,"updateCheckDisabled":release.is_err(),"manualUpdateCommand":null,"news":null,"releaseChannel":"latest","channels":{"latest":latest},"current":CURRENT,"latest":latest,"channel":if Release::portable(){"rust"}else{"source"},"autoUpdateSupported":release.is_ok(),"updateAvailable":release.as_ref().is_ok_and(|r|r.newer()),"autoUpdateError":release.err().map(|e|e.to_string())})).into_response();
    }
    let fail = |status: StatusCode, message: String| {
        (
            status,
            Json(json!({"success":false,"error":message,"current":CURRENT})),
        )
            .into_response()
    };
    let release = match release {
        Err(_) if env::var_os("OMNIROUTE_UPDATE_PACKAGE").is_none() => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"success":false,"error":"Update source unavailable"})),
            )
                .into_response();
        }
        Err(e) => return fail(StatusCode::BAD_REQUEST, e.to_string()),
        Ok(v) if !v.newer() => return Json(json!({"success":false,"current":CURRENT,"latest":v.version.to_string(),"error":format!("Already on latest version ({CURRENT})")})).into_response(),
        Ok(v) => v,
    };
    let server = app.server.as_ref().unwrap();
    let Ok(_guard) = server.update_lock.try_lock() else {
        return fail(StatusCode::CONFLICT, "Update in progress".into());
    };
    let version = release.version.to_string();
    if server.shutdown.borrow().is_some() {
        return fail(StatusCode::CONFLICT, "Shutdown in progress".into());
    }
    let installed = match tokio::task::spawn_blocking(move || release.prepare()?.install()).await {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return fail(StatusCode::BAD_REQUEST, e.to_string()),
        Err(e) => return internal(e.into()),
    };
    if !server.shutdown.send_if_modified(|s| {
        if s.is_some() {
            return false;
        }
        *s = Some(Shutdown::Update(installed));
        true
    }) {
        return fail(StatusCode::CONFLICT, "Shutdown in progress".into());
    }
    // Explicit JSON clients can poll after handoff. The dashboard reads
    // data-prefixed lines and uses the complete event to finish the update.
    if headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|accept| {
            accept.split(',').next().is_some_and(|s| {
                s.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
        })
    {
        return Json(json!({"success":true,"message":"Native package installed. Restarting.","channel":"rust","from":CURRENT,"to":version,"latest":version})).into_response();
    }
    let events = [
        json!({"step":"install","status":"done","message":"Native package verified and installed."}),
        json!({"step":"restart","status":"running","message":"Restarting service..."}),
        json!({"step":"complete","status":"done","from":CURRENT,"to":version,"message":format!("Update to v{version} complete!")}),
    ];
    let frames = futures_util::stream::iter(
        events
            .into_iter()
            .map(|event| Ok::<_, std::convert::Infallible>(format!("data: {event}\n\n"))),
    );
    (
        [
            ("content-type", "text/event-stream"),
            ("cache-control", "no-cache"),
        ],
        axum::body::Body::from_stream(frames),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn abandoned_install_restores_old_files_and_removes_new_entries() -> Result<()> {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        private_dir(&root)?;
        let stage = root.join("staging");
        private_dir(&stage)?;
        fs::write(root.join("omniroute"), "old")?;
        fs::write(stage.join("omniroute"), "new")?;
        fs::write(stage.join("LICENSE"), "new license")?;
        let pending = Prepared {
            root: root.clone(),
            stage,
        }
        .install()?;
        assert_eq!(fs::read_to_string(root.join("omniroute"))?, "new");
        drop(pending);
        assert_eq!(fs::read_to_string(root.join("omniroute"))?, "old");
        assert_eq!(fs::read_dir(&root)?.count(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
