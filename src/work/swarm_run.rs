// One task of a swarm, run: a fresh folder holding the task's files, this
// same program started there with the task's prompt (`claudejr -p ...
// --output-format json`), the hold renewed while it runs, then what it made
// uploaded and its result written (the first result stands). See swarm.rs.

use super::bucket::{Cond, now};
use super::swarm::{Hold, Outcome, Swarm};
use crate::sys::os;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Files bigger than this are not uploaded.
const MAX_UPLOAD: u64 = 2 << 20;
/// How long a run may take unless the task says ("timeout", in seconds).
const TIMEOUT: f64 = 900.0;

/// A task's path as a relative one with / between its parts, or None if it
/// would reach outside the folder.
fn relative(name: &str) -> Option<String> {
    let mut parts = Vec::new();
    for c in Path::new(name).components() {
        match c {
            Component::Normal(p) => parts.push(p.to_str()?.to_string()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Every file under `dir` (not following links), as (relative path, full path).
fn files_under(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let (Ok(kind), Some(name)) = (e.file_type(), e.file_name().to_str().map(String::from)) else { continue };
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        if kind.is_dir() {
            files_under(&e.path(), &rel, out);
        } else if kind.is_file() {
            out.push((rel, e.path()));
        }
    }
}

fn tail(text: &str, chars: usize) -> String {
    let n = text.chars().count();
    text.chars().skip(n.saturating_sub(chars)).collect()
}

/// How long the task's run may take: its own "timeout" in seconds, within reason.
fn run_limit(task: &Value) -> f64 {
    task["timeout"].as_f64().filter(|t| *t > 0.0).unwrap_or(TIMEOUT).min(super::swarm::MAX_SECS)
}

/// Runs `task` while `hold` is held, with `pass` handed on to the run.
pub fn run(
    swarm: &Swarm,
    task: &Value,
    hold: &mut Hold,
    pass: &[String],
    stop: &AtomicBool,
) -> Result<Outcome, String> {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let id = task["id"].as_str().unwrap_or_default();
    let n = RUNS.fetch_add(1, Ordering::Relaxed);
    let home = std::env::temp_dir().join(format!("claudejr-swarm-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    let outcome = run_in(swarm, task, id, hold, pass, stop, &home);
    let _ = fs::remove_dir_all(&home);
    outcome
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_in(
    swarm: &Swarm,
    task: &Value,
    id: &str,
    hold: &mut Hold,
    pass: &[String],
    stop: &AtomicBool,
    home: &Path,
) -> Result<Outcome, String> {
    // The run's folder is home/work; what it prints goes beside it, not in it.
    let work = home.join("work");
    fs::create_dir_all(&work).map_err(|e| format!("can't create {}: {e}", work.display()))?;
    let started = (now(), Instant::now());
    let mut supplied = Vec::new();
    let mut bad = Vec::new();
    for (name, text) in task["files"].as_object().into_iter().flatten() {
        let (Some(rel), Some(text)) = (relative(name), text.as_str()) else {
            bad.push(name.clone());
            continue;
        };
        let path = work.join(&rel);
        // A path that can't be written ("a" beside "a/b", a name the OS refuses)
        // fails the same way for every worker: refuse it like a bad one. Anything
        // else (a full disk, no permission) is this machine's: leave it to another.
        let written = path.parent().map_or(Ok(()), fs::create_dir_all).and_then(|_| fs::write(&path, text));
        if let Err(e) = written {
            if !unwritable(&e, &path) {
                return Err(format!("can't write {}: {e}", path.display()));
            }
            bad.push(format!("{name} ({e})"));
            continue;
        }
        supplied.push((rel, text.to_string()));
    }
    if !bad.is_empty() {
        // Every worker would refuse it the same way: that is its result.
        let error = format!("the task's files must be text at writable paths inside its folder: {}", bad.join(", "));
        return finish(swarm, hold, id, json!({ "error": error }), 0.0);
    }

    // As given to the worker, then the task's own model and limit (the last one named wins).
    let mut args = pass.to_vec();
    if let Some(m) = task["model"].as_str() {
        args.extend(["-m".into(), m.into()]);
    }
    let (model, _) = crate::work::task::worker_model(&args)?;
    args.extend(["-m".into(), model]);
    if let Some(usd) = task["max_cost"].as_f64() {
        args.extend(["--max-cost".into(), usd.to_string()]);
    }
    let prompt = task["prompt"].as_str().unwrap_or_default();
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let report_path = home.join("report.json");
    let errors_path = home.join("stderr.txt");
    let report = File::create(&report_path).map_err(|e| e.to_string())?;
    let errors = File::create(&errors_path).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.args(&args).arg("-p").arg(prompt).args(["--output-format", "json"]).current_dir(&work);
    cmd.stdin(Stdio::null()).stdout(report).stderr(errors);
    // Apart from us, so it can be stopped with everything it starts.
    os::apart(&mut cmd, false);
    let mut child = cmd.spawn().map_err(|e| format!("couldn't start the run: {e}"))?;
    os::hold(&child);
    let pid = child.id();
    let limit = Duration::from_secs_f64(run_limit(task));
    let renew_every = Duration::from_secs_f64(swarm.lease / 3.0);
    let mut next_renewal = Instant::now() + renew_every;
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            os::release(pid);
            break status;
        }
        std::thread::sleep(Duration::from_millis(100));
        let gone = stop.load(Ordering::Relaxed);
        let mut lost = false;
        if !gone && Instant::now() >= next_renewal {
            match hold.renew() {
                Ok(held) => {
                    lost = !held;
                    next_renewal = Instant::now() + renew_every;
                }
                // The store didn't answer: try again in a moment. If the hold
                // runs out meanwhile, the next renewal finds it lost.
                Err(e) => {
                    note!("swarm: renewing {id}: {e}");
                    next_renewal = Instant::now() + renew_every.min(Duration::from_secs(2));
                }
            }
        }
        if gone || lost {
            // Another worker has it now, or this one is leaving: stop the run.
            os::kill_tree(pid);
            let _ = child.wait();
            return Ok(if lost { Outcome::Lost } else { Outcome::Stopped });
        }
        if !timed_out && started.1.elapsed() > limit {
            timed_out = true;
            os::kill_tree(pid);
        }
    };

    // What the run reported: one JSON object, with what it cost.
    let printed = fs::read_to_string(&report_path).unwrap_or_default();
    let parsed = serde_json::from_str::<Value>(printed.trim())
        .ok()
        .or_else(|| printed.lines().rev().find_map(|l| serde_json::from_str::<Value>(l).ok()))
        .filter(Value::is_object);
    let cost = parsed.as_ref().and_then(|r| r["cost_usd"].as_f64()).unwrap_or(0.0);

    let (files, upload_failed) = match upload(swarm, hold, id, &work, &supplied, stop)? {
        Ok(done) => done,
        // No result (the hold is gone or this worker is leaving), but the run
        // finished and its money is spent: it goes on the bill.
        Err(outcome) => {
            if cost > 0.0 {
                swarm.spend(cost)?;
            }
            return Ok(outcome);
        }
    };
    let mut result = json!({
        "exit": status.code(),
        "seconds": ((now() - started.0) * 100.0).round() / 100.0,
        "cost_usd": cost,
        "files": files,
        "report": parsed,
    });
    if parsed.is_none() || !status.success() {
        result["output"] = json!(tail(&printed, 20_000));
        result["stderr"] = json!(tail(&fs::read_to_string(&errors_path).unwrap_or_default(), 4_000));
    }
    if !upload_failed.is_empty() {
        result["upload_failed"] = json!(upload_failed);
    }
    if timed_out {
        result["error"] = json!(format!("stopped after {} s", limit.as_secs()));
    }
    finish(swarm, hold, id, result, cost)
}

/// Whether writing the task's file at path failed in a way every worker would
/// see (the path itself can't be written), not because of this machine.
pub(super) fn unwritable(e: &std::io::Error, path: &Path) -> bool {
    use std::io::ErrorKind::*;
    // A folder already there (Windows says "access denied" for that).
    matches!(e.kind(), NotADirectory | IsADirectory | AlreadyExists | InvalidFilename | InvalidInput) || path.is_dir()
}

/// The files uploaded, and those the bucket refused.
pub(super) type Uploaded = (Vec<String>, Vec<String>);

/// Uploads what the run made: every file the task did not supply, or that
/// changed. The hold is renewed as it goes and once more at the end, so a long
/// upload keeps the task; Err(outcome) if it was lost or this worker is leaving.
/// A file the bucket refuses is named in the second list, and the run still
/// gets its result and its bill (on Err, the caller still bills it).
pub(super) fn upload(
    swarm: &Swarm,
    hold: &mut Hold,
    id: &str,
    work: &Path,
    supplied: &[(String, String)],
    stop: &AtomicBool,
) -> Result<Result<Uploaded, Outcome>, String> {
    let renew_every = Duration::from_secs_f64(swarm.lease / 3.0);
    let mut next_renewal = Instant::now();
    let mut found = Vec::new();
    files_under(work, "", &mut found);
    found.sort();
    let (mut files, mut failed) = (Vec::new(), Vec::new());
    let mut found = found.into_iter();
    loop {
        let next = found.next();
        if next.is_some() && stop.load(Ordering::Relaxed) {
            return Ok(Err(Outcome::Stopped));
        }
        // Before the first file, on schedule between them, and before the result.
        if next.is_none() || Instant::now() >= next_renewal {
            match hold.renew() {
                Ok(false) => return Ok(Err(Outcome::Lost)),
                Ok(true) => next_renewal = Instant::now() + renew_every,
                Err(e) => {
                    note!("swarm: renewing {id}: {e}");
                    next_renewal = Instant::now() + renew_every.min(Duration::from_secs(2));
                }
            }
        }
        let Some((rel, path)) = next else { return Ok(Ok((files, failed))) };
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.len() > MAX_UPLOAD {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        if supplied.iter().any(|(name, text)| *name == rel && text.as_bytes() == bytes) {
            continue;
        }
        match swarm.bucket.put(&swarm.key(&format!("files/{id}/{rel}")), &bytes, Cond::Any) {
            Ok(_) => files.push(rel),
            Err(e) => {
                note!("swarm: uploading {id}/{rel}: {e}");
                failed.push(rel);
            }
        }
    }
}

/// Adds the cost to the bill and writes the result, if it is the first.
pub fn finish(swarm: &Swarm, hold: &Hold, id: &str, mut result: Value, cost: f64) -> Result<Outcome, String> {
    if cost > 0.0 {
        swarm.spend(cost)?;
    }
    result["id"] = json!(id);
    result["worker"] = json!(hold.worker);
    result["took_over"] = json!(hold.took_over);
    // The first result stands: if a slow worker and its replacement both finish, one is kept.
    let key = swarm.key(&format!("results/{id}.json"));
    Ok(match swarm.bucket.put(&key, result.to_string().as_bytes(), Cond::Absent)? {
        Some(_) => Outcome::Done,
        None => Outcome::Duplicate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_inside_the_folder_are_taken() {
        assert_eq!(relative("a.txt").as_deref(), Some("a.txt"));
        assert_eq!(relative("./src//lib.rs").as_deref(), Some("src/lib.rs"));
        for bad in ["../x", "/etc/passwd", "a/../../b", "", "."] {
            assert_eq!(relative(bad), None, "{bad}");
        }
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
        // A timeout from the bucket that is no sane length of time must not stop the worker.
        assert_eq!(run_limit(&json!({ "timeout": 1e300 })), 86_400.0);
        assert_eq!(run_limit(&json!({ "timeout": 30 })), 30.0);
        assert_eq!(run_limit(&json!({ "timeout": -5 })), TIMEOUT);
        assert_eq!(run_limit(&json!({})), TIMEOUT);
        let _ = Duration::from_secs_f64(run_limit(&json!({ "timeout": 1e300 })));
    }
}
