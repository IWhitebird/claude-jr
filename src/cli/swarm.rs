// `claudejr swarm`: workers on any number of machines sharing one list of
// tasks through a storage bucket, with no coordinator. `seed` puts tasks in
// the bucket, `work` takes and runs them, `status` says how far it has got.
// The protocol is in work/swarm.rs, the storage in work/bucket.rs.

use crate::work::bucket::Bucket;
use crate::work::swarm::{Hold, Options, Runner, Swarm, Worker};
use crate::work::swarm_run;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub const USAGE: &str = "usage: claudejr swarm seed JOB TASKS-FILE [--budget USD]
       claudejr swarm work JOB [--slots N] [--name NAME] [-y] [-m MODEL] [--max-cost USD]
       claudejr swarm status JOB

Workers on any number of machines share a job's tasks through one storage
bucket (S3 or anything that speaks it), with no coordinator. A worker takes a
task nobody holds, runs it, and writes the result back; if it dies, another
takes the task over once its hold has run out.

  seed       put the tasks in the bucket: a JSON object per line,
             {\"id\": \"...\", \"prompt\": \"...\", \"files\": {\"path\": \"text\"}, \"model\": \"...\", \"max_cost\": 0.25}
             (files, model and max_cost may be left out). Each id is written once.
  --budget USD   the whole job's budget: no worker takes a new task once it is spent
  work       take tasks and run them until every task has a result. Each runs as
             claudejr -p in a fresh folder holding the task's files; what it makes is
             uploaded, and its JSON report is the result
  --slots N      how many tasks at once (default 4)
  --name NAME    this worker's name (default: host-pid)
  -y, -m MODEL, --max-cost USD   handed on to each run (default model: the worker model)
  status     counts of tasks, results and live holds, the bill, each worker's heartbeat

The bucket: CLAUDE_JR_SWARM_S3 (its address, e.g. http://127.0.0.1:9100),
CLAUDE_JR_SWARM_BUCKET, AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION
(default us-east-1). CLAUDE_JR_SWARM_LEASE: seconds a hold lasts unrenewed (60).";

/// A name that is one part of a key: no slashes, nothing odd.
fn plain(what: &str, name: &str) -> Result<(), String> {
    let odd = name.is_empty() || name == "." || name == ".." || name.contains('/');
    let ok = !odd && !name.chars().any(char::is_control);
    if ok { Ok(()) } else { Err(format!("{what} {name:?} can't be used: it must be a name without slashes")) }
}

/// The tasks in a file of JSON lines.
fn read_tasks(path: &str) -> Result<Vec<Value>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut tasks = Vec::new();
    for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
        let at = format!("{path} line {}", n + 1);
        let task: Value = serde_json::from_str(line).map_err(|e| format!("{at}: {e}"))?;
        let id = task["id"].as_str().ok_or_else(|| format!("{at}: the task needs an \"id\""))?;
        plain(&format!("{at}: the id"), id)?;
        if task["prompt"].as_str().is_none_or(|p| p.trim().is_empty()) {
            return Err(format!("{at}: the task needs a \"prompt\""));
        }
        if !task["files"].is_null() && !task["files"].as_object().is_some_and(|f| f.values().all(Value::is_string)) {
            return Err(format!("{at}: \"files\" must map each path to its text"));
        }
        if tasks.iter().any(|t: &Value| t["id"] == id) {
            return Err(format!("{at}: {id:?} is there twice"));
        }
        tasks.push(task);
    }
    Ok(tasks)
}

fn usd(flag: &str, v: &str) -> Result<f64, String> {
    let usd = v.trim_start_matches('$').parse::<f64>().ok().filter(|usd| *usd > 0.0);
    usd.ok_or_else(|| format!("{flag} needs an amount in dollars, got {v}"))
}

/// Runs `claudejr swarm ...`: what to print, and whether it went well.
pub fn run(args: &[String]) -> Result<(String, bool), String> {
    let what = args.first().map(String::as_str).unwrap_or_default();
    let mut words = Vec::new();
    let (mut budget, mut slots, mut name, mut pass) = (None, 4, None, Vec::new());
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().ok_or_else(|| format!("{a} needs a value"));
        match a.as_str() {
            "--budget" if what == "seed" => budget = Some(usd(a, &value()?)?),
            "--slots" if what == "work" => {
                let v = value()?;
                let n = v.parse::<usize>().ok().filter(|n| *n >= 1);
                slots = n.ok_or_else(|| format!("--slots needs a number from 1 up, got {v}"))?;
            }
            "--name" if what == "work" => {
                let v = value()?;
                plain("the name", &v)?;
                name = Some(v);
            }
            "-y" | "--yes" | "--dangerously-skip-permissions" if what == "work" => pass.push(a.clone()),
            "-m" | "--model" if what == "work" => pass.extend([a.clone(), value()?]),
            "--max-cost" if what == "work" => {
                let v = value()?;
                usd(a, &v)?;
                pass.extend([a.clone(), v]);
            }
            flag if flag.starts_with('-') && flag.len() > 1 => {
                return Err(format!("unknown option for swarm {what}: {flag}"));
            }
            _ => words.push(a.clone()),
        }
    }
    let job = |n: usize| -> Result<Swarm, String> {
        if words.len() != n {
            return Err(USAGE.into());
        }
        plain("the job", &words[0])?;
        Ok(Swarm::new(Bucket::from_env()?, &words[0]))
    };
    match what {
        "seed" => {
            let swarm = job(2)?;
            let tasks = read_tasks(&words[1])?;
            let (made, there) = swarm.seed(&tasks, budget)?;
            Ok((format!("{made} tasks added to {} ({there} were already there)", swarm.job), true))
        }
        "status" => {
            let status = job(1)?.status()?;
            Ok((serde_json::to_string_pretty(&status).unwrap_or_default(), true))
        }
        "work" => {
            let swarm = job(1)?;
            let (model, direct) = crate::work::task::worker_model(&pass)?;
            if direct && crate::store::config::api_key().unwrap_or_default().is_empty() {
                return Err(format!("no API key for {model}: run claudejr and type /login, or set ANTHROPIC_API_KEY"));
            }
            let name = name.unwrap_or_else(|| format!("{}-{}", crate::sys::os::host_name(), std::process::id()));
            plain("the name", &name)?;
            // Told to stop, each run is stopped and the worker leaves; its holds run out.
            let stop = Arc::new(AtomicBool::new(false));
            crate::sys::signals::flag(vec![stop.clone()], None);
            let runner: &Runner = &|swarm: &Swarm, task: &Value, hold: &mut Hold, stop: &AtomicBool| {
                swarm_run::run(swarm, task, hold, &pass, stop)
            };
            note!("swarm: {name} working on {} with {slots} slots", swarm.job);
            let worker = Worker::new(&swarm, Options { slots, name }, &stop, runner);
            let figures = worker.work();
            Ok((figures.to_string(), figures["gave_up"] != true))
        }
        _ => Err(USAGE.into()),
    }
}
