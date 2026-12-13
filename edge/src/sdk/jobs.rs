//! `jobs`: shell commands too long for a `run` call, run detached from it —
//! each in a session of its own, so the call's end or timeout (which kill
//! its process group, `shell/`) doesn't take it down. Local process
//! management, not a server write: nothing here goes through the API.
//!
//! Under `$WORK_DIR/jobs`, a job is `<id>.json` (what was started),
//! `<id>.log` (its stdout and stderr) and `<id>.exit` (its exit code,
//! written by the shell that ran it) — files, so a later call finds them.

use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use super::args::shell_quote;

const TAIL_BYTES: u64 = 64_000;

pub fn work_dir() -> PathBuf {
    match std::env::var("WORK_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".jarvis"),
    }
}

fn jobs_dir() -> PathBuf {
    work_dir().join("jobs")
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn record(job_id: &str) -> Result<Map<String, Value>, String> {
    let path = jobs_dir().join(format!("{job_id}.json"));
    let text = std::fs::read_to_string(&path)
        .map_err(|_| format!("No job {} — see `jarvis jobs list`.", crate::pyjson::repr_str(job_id)))?;
    match serde_json::from_str(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(format!("The record of job {job_id} is unreadable: {}", path.display())),
    }
}

fn save(job_id: &str, record: &Map<String, Value>) -> Result<(), String> {
    let path = jobs_dir().join(format!("{job_id}.json"));
    std::fs::write(&path, crate::pyjson::dumps(&Value::Object(record.clone()))).map_err(|e| format!("writing {}: {e}", path.display()))
}

fn pid_of(record: &Map<String, Value>) -> i32 {
    record.get("pid").and_then(Value::as_i64).unwrap_or(0) as i32
}

fn alive(record: &Map<String, Value>) -> bool {
    let pid = pid_of(record);
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Where a job stands, with the last `lines` lines of its log when `lines`.
fn state(record: &Map<String, Value>, lines: Option<i64>) -> Value {
    let id = record.get("id").and_then(Value::as_str).unwrap_or_default();
    let exit_file = jobs_dir().join(format!("{id}.exit"));
    let mut out = Map::new();
    for key in ["id", "name", "command", "pid", "started_at", "log"] {
        out.insert(key.into(), record.get(key).cloned().unwrap_or(Value::Null));
    }
    let mut exit_code = Value::Null;
    let (status, ended) = if let Ok(meta) = std::fs::metadata(&exit_file) {
        if let Ok(n) = std::fs::read_to_string(&exit_file).unwrap_or_default().trim().parse::<i64>() {
            exit_code = n.into();
        }
        let mtime = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64());
        ("exited", mtime)
    } else if let Some(stopped) = record.get("stopped_at").and_then(Value::as_f64) {
        ("stopped", Some(stopped))
    } else if alive(record) {
        ("running", None)
    } else {
        // Ended without a word — killed, or the machine restarted.
        ("gone", None)
    };
    out.insert("status".into(), status.into());
    out.insert("exit_code".into(), exit_code);
    let started = record.get("started_at").and_then(Value::as_f64).unwrap_or_else(now);
    let elapsed = ((ended.unwrap_or_else(now) - started) * 10.0).round() / 10.0;
    out.insert("elapsed".into(), json!(elapsed));
    if let Some(n) = lines.filter(|n| *n != 0) {
        let log = record.get("log").and_then(Value::as_str).unwrap_or_default();
        out.insert("tail".into(), Value::String(tail(log, n).unwrap_or_default()));
    }
    Value::Object(out)
}

/// The last `n` lines of a log's last 64 KB (Python's negative slice for a
/// negative `n`).
fn tail(path: &str, n: i64) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES)))?;
    let mut bytes = vec![];
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let all = crate::pystr::splitlines(&text);
    let keep = if n > 0 { &all[all.len().saturating_sub(n as usize)..] } else { &all[(-n as usize).min(all.len())..] };
    Ok(keep.join("\n"))
}

pub fn start(command: &str, name: Option<&str>, conversation: Option<&str>) -> Result<Value, String> {
    if crate::pystr::strip(command).is_empty() {
        return Err("command is empty".into());
    }
    let jobs = jobs_dir();
    std::fs::create_dir_all(&jobs).map_err(|e| format!("making {}: {e}", jobs.display()))?;
    let job_id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    let (log, exit_file) = (jobs.join(format!("{job_id}.log")), jobs.join(format!("{job_id}.exit")));
    // The subshell keeps an `exit` in the command from skipping the exit code.
    let script = format!("(\n{command}\n)\nprintf '%s' \"$?\" > {}\n", shell_quote(&exit_file.display().to_string()));
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|e| format!("opening {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| format!("opening {}: {e}", log.display()))?;
    let mut sh = std::process::Command::new("/bin/sh");
    sh.arg("-c").arg(script).stdin(std::process::Stdio::null()).stdout(out).stderr(err);
    // SAFETY: setsid is async-signal-safe; nothing else runs between fork and exec.
    unsafe {
        sh.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = sh.spawn().map_err(|e| format!("starting the job: {e}"))?;
    let cwd = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
    let record = json!({
        "id": job_id,
        "name": name.filter(|n| !n.is_empty()).map_or_else(|| crate::pystr::prefix(command, 60).to_string(), String::from),
        "command": command,
        "pid": child.id(),
        "cwd": cwd,
        "log": log.display().to_string(),
        "started_at": now(),
        "conversation_id": conversation,
    });
    let Value::Object(record) = record else { unreachable!() };
    save(&job_id, &record)?;
    Ok(Value::String(job_id))
}

pub fn job(job_id: &str, lines: i64) -> Result<Value, String> {
    Ok(state(&record(job_id)?, Some(lines)))
}

pub fn stop(job_id: &str, grace: f64) -> Result<Value, String> {
    let mut rec = record(job_id)?;
    if state(&rec, None)["status"] == "running" {
        // Its own session, so its own process group.
        let group = pid_of(&rec);
        // SAFETY: signals to the job's own process group.
        unsafe { libc::killpg(group, libc::SIGTERM) };
        let deadline = now() + grace.max(0.0);
        while now() < deadline && alive(&rec) {
            std::thread::sleep(Duration::from_millis(100));
        }
        if alive(&rec) {
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        if !jobs_dir().join(format!("{job_id}.exit")).exists() {
            rec.insert("stopped_at".into(), json!(now()));
            save(job_id, &rec)?;
        }
    }
    Ok(state(&rec, Some(20)))
}

pub fn list(all_conversations: bool, conversation: Option<&str>) -> Result<Value, String> {
    let mut records: Vec<Map<String, Value>> = vec![];
    if let Ok(entries) = std::fs::read_dir(jobs_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Ok(Value::Object(rec)) = std::fs::read_to_string(&path).map_err(|_| ()).and_then(|t| serde_json::from_str(&t).map_err(|_| ()))
            else {
                continue;
            };
            let mine = rec.get("conversation_id").and_then(Value::as_str) == conversation;
            if all_conversations || conversation.is_none() || mine {
                records.push(rec);
            }
        }
    }
    let started = |r: &Map<String, Value>| r.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
    records.sort_by(|a, b| started(b).total_cmp(&started(a)));
    Ok(Value::Array(records.iter().map(|r| state(r, None)).collect()))
}
