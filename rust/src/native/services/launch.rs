//! Only launch the installed entrypoint for the selected service. An imported
//! version_manager record cannot supply a command, arguments or a PID to kill.
use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

pub(super) struct Spec {
    pub id: &'static str,
    pub title: &'static str,
    pub port: u16,
    port_env: &'static str,
    pub entry: &'static str,
    pub package: &'static str,
    pub health: &'static str,
    pub prefix: &'static str,
}
impl Spec {
    pub fn port(&self) -> u16 {
        env::var(self.port_env)
            .ok()
            .and_then(|p| p.parse().ok())
            .filter(|&n| n != 0)
            .unwrap_or(self.port)
    }
    pub fn version(&self, data: &Path) -> Option<String> {
        let root = data.join("services").join(self.id);
        let file = if self.id == "singbox" {
            root.join("package.json")
        } else if self.package.is_empty() {
            return None;
        } else {
            root.join("node_modules")
                .join(self.package)
                .join("package.json")
        };
        if file.is_symlink() {
            return None;
        }
        if fs::metadata(&file).ok()?.len() > 1024 * 1024 {
            return None;
        }
        let map: Value = serde_json::from_slice(&fs::read(&file).ok()?).ok()?;
        map["version"].as_str().map(str::to_owned)
    }
}
macro_rules! service {
    ($id:literal,$title:literal,$port:literal,$var:literal,$entry:literal,$package:literal,$health:literal,$prefix:literal) => {
        Spec {
            id: $id,
            title: $title,
            port: $port,
            port_env: $var,
            entry: $entry,
            package: $package,
            health: $health,
            prefix: $prefix,
        }
    };
}
pub(super) static SERVICES: [Spec; 8] = [
    service!(
        "9router",
        "9router",
        20130,
        "NINEROUTER_PORT",
        "node_modules/9router/app/server.js",
        "9router",
        "/api/health",
        "nr"
    ),
    service!(
        "bifrost",
        "Bifrost",
        8080,
        "BIFROST_PORT",
        "node_modules/@maximhq/bifrost/bin.js",
        "@maximhq/bifrost",
        "/v1/models",
        ""
    ),
    service!(
        "cliproxy",
        "CLIProxyAPI",
        8317,
        "CLIPROXYAPI_PORT",
        "cliproxyapi",
        "",
        "/healthz",
        "cp"
    ),
    service!(
        "dario",
        "Dario",
        3456,
        "DARIO_PORT",
        "node_modules/@askalf/dario/dist/cli.js",
        "@askalf/dario",
        "/health",
        "da"
    ),
    service!(
        "llmlingua",
        "LLMLingua",
        20135,
        "LLMLINGUA_PORT",
        "server.mjs",
        "@atjsh/llmlingua-2",
        "/health",
        ""
    ),
    service!(
        "mux",
        "Mux",
        8322,
        "MUX_SERVICE_PORT",
        "node_modules/mux/dist/cli/index.js",
        "mux",
        "/health",
        "mx"
    ),
    service!(
        "openwa",
        "open-wa",
        8323,
        "OPENWA_SERVICE_PORT",
        "node_modules/@open-wa/wa-automate/bin/server.js",
        "@open-wa/wa-automate",
        "/api-docs/",
        "ow"
    ),
    service!(
        "singbox",
        "sing-box",
        20140,
        "SINGBOX_PORT",
        "sing-box",
        "",
        "/",
        ""
    ),
];
pub(super) fn local_dir(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut dir = root.to_owned();
    for part in rel.split('/') {
        dir.push(part);
        ensure!(!dir.is_symlink(), "Unexpected service directory link");
        if !dir.exists() {
            fs::create_dir(&dir)?
        }
    }
    Ok(dir)
}
pub(super) fn command(data: &Path, spec: &Spec, key: &str) -> Result<Command> {
    let data = data.canonicalize()?;
    let dir = local_dir(&data, &format!("services/{}", spec.id))?;
    let base = if spec.id == "cliproxy" {
        data.join("bin")
    } else {
        dir.clone()
    };
    ensure!(!base.is_symlink(), "Unexpected service directory link");
    let native = matches!(spec.id, "cliproxy" | "singbox");
    let mut path = base.join(spec.entry);
    if native && cfg!(windows) {
        path.set_extension("exe");
    }
    let file = path.canonicalize()?;
    ensure!(
        file.starts_with(&base) && file.is_file(),
        "Invalid service entry point"
    );
    let mut cmd = if native {
        Command::new(&file)
    } else {
        Command::new("node")
    };
    cmd.current_dir(&dir)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Child tools should not inherit gateway credentials or database paths.
    cmd.env_clear();
    for k in [
        "PATH",
        "HOME",
        "USERPROFILE",
        "SystemRoot",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
        "LC_ALL",
        "NODE_EXTRA_CA_CERTS",
    ] {
        if let Some(value) = env::var_os(k) {
            cmd.env(k, value);
        }
    }
    let port = spec.port().to_string();
    let bind = "127.0.0.1";
    match spec.id {
        "9router" => {
            let parent = file.parent().unwrap();
            cmd.current_dir(parent)
                .arg("--max-old-space-size=6144")
                .arg(&file)
                .env("PORT", &port)
                .env("HOSTNAME", bind)
                .env("API_KEY_SECRET", key)
                .env("DATA_DIR", local_dir(&dir, "data")?)
                .env("NODE_ENV", "production")
                .env("NODE_PATH", parent.join("node_modules"))
                .env("DISABLE_MITM", "true")
                .env("DISABLE_TUNNEL", "true");
        }
        "bifrost" => {
            cmd.arg(&file)
                .args(["-port", &port, "-host", bind, "-app-dir"])
                .arg(&dir)
                .args(["-log-level", "warn"])
                .env("XDG_CACHE_HOME", dir.join(".cache"));
            if let Some(v) = spec.version(&data) {
                cmd.env("BIFROST_TRANSPORT_VERSION", v);
            }
        }
        "cliproxy" => {
            let config = dir.join("config.yaml");
            ensure!(!config.is_symlink(), "Unexpected service config link");
            if !config.exists() {
                use std::io::Write;
                fs::File::create_new(&config)?.write_all(
                    format!("port: {port}\nhost: {bind}\nlog_level: warn\n").as_bytes(),
                )?;
            }
            cmd.arg("--config")
                .arg(config)
                .env("MANAGEMENT_PASSWORD", key);
        }
        "dario" => {
            let home = local_dir(&dir, "home")?;
            cmd.arg(file)
                .args(["proxy", "--host", bind, "--port", &port])
                .env("NODE_ENV", "production")
                .env("HOME", &home)
                .env("USERPROFILE", home)
                .env("DARIO_HOST", bind)
                .env("DARIO_PORT", port)
                .env("DARIO_ADMIN", "1")
                .env("DARIO_ADMIN_TOKEN", key)
                .env("DARIO_NO_BUN", "1")
                .env("DARIO_QUIET_TLS", "1");
        }
        "llmlingua" => {
            cmd.arg(file).env("PORT", port).env(
                "LLMLINGUA_MODEL",
                env::var("LLMLINGUA_MODEL")
                    .unwrap_or_else(|_| "atjsh/llmlingua-2-js-tinybert-meetingbank".into()),
            );
        }
        "mux" => {
            cmd.arg(file)
                .args(["server", "--host", bind, "--port", &port])
                .env("NODE_ENV", "production")
                .env("MUX_ROOT", local_dir(&dir, "data")?)
                .env("MUX_SERVER_AUTH_TOKEN", key);
        }
        "openwa" => {
            local_dir(&dir, "data")?;
            cmd.arg(file)
                .args([
                    "--port",
                    &port,
                    "--host",
                    bind,
                    "--session-data-path",
                    "data",
                ])
                .env("NODE_ENV", "production")
                .env("WA_KEY", key);
        }
        "singbox" => {
            cmd.args(["run", "-c"])
                .arg(dir.join("config.json"))
                .env("SINGBOX_PORT", port);
        }
        _ => unreachable!(),
    }
    Ok(cmd)
}
