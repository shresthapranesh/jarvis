//! The agent's `run` tool: one shell command per call (`sh -c`), in the
//! conversation's workspace (`workspace.rs`), nothing held between calls —
//! state lives in files.
//!
//! - The command runs in a process group of its own. Past its timeout the
//!   group is killed — what it started with it — and so it is when the call
//!   is dropped (a stopped run) and when the shell exits (what it left
//!   running in the background; `jarvis jobs start` starts work that
//!   outlives the call, in a session of its own).
//! - Not while a tool approval for its conversation is open: the `jarvis` command waits
//!   for one inside the command, so its timeout stops counting, up to 30
//!   minutes.
//! - Its output is stdout and stderr interleaved, as they came, capped with
//!   the head and tail kept, the exit code after it when not 0
//!   (`output.rs`). The PNG and JPEG files it creates or changes under
//!   `$JARVIS_OUT` are kept beside the text (`Output`), for a caller whose
//!   model reads images.
//! - Its environment: the server's, with `JARVIS_CONVERSATION_ID`,
//!   `JARVIS_PROJECT_ID` (the `jarvis` commands' scope), `JARVIS_API_URL`,
//!   `JARVIS_OUT`, the checkout on `PYTHONPATH` when it has `tools/`
//!   (`import jarvis`, `tools.research`), and on `PATH` first the `jarvis`
//!   command (`link_cli`), then jarvis's venv when there is one, so `python`
//!   is jarvis's interpreter. Nothing here needs Python: with none, a
//!   command is a shell command and `jarvis` is still first on `PATH`.

mod output;
pub mod workspace;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use sqlx::SqlitePool;
use tokio::io::AsyncReadExt;

pub use output::{Output, Room};
use output::Ended;
use output::{Capture, MAX_NAMED_IMAGES, Picture, picture};

/// The longest a caller may give a command.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);
/// A command's when `run` gives no `timeout`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const HOLD_POLL: Duration = Duration::from_secs(5);
const MAX_HOLD: Duration = Duration::from_secs(30 * 60);
/// How long the rest of the output is waited for once the group is gone —
/// a process that left the group may still hold the pipe.
const DRAIN: Duration = Duration::from_secs(2);
/// `$JARVIS_OUT`'s name in the workspace.
const OUT: &str = "out";

/// How commands are started.
#[derive(Clone, Debug, Default)]
pub struct Launch {
    /// jarvis's interpreter (`config::python_path`): its venv, if it is in
    /// one, goes on `PATH` after the `jarvis` command.
    pub python: PathBuf,
    /// The jarvis checkout, on `PYTHONPATH`.
    pub app_dir: PathBuf,
    /// Where the `jarvis` command is (`link_cli`): first on `PATH`.
    pub bin: Option<PathBuf>,
    /// Set in every command's environment, over the server's own.
    pub env: Vec<(String, String)>,
}

/// One command to run.
pub struct Command<'a> {
    pub command: &'a str,
    pub timeout: Duration,
    /// Its working directory, made if need be.
    pub workspace: &'a Path,
    /// The SDK's scope.
    pub conversation_id: Option<&'a str>,
    pub project_id: Option<&'a str>,
}

pub struct Shell {
    launch: Launch,
    /// For the approval hold.
    pool: SqlitePool,
    /// Where the workspaces are (`config::workspaces_dir()`).
    root: PathBuf,
}

impl Shell {
    pub fn new(launch: Launch, pool: SqlitePool, root: PathBuf) -> Arc<Self> {
        Arc::new(Shell { launch, pool, root })
    }

    /// The workspace `conversation_id`'s commands run in: its top-level
    /// conversation's.
    pub async fn workspace(&self, conversation_id: &str) -> PathBuf {
        workspace::dir(&self.root, &workspace::owner(&self.pool, conversation_id).await)
    }

    /// A workspace for a run with no conversation, gone when dropped.
    pub fn scratch(&self) -> workspace::Scratch {
        workspace::Scratch::new(&self.root)
    }

    /// Run `cmd` to its end, its timeout or its caller's going away. An
    /// `Err` is the server's failure — no workspace, no shell — not the
    /// command's, whose failure is its output and exit code.
    pub async fn run(&self, cmd: &Command<'_>) -> Result<Output, String> {
        let out_dir = cmd.workspace.join(OUT);
        std::fs::create_dir_all(&out_dir).map_err(|e| format!("making the workspace {}: {e}", out_dir.display()))?;
        let before = snapshot(&out_dir);

        let (reader, writer) = std::io::pipe().map_err(|e| format!("a pipe for the output: {e}"))?;
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(cmd.command)
            .current_dir(cmd.workspace)
            .envs(self.env(cmd, &out_dir))
            .stdin(std::process::Stdio::null())
            .stdout(writer.try_clone().map_err(|e| format!("a pipe for the output: {e}"))?)
            .stderr(writer)
            .process_group(0)
            .kill_on_drop(true);
        // Unscoped is unset, not the server's own.
        for (var, value) in [("JARVIS_CONVERSATION_ID", cmd.conversation_id), ("JARVIS_PROJECT_ID", cmd.project_id)] {
            if value.is_none_or(str::is_empty) {
                command.env_remove(var);
            }
        }
        let spawned = command.spawn();
        // The pipe's write ends go with the command: the output ends when
        // the processes that hold them do.
        drop(command);
        let mut child = spawned.map_err(|e| format!("starting the shell: {e}"))?;
        let group = Group(child.id().map_or(0, |p| p as i32));

        let capture = Arc::new(Mutex::new(Capture::new()));
        let reading = tokio::spawn(read(reader, capture.clone()));

        let status = match tokio::time::timeout(cmd.timeout, child.wait()).await {
            Ok(status) => Some(status),
            Err(_) => self.hold(&mut child, cmd.conversation_id).await,
        };
        // Whatever is left of the group goes: past the timeout the command
        // itself, after it what it left in the background.
        group.kill();
        let ended = match status {
            Some(Ok(status)) => {
                use std::os::unix::process::ExitStatusExt;
                match (status.code(), status.signal()) {
                    (Some(code), _) => Ended::Exited(code),
                    (None, Some(signal)) => Ended::Signalled(signal),
                    (None, None) => Ended::Exited(-1),
                }
            }
            Some(Err(e)) => return Err(format!("waiting on the command: {e}")),
            None => {
                let _ = child.wait().await;
                Ended::TimedOut
            }
        };
        if tokio::time::timeout(DRAIN, reading).await.is_err() {
            tracing::info!("run: output still open {}s after the command ended — left", DRAIN.as_secs());
        }
        let text = capture.lock().expect("not poisoned").text();
        let (images, more_images) = written(cmd.workspace, &out_dir, &before);
        Ok(Output { text, images, more_images, ended, timeout: cmd.timeout })
    }

    /// The command's environment.
    fn env(&self, cmd: &Command<'_>, out_dir: &Path) -> Vec<(String, String)> {
        let mut env = self.script_env();
        env.push(("JARVIS_OUT".into(), out_dir.display().to_string()));
        if let Some(c) = cmd.conversation_id.filter(|c| !c.is_empty()) {
            env.push(("JARVIS_CONVERSATION_ID".into(), c.into()));
        }
        if let Some(p) = cmd.project_id.filter(|p| !p.is_empty()) {
            env.push(("JARVIS_PROJECT_ID".into(), p.into()));
        }
        env
    }

    /// What every command and code automation gets, unscoped: the launch's
    /// variables (`JARVIS_API_URL`, the absolute paths), `PYTHONPATH` for
    /// `import jarvis` when the checkout has `tools/`, the `jarvis` command
    /// and jarvis's venv (each only if there is one) first on `PATH`.
    pub fn script_env(&self) -> Vec<(String, String)> {
        let mut env = self.launch.env.clone();
        let joined = |first: &str, var: &str| match std::env::var(var) {
            Ok(rest) if !rest.is_empty() => format!("{first}:{rest}"),
            _ => first.to_string(),
        };
        // `from tools.research import …`, and `import jarvis` (`tools/jarvis.py`).
        let tools = self.launch.app_dir.join("tools");
        if tools.is_dir() {
            env.push(("PYTHONPATH".into(), joined(&format!("{}:{}", self.launch.app_dir.display(), tools.display()), "PYTHONPATH")));
        }
        let venv = venv(&self.launch.python);
        let first: Vec<String> =
            self.launch.bin.iter().chain(venv.as_ref().map(|v| v.join("bin")).as_ref()).map(|d| d.display().to_string()).collect();
        if !first.is_empty() {
            env.push(("PATH".into(), joined(&first.join(":"), "PATH")));
        }
        if let Some(venv) = venv {
            env.push(("VIRTUAL_ENV".into(), venv.display().to_string()));
        }
        // Output as it comes, so stdout and stderr interleave as they happened.
        env.push(("PYTHONUNBUFFERED".into(), "1".into()));
        // A plot is a file: no window to open.
        env.push(("MPLBACKEND".into(), "Agg".into()));
        env
    }

    /// Past its timeout, keep waiting while a tool approval for this
    /// conversation is open. The exit status if it ended meanwhile.
    async fn hold(
        &self,
        child: &mut tokio::process::Child,
        conv: Option<&str>,
    ) -> Option<std::io::Result<std::process::ExitStatus>> {
        let mut waited = Duration::ZERO;
        while waited < MAX_HOLD {
            if !self.has_open_gate(conv).await {
                return None;
            }
            if waited.is_zero() {
                tracing::info!("run: command held past its timeout, waiting on a tool approval");
            }
            if let Ok(status) = tokio::time::timeout(HOLD_POLL, child.wait()).await {
                return Some(status);
            }
            waited += HOLD_POLL;
        }
        tracing::warn!("approval hold hit its {}s ceiling — killing the command", MAX_HOLD.as_secs());
        None
    }

    /// Whether `conversation_id` has a tool call waiting on a human
    /// (`core/tool_gate.py:has_open_gate`).
    async fn has_open_gate(&self, conversation_id: Option<&str>) -> bool {
        let Some(conv) = conversation_id.filter(|c| !c.is_empty()) else { return false };
        sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM approvals WHERE source = 'tool' AND status = 'pending' AND parent_id = ? LIMIT 1",
        )
        .bind(conv)
        .fetch_optional(&self.pool)
        .await
        .map(|r| r.is_some())
        .unwrap_or(false)
    }
}

/// `<dir>/jarvis` → this executable, made or refreshed: the platform's
/// commands (`sdk/`, which the binary is when invoked as `jarvis`) on a `run`
/// command's `PATH`. Made at every start, so a binary that moved since is
/// followed; one rebuilt in place needs nothing. Replaced by a rename, so a
/// command never finds it half made. `dir`, or `None` when it can't be made.
pub fn link_cli(dir: &Path) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let link = dir.join("jarvis");
    if std::fs::read_link(&link).is_ok_and(|to| to == exe) {
        return Some(dir.to_path_buf());
    }
    let made = std::fs::create_dir_all(dir).and_then(|()| {
        let tmp = dir.join(format!(".jarvis-{}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(&exe, &tmp)?;
        std::fs::rename(&tmp, &link)
    });
    match made {
        Ok(()) => Some(dir.to_path_buf()),
        Err(e) => {
            tracing::warn!("the `jarvis` command could not be linked at {}: {e}", link.display());
            None
        }
    }
}

/// The venv `python` is in, if it is in one.
fn venv(python: &Path) -> Option<PathBuf> {
    let bin = python.parent()?;
    let venv = bin.parent()?;
    (bin.file_name()? == "bin" && venv.join("pyvenv.cfg").is_file()).then(|| venv.to_path_buf())
}

/// A command's process group, killed when it is — or when the call is
/// dropped before (a stopped run).
struct Group(i32);

impl Group {
    fn kill(&self) {
        if self.0 > 0 {
            // SAFETY: a signal to a process group this call made.
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Read the pipe to its end into `capture`.
async fn read(reader: std::io::PipeReader, capture: Arc<Mutex<Capture>>) {
    let fd: std::os::fd::OwnedFd = reader.into();
    let Ok(mut pipe) = tokio::net::unix::pipe::Receiver::from_owned_fd(fd) else { return };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => capture.lock().expect("not poisoned").push(&buf[..n]),
        }
    }
}

/// The image files under `dir`, by path, with when they changed and their size.
type Snapshot = HashMap<PathBuf, (SystemTime, u64)>;

fn snapshot(dir: &Path) -> Snapshot {
    let mut files = Snapshot::new();
    let mut stack = vec![(dir.to_path_buf(), 0)];
    while let Some((at, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&at) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let path = entry.path();
            if meta.is_dir() && depth < 4 {
                stack.push((path, depth + 1));
            } else if meta.is_file() && image_mime(&path).is_some() {
                files.insert(path, (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len()));
            }
        }
    }
    files
}

/// An image file's type, by its name.
fn image_mime(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}

/// The images under `out_dir` the command created or changed, in the order
/// written — each by its path in `workspace` — and how many more there were.
fn written(workspace: &Path, out_dir: &Path, before: &Snapshot) -> (Vec<(String, Picture)>, usize) {
    let mut new: Vec<(PathBuf, SystemTime, u64)> = snapshot(out_dir)
        .into_iter()
        .filter(|(path, stamp)| before.get(path) != Some(stamp))
        .map(|(path, (modified, size))| (path, modified, size))
        .collect();
    new.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    let more = new.len().saturating_sub(MAX_NAMED_IMAGES);
    let mut kept = 0;
    let images = new
        .into_iter()
        .take(MAX_NAMED_IMAGES)
        .map(|(path, _, size)| {
            let name = path.strip_prefix(workspace).unwrap_or(&path).display().to_string();
            let guessed = image_mime(&path).unwrap_or("image/png");
            let picture = picture(size, kept, || std::fs::read(&path), guessed);
            if matches!(picture, Picture::Kept(_)) {
                kept += 1;
            }
            (name, picture)
        })
        .collect();
    (images, more)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// The checkout, which has `tools/`.
    fn checkout() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
    }

    async fn shell() -> (Arc<Shell>, PathBuf) {
        shell_in(checkout(), "python3".into()).await
    }

    async fn shell_in(app_dir: PathBuf, python: PathBuf) -> (Arc<Shell>, PathBuf) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE approvals (id VARCHAR PRIMARY KEY, source VARCHAR, status VARCHAR, parent_id VARCHAR)")
            .execute(&pool)
            .await
            .unwrap();
        let root = std::env::temp_dir().join(format!("jarvis-shell-test-{}", uuid::Uuid::new_v4()));
        let launch = Launch {
            python,
            app_dir,
            bin: Some(root.join("bin")),
            env: vec![("JARVIS_API_URL".into(), "http://127.0.0.1:1/graphql".into())],
        };
        (Shell::new(launch, pool, root.clone()), root)
    }

    fn cmd<'a>(command: &'a str, workspace: &'a Path, secs: u64) -> Command<'a> {
        Command { command, timeout: Duration::from_secs(secs), workspace, conversation_id: Some("c1"), project_id: None }
    }

    #[tokio::test]
    async fn output_interleaves_and_says_its_exit_code() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        let out = shell.run(&cmd("echo one; echo two >&2; echo three; exit 3", &ws, 10)).await.unwrap();
        assert_eq!(out.text(), "one\ntwo\nthree\n[exit code 3]");
        let out = shell.run(&cmd("true", &ws, 10)).await.unwrap();
        assert_eq!(out.text(), "(no output)");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_workspace_is_the_cwd_and_keeps_its_files() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        shell.run(&cmd("echo kept > notes.txt", &ws, 10)).await.unwrap();
        let out = shell.run(&cmd("pwd; cat notes.txt; ls", &ws, 10)).await.unwrap().text();
        let real = std::fs::canonicalize(&ws).unwrap();
        assert_eq!(out, format!("{}\nkept\nnotes.txt\nout", real.display()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_environment_carries_the_scope() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        let script = "echo \"$JARVIS_CONVERSATION_ID|${JARVIS_PROJECT_ID-unset}|$JARVIS_API_URL|$JARVIS_OUT|$PYTHONPATH\"";
        let out = shell.run(&cmd(script, &ws, 10)).await.unwrap().text();
        let (first, rest) = out.split_once('|').unwrap();
        assert_eq!(first, "c1");
        let parts: Vec<&str> = rest.split('|').collect();
        assert_eq!(parts[0], "unset");
        assert_eq!(parts[1], "http://127.0.0.1:1/graphql");
        assert_eq!(parts[2], ws.join("out").display().to_string());
        let app = checkout();
        assert!(parts[3].starts_with(&format!("{}:{}/tools", app.display(), app.display())), "{}", parts[3]);
        let scoped = Command { project_id: Some("p1"), conversation_id: None, ..cmd(script, &ws, 10) };
        let out = shell.run(&scoped).await.unwrap().text();
        assert!(out.starts_with("|p1|"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn without_python_only_what_exists_is_added() {
        // No `tools/` in the app, an interpreter that isn't there.
        let (shell, root) = shell_in("/nonexistent/app".into(), "/nonexistent/venv/bin/python".into()).await;
        let env = shell.script_env();
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert!(get("PYTHONPATH").is_none(), "{env:?}");
        assert!(get("VIRTUAL_ENV").is_none(), "{env:?}");
        let path = get("PATH").unwrap();
        assert!(path.starts_with(&format!("{}:", root.join("bin").display())), "{path}");
        assert!(!path.contains("/nonexistent"), "{path}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Whether process `pid` is alive.
    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn pid_in(path: &Path) -> i32 {
        std::fs::read_to_string(path).unwrap().trim().parse().unwrap()
    }

    #[tokio::test]
    async fn a_timeout_kills_the_command_and_what_it_started() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        let at = Instant::now();
        let out = shell.run(&cmd("echo before; sleep 300 & echo $! > child.pid; wait", &ws, 1)).await.unwrap();
        assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
        let text = out.text();
        assert!(text.starts_with("before\n[timed out after 1s — the command and everything it started were killed]"), "{text}");
        let child = pid_in(&ws.join("child.pid"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!alive(child), "the child {child} outlived the timeout");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn what_a_command_leaves_running_goes_with_it() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        let at = Instant::now();
        let out = shell.run(&cmd("sleep 300 & echo $! > child.pid; echo started", &ws, 30)).await.unwrap();
        assert_eq!(out.text(), "started");
        assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!alive(pid_in(&ws.join("child.pid"))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_dropped_call_kills_its_group() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        let long = cmd("sleep 300 & echo $! > child.pid; wait", &ws, 600);
        let _ = tokio::time::timeout(Duration::from_millis(500), shell.run(&long)).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!alive(pid_in(&ws.join("child.pid"))));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_open_approval_holds_the_timeout() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        sqlx::query("INSERT INTO approvals VALUES ('a', 'tool', 'pending', 'c1')").execute(&shell.pool).await.unwrap();
        let out = shell.run(&cmd("sleep 2; echo answered", &ws, 1)).await.unwrap();
        assert_eq!(out.text(), "answered");
        // Another conversation's approval holds nothing.
        let other = Command { conversation_id: Some("c2"), ..cmd("sleep 3; echo answered", &ws, 1) };
        assert!(shell.run(&other).await.unwrap().text().contains("[timed out after 1s"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A 1×1 PNG.
    const DOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    #[tokio::test]
    async fn images_written_under_out_are_kept() {
        let (shell, root) = shell().await;
        let ws = root.join("c1");
        let draw = format!("echo {DOT} | base64 -d > \"$JARVIS_OUT/dot.png\"; echo drawn");
        let out = shell.run(&cmd(&draw, &ws, 10)).await.unwrap();
        assert!(out.has_images());
        let (text, images) = out.seen(Room { images: 4, bytes: 1 << 20 });
        assert_eq!(text, "drawn\n[out/dot.png: image/png — image 1, shown after this text]");
        assert_eq!(images.len(), 1);
        // Untouched since: not shown again. A file that isn't an image is said.
        let out = shell.run(&cmd("echo nope > \"$JARVIS_OUT/fake.jpg\"", &ws, 10)).await.unwrap();
        assert!(!out.has_images());
        assert_eq!(out.text(), "[out/fake.jpg: image/jpeg — not shown: not a PNG or JPEG image the model can read]");
        let _ = std::fs::remove_dir_all(&root);
    }
}
