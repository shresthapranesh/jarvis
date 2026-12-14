//! Process configuration, resolved the way `core/config.py` resolves it, so
//! the `jarvis` SDK in the agent's commands and the server agree on which
//! database they share.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub struct Config {
    /// Where the server listens: the port the frontend, the vite proxy and
    /// the `jarvis` SDK (`JARVIS_API_URL`) use.
    pub bind: SocketAddr,
    pub db_path: PathBuf,
    /// Where artifact files live (`AppConfig.artifacts_dir`).
    pub artifacts_dir: PathBuf,
    /// LangGraph's database (`AppConfig.checkpoints_db`): its store is
    /// copied into `kv_store` once (`schema::import_store_once`).
    pub checkpoints_db: PathBuf,
    /// The built SPA (`static/dist` under the app), when it exists.
    pub static_dir: Option<PathBuf>,
    /// The jarvis checkout: on the agent's commands' `PYTHONPATH`.
    pub app_dir: PathBuf,
    /// Where jarvis's interpreter would be (`python_path`): its venv goes on
    /// the agent's commands' `PATH`. Whether it runs is `python()`'s.
    pub python: PathBuf,
    /// `WORK_DIR`, as given: the browser's default profile is under it.
    pub work_dir: PathBuf,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        // Same `.env` the SDK's Python loads, so WORK_DIR / DATABASE_URL
        // set there apply to both.
        let _ = dotenvy::dotenv();

        let bind: SocketAddr = env_or("JARVIS_EDGE_BIND", "127.0.0.1:8000")
            .parse()
            .map_err(|e| format!("JARVIS_EDGE_BIND: {e}"))?;
        // Resolved, as Python's is: an artifact's stored path is under it.
        let artifacts_dir = resolve(match std::env::var("ARTIFACTS_DIR") {
            Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => resolve(work_dir()?).join("artifacts"),
        });
        let checkpoints_db = env_path("CHECKPOINTS_DB").unwrap_or(work_dir()?.join("checkpoints.db"));
        // The jarvis checkout: the SDK the agent imports, and where the SPA was built.
        let app_dir = app_dir();
        let static_dir = Some(app_dir.join("static").join("dist")).filter(|d| d.join("index.html").is_file());
        Ok(Self {
            bind,
            db_path: db_path()?,
            artifacts_dir,
            checkpoints_db,
            static_dir,
            python: python_path(&app_dir),
            work_dir: work_dir()?,
            app_dir: resolve(app_dir),
        })
    }
}

impl Config {
    /// Where the SDK in a `run` command finds what the server uses — the
    /// database, `WORK_DIR`, the artifacts — made absolute, since the command
    /// works in its workspace, not where the server was started.
    pub fn command_env(&self) -> Vec<(String, String)> {
        let db = std::path::absolute(&self.db_path).unwrap_or_else(|_| self.db_path.clone());
        vec![
            ("WORK_DIR".into(), resolve(self.work_dir.clone()).display().to_string()),
            ("DATABASE_URL".into(), format!("sqlite:///{}", db.display())),
            ("ARTIFACTS_DIR".into(), self.artifacts_dir.display().to_string()),
        ]
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var(key).ok().filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// `Path.resolve()`: absolute, symlinks followed for whatever part exists.
fn resolve(path: PathBuf) -> PathBuf {
    let path = std::path::absolute(&path).unwrap_or(path);
    let mut existing = path.as_path();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return path,
        }
    }
    let mut out = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    out.extend(rest.iter().rev());
    out
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string())
}

/// `DATABASE_URL` (a SQLAlchemy URL) wins, else `$WORK_DIR/database.db`,
/// else `~/.jarvis/database.db` — mirroring `AppConfig.from_env`.
fn db_path() -> Result<PathBuf, String> {
    if let Ok(url) = std::env::var("DATABASE_URL") {
        if !url.is_empty() {
            let (scheme, path) = url
                .split_once(":///")
                .ok_or_else(|| format!("DATABASE_URL is not a file URL: {url}"))?;
            if !scheme.starts_with("sqlite") {
                return Err(format!("the edge only supports sqlite, got {scheme}"));
            }
            return Ok(PathBuf::from(path));
        }
    }
    Ok(work_dir()?.join("database.db"))
}

/// Where a chat's attachments are kept, a directory per conversation
/// (`uploads.rs`): `$WORK_DIR/uploads`. The agent is handed paths under it.
pub fn uploads_dir() -> PathBuf {
    resolve(work_dir().unwrap_or_default()).join("uploads")
}

/// Where `POST /uploads` holds a file until the turn that sends it takes it:
/// `$WORK_DIR/staging`.
pub fn staging_dir() -> PathBuf {
    resolve(work_dir().unwrap_or_default()).join("staging")
}

/// The agent's workspaces, a directory per conversation (`shell/`):
/// `$WORK_DIR/workspaces`. A `run` command's working directory.
pub fn workspaces_dir() -> PathBuf {
    resolve(work_dir().unwrap_or_default()).join("workspaces")
}

/// Where the server links the `jarvis` command (`shell::link_cli`), first on
/// a `run` command's `PATH`: `$WORK_DIR/bin`.
pub fn bin_dir() -> PathBuf {
    resolve(work_dir().unwrap_or_default()).join("bin")
}

/// `$WORK_DIR`, else `~/.jarvis`.
fn work_dir() -> Result<PathBuf, String> {
    match std::env::var("WORK_DIR") {
        Ok(dir) if !dir.is_empty() => Ok(PathBuf::from(dir)),
        _ => {
            let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
            Ok(PathBuf::from(home).join(".jarvis"))
        }
    }
}

/// jarvis's Python — optional. Where it is, whether it runs and whether it
/// has Playwright, found once per process: what the prompt says, what code
/// automations run on (`agent/automation.rs`), whether `tools/browser.py`'s
/// lines are offered. The server, chats, sub-agents, workflows, board tasks
/// and the other automations need none of it.
#[derive(Debug)]
pub struct Python {
    /// `python_path`: the interpreter tried.
    pub path: PathBuf,
    /// It ran (`<path> -c …` exited 0 within 10 s).
    pub usable: bool,
    /// It finds `playwright` (`tools/browser.py`'s `page()`).
    pub playwright: bool,
}

/// jarvis's Python, probed on the first call and cached: one short-lived
/// process. The server asks at start (`main.rs`), so a turn never waits on it.
pub fn python() -> &'static Python {
    static FOUND: std::sync::OnceLock<Python> = std::sync::OnceLock::new();
    FOUND.get_or_init(|| probe(python_path(&app_dir())))
}

/// The interpreter jarvis's Python would be: `JARVIS_PYTHON` (or the older
/// `JARVIS_KERNEL_PYTHON`) when set — even one that isn't there, so it can
/// switch Python off — else the checkout's `.venv`, else `python3` on the
/// `PATH` (`python3` as such when there is none).
pub fn python_path(app_dir: &Path) -> PathBuf {
    if let Some(set) = env_path("JARVIS_PYTHON").or_else(|| env_path("JARVIS_KERNEL_PYTHON")) {
        return set;
    }
    let venv = app_dir.join(".venv").join("bin").join("python");
    if venv.is_file() {
        return venv;
    }
    on_path("python3").unwrap_or_else(|| PathBuf::from("python3"))
}

/// `name` in a directory of `$PATH`, as `command -v` finds it.
fn on_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Ask `path` whether it runs and whether it has Playwright, in one process.
fn probe(path: PathBuf) -> Python {
    const PROBE: &str = "import importlib.util as u; print(int(u.find_spec('playwright') is not None))";
    let found = std::process::Command::new(&path)
        .args(["-c", PROBE])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()
        .and_then(|mut child| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => break,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(10))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                }
            }
            let mut out = String::new();
            std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
            Some(out.trim() == "1")
        });
    Python { path, usable: found.is_some(), playwright: found == Some(true) }
}

/// The jarvis checkout: `JARVIS_APP_DIR`, else the working directory.
pub fn app_dir() -> PathBuf {
    env_path("JARVIS_APP_DIR").unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
}
