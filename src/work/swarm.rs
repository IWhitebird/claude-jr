// A swarm: workers with no coordinator, only a bucket (bucket.rs). A worker
// on any machine looks in the bucket for a task nobody holds, takes it with a
// conditional write (only one writer can win), runs it (swarm_run.rs), and
// writes the result back the same way. A worker that dies stops renewing its
// hold, and another worker takes the task over. (The command is cli/swarm.rs.)
//
// In the bucket, under jobs/<job>/ :
//   tasks/<id>.json     what to do (written once by `seed`)
//   budget.json         {"budget_usd", "spent_usd"}, added to by compare-and-swap
//   claims/<id>         who holds it and until when (taken and renewed by compare-and-swap)
//   results/<id>.json   what came of it (written once; the first result stands)
//   files/<id>/...      what the task produced
//   workers/<name>.json each worker's heartbeat

use super::bucket::{Bucket, Cond, now};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Seconds a hold lasts without renewal, unless CLAUDE_JR_SWARM_LEASE says.
const LEASE: f64 = 60.0;
/// The longest a hold or a run may be told to last: a day. (A number too
/// large to be a length of time would stop the program.)
pub const MAX_SECS: f64 = 86_400.0;
/// The most often the bucket is listed, per process.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// How often the budget is read again.
const BUDGET_EVERY: Duration = Duration::from_secs(3);
/// How often a worker writes its heartbeat.
const BEAT_EVERY: Duration = Duration::from_secs(2);

/// One job in one bucket.
pub struct Swarm {
    pub bucket: Bucket,
    pub job: String,
    pub lease: f64,
}

impl Swarm {
    pub fn new(bucket: Bucket, job: &str) -> Swarm {
        let lease = std::env::var("CLAUDE_JR_SWARM_LEASE").ok().and_then(|s| s.trim().parse::<f64>().ok());
        Swarm { bucket, job: job.into(), lease: lease.filter(|l| *l > 0.0).unwrap_or(LEASE).min(MAX_SECS) }
    }

    pub fn key(&self, rest: &str) -> String {
        format!("jobs/{}/{rest}", self.job)
    }

    /// The ids of the objects under `jobs/<job>/<folder>/`, with `suffix` taken off.
    fn ids(&self, folder: &str, suffix: &str) -> Result<Vec<String>, String> {
        let keys = self.bucket.keys(&self.key(&format!("{folder}/")))?;
        Ok(keys.iter().map(|k| last(k).strip_suffix(suffix).unwrap_or(last(k)).to_string()).collect())
    }

    /// Puts the tasks in the bucket, each once; and the budget, once. How
    /// many were added, and how many were already there.
    pub fn seed(&self, tasks: &[Value], budget: Option<f64>) -> Result<(usize, usize), String> {
        if let Some(usd) = budget {
            let doc = json!({ "budget_usd": usd, "spent_usd": 0 });
            self.bucket.put(&self.key("budget.json"), doc.to_string().as_bytes(), Cond::Absent)?;
        }
        let mut made = 0;
        for t in tasks {
            let id = t["id"].as_str().unwrap_or_default();
            let key = self.key(&format!("tasks/{id}.json"));
            made += usize::from(self.bucket.put(&key, t.to_string().as_bytes(), Cond::Absent)?.is_some());
        }
        Ok((made, tasks.len() - made))
    }

    /// Adds `usd` to the job's bill (compare-and-swap, so no worker's addition
    /// is lost). What has been spent so far, and the budget if one was set.
    pub fn spend(&self, usd: f64) -> Result<(f64, Option<f64>), String> {
        let key = self.key("budget.json");
        for _ in 0..200 {
            let Some(obj) = self.bucket.get(&key)? else { return Ok((0.0, None)) };
            let mut doc: Value = serde_json::from_slice(&obj.body).map_err(|e| format!("{key}: {e}"))?;
            let spent = doc["spent_usd"].as_f64().unwrap_or(0.0);
            if usd == 0.0 {
                return Ok((spent, doc["budget_usd"].as_f64()));
            }
            let spent = ((spent + usd) * 1e6).round() / 1e6;
            doc["spent_usd"] = json!(spent);
            if self.bucket.put(&key, doc.to_string().as_bytes(), Cond::Match(&obj.etag))?.is_some() {
                return Ok((spent, doc["budget_usd"].as_f64()));
            }
            pause(dice() as f64 % 50.0 / 1000.0);
        }
        Err(format!("couldn't add ${usd} to {key}: too many others at once"))
    }

    /// Counts of tasks, results and live holds, the bill, and each worker's
    /// last heartbeat (how long ago by the store's clock).
    pub fn status(&self) -> Result<Value, String> {
        let tasks = self.ids("tasks", ".json")?.len();
        let results = self.ids("results", ".json")?.len();
        let claims = self.bucket.list(&self.key("claims/"))?;
        let held = claims.objects.iter().filter(|(_, at)| claims.clock - at < self.lease).count();
        let beats = self.bucket.list(&self.key("workers/"))?;
        let mut workers = Vec::new();
        for (key, at) in &beats.objects {
            let Some(obj) = self.bucket.get(key)? else { continue };
            let mut w: Value = serde_json::from_slice(&obj.body).unwrap_or_else(|_| json!({}));
            w["seconds_ago"] = json!(((beats.clock - at) * 10.0).round() / 10.0);
            workers.push(w);
        }
        let (spent, budget) = self.spend(0.0)?;
        Ok(json!({
            "job": self.job, "tasks": tasks, "results": results, "claims": claims.objects.len(), "held": held,
            "spent_usd": spent, "budget_usd": budget, "workers": workers,
        }))
    }
}

/// What follows the last / of a key.
fn last(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

/// A number nobody can guess, for shuffling and waiting.
fn dice() -> u64 {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(Instant::now().elapsed().as_nanos());
    h.finish()
}

fn shuffle<T>(items: &mut [T]) {
    for i in (1..items.len()).rev() {
        items.swap(i, (dice() % (i as u64 + 1)) as usize);
    }
}

fn pause(secs: f64) {
    std::thread::sleep(Duration::from_secs_f64(secs.max(0.0)));
}

/// A claim on one task: taken, renewed while the work runs, and noticed at
/// once if it is lost.
pub struct Hold<'a> {
    swarm: &'a Swarm,
    key: String,
    pub worker: String,
    tag: String,
    /// The renewals sent since the last confirmed one, in case one landed
    /// and only its reply was lost.
    tried: Vec<Vec<u8>>,
    pub took_over: bool,
}

impl<'a> Hold<'a> {
    pub fn new(swarm: &'a Swarm, task: &str, worker: &str) -> Hold<'a> {
        let key = swarm.key(&format!("claims/{task}"));
        Hold { swarm, key, worker: worker.into(), tag: String::new(), tried: Vec::new(), took_over: false }
    }

    fn body(&self) -> Vec<u8> {
        json!({ "worker": self.worker, "until": now() + self.swarm.lease }).to_string().into_bytes()
    }

    /// True if this worker now holds the task. Takes a free task or, when
    /// the listing showed its hold as stale, one whose holder has gone quiet.
    pub fn take(&mut self, stale: bool) -> Result<bool, String> {
        let bucket = &self.swarm.bucket;
        if let Some(tag) = bucket.put(&self.key, &self.body(), Cond::Absent)? {
            self.tag = tag;
            return Ok(true);
        }
        if !stale {
            return Ok(false); // just taken by someone else: no need to look at it
        }
        let Some(current) = bucket.get(&self.key)? else {
            return Ok(false); // released between the two calls; someone else will have it
        };
        // Still stale? By the store's clock if it said; else by the hold's own word.
        let alive = match current.age {
            Some(age) => age < self.swarm.lease,
            None => {
                let until = serde_json::from_slice::<Value>(&current.body).ok().and_then(|v| v["until"].as_f64());
                until.unwrap_or(0.0) > now()
            }
        };
        if alive {
            return Ok(false); // renewed since the listing: its holder is alive
        }
        // Only one of the workers that saw it expire wins.
        match bucket.put(&self.key, &self.body(), Cond::Match(&current.etag))? {
            Some(tag) => {
                self.tag = tag;
                self.took_over = true;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Writes the hold again. False if it was lost: someone took it over,
    /// this worker was too slow to renew.
    pub fn renew(&mut self) -> Result<bool, String> {
        let body = self.body();
        self.tried.push(body.clone());
        match self.swarm.bucket.put(&self.key, &body, Cond::Match(&self.tag))? {
            Some(tag) => {
                self.tag = tag;
                self.tried.clear();
                Ok(true)
            }
            // Changed since; but if what is there is a renewal since the last
            // confirmed one, whose reply was lost, the hold is still this worker's.
            None => match self.swarm.bucket.get(&self.key)? {
                Some(current) if self.tried.contains(&current.body) => {
                    self.tag = current.etag;
                    self.tried.clear();
                    self.renew()
                }
                _ => Ok(false),
            },
        }
    }
}

/// How a worker works.
pub struct Options {
    pub slots: usize,
    pub name: String,
}

#[derive(Default)]
pub struct Stats {
    pub done: AtomicU64,
    pub lost: AtomicU64,
    pub duplicate: AtomicU64,
    pub claims_tried: AtomicU64,
    pub stopped_for_budget: AtomicBool,
    /// A slot stopped because the bucket kept failing.
    pub gave_up: AtomicBool,
}

/// What the last look in the bucket showed, shared by a worker's slots.
#[derive(Default)]
struct Board {
    at: Option<Instant>,
    /// Every task (listed once, and again only once nothing seemed left).
    tasks: Option<Vec<String>>,
    /// Tasks with no result.
    left: Vec<String>,
    /// Tasks with no result and no live hold.
    todo: Vec<String>,
    /// Tasks whose hold has gone quiet.
    stale: HashSet<String>,
}

/// What a slot runs a task it has taken with (swarm_run.rs in the program;
/// something quicker in tests).
pub type Runner<'r> = dyn Fn(&Swarm, &Value, &mut Hold, &AtomicBool) -> Result<Outcome, String> + Sync + 'r;

pub enum Outcome {
    /// Its result was written.
    Done,
    /// Someone else's result was there first.
    Duplicate,
    /// The hold was lost and the run stopped.
    Lost,
    /// This worker was told to stop.
    Stopped,
}

pub struct Worker<'a> {
    pub swarm: &'a Swarm,
    pub options: Options,
    pub stats: Stats,
    pub stop: &'a AtomicBool,
    run: &'a Runner<'a>,
    board: Mutex<Board>,
    busy: Mutex<HashSet<String>>,
    money: Mutex<(Option<Instant>, bool)>,
    started: f64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl<'a> Worker<'a> {
    pub fn new(swarm: &'a Swarm, options: Options, stop: &'a AtomicBool, run: &'a Runner<'a>) -> Worker<'a> {
        let (board, busy, money) = (Mutex::default(), Mutex::default(), Mutex::new((None, false)));
        Worker { swarm, options, stats: Stats::default(), stop, run, board, busy, money, started: now() }
    }

    /// Works until every task has a result (or the budget is spent, or it
    /// is told to stop), with a heartbeat in the bucket meanwhile. Returns
    /// the worker's figures.
    pub fn work(&self) -> Value {
        let (quit, beat) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|s| {
            s.spawn(move || {
                loop {
                    self.beat(false);
                    if beat.recv_timeout(BEAT_EVERY) != Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                        return;
                    }
                }
            });
            let slots: Vec<_> = (0..self.options.slots).map(|_| s.spawn(|| self.slot())).collect();
            for slot in slots {
                let _ = slot.join();
            }
            drop(quit);
        });
        self.beat(true);
        self.figures(true)
    }

    fn figures(&self, ended: bool) -> Value {
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let s = &self.stats;
        json!({
            "name": self.options.name, "host": crate::sys::os::host_name(), "slots": self.options.slots,
            "busy": lock(&self.busy).len(), "done": n(&s.done), "lost": n(&s.lost), "duplicate": n(&s.duplicate),
            "claims_tried": n(&s.claims_tried), "requests": n(&self.swarm.bucket.requests),
            "stopped_for_budget": s.stopped_for_budget.load(Ordering::Relaxed),
            "gave_up": s.gave_up.load(Ordering::Relaxed),
            "started": self.started, "at": now(), "ended": ended,
        })
    }

    fn beat(&self, ended: bool) {
        let key = self.swarm.key(&format!("workers/{}.json", self.options.name));
        if let Err(e) = self.swarm.bucket.put(&key, self.figures(ended).to_string().as_bytes(), Cond::Any) {
            note!("swarm: heartbeat: {e}");
        }
    }

    fn slot(&self) {
        let mut failing_since: Option<Instant> = None;
        while !self.stop.load(Ordering::Relaxed) {
            match self.round() {
                Ok(true) => failing_since = None,
                Ok(false) => return,
                Err(e) => {
                    note!("swarm: {e}");
                    // A store that keeps failing for a whole lease: give up
                    // (any hold this slot had has run out by now).
                    let since = *failing_since.get_or_insert_with(Instant::now);
                    if since.elapsed().as_secs_f64() >= self.swarm.lease {
                        note!("swarm: the bucket has failed for {:.0} s: this slot stops", self.swarm.lease);
                        self.stats.gave_up.store(true, Ordering::Relaxed);
                        return;
                    }
                    self.wait(1.0 + (dice() % 1000) as f64 / 1000.0);
                }
            }
        }
    }

    /// Waits up to `secs`, less if told to stop.
    fn wait(&self, secs: f64) {
        let until = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < until && !self.stop.load(Ordering::Relaxed) {
            pause(0.05);
        }
    }

    /// The tasks free to take, and whether any task has no result yet.
    /// Looked up for the whole process at most every two seconds, not once a slot.
    fn board(&self) -> Result<(Vec<String>, bool), String> {
        let mut b = lock(&self.board);
        if b.at.is_none_or(|at| at.elapsed() > LOOK_EVERY) {
            if b.tasks.is_none() || b.left.is_empty() {
                b.tasks = Some(self.swarm.ids("tasks", ".json")?);
            }
            let done: HashSet<String> = self.swarm.ids("results", ".json")?.into_iter().collect();
            // A hold written recently (by the store's clock) is alive: don't reach for that task.
            let claims = self.swarm.bucket.list(&self.swarm.key("claims/"))?;
            let fresh = |at: f64| claims.clock - at < self.swarm.lease;
            let held: HashSet<&str> =
                claims.objects.iter().filter(|(_, at)| fresh(*at)).map(|(k, _)| last(k)).collect();
            b.stale = claims.objects.iter().filter(|(_, at)| !fresh(*at)).map(|(k, _)| last(k).to_string()).collect();
            b.left = b.tasks.iter().flatten().filter(|t| !done.contains(*t)).cloned().collect();
            b.todo = b.left.iter().filter(|t| !held.contains(t.as_str())).cloned().collect();
            b.at = Some(Instant::now());
        }
        Ok((b.todo.clone(), !b.left.is_empty()))
    }

    fn over_budget(&self) -> Result<bool, String> {
        let mut money = lock(&self.money);
        if money.0.is_none_or(|at| at.elapsed() > BUDGET_EVERY) {
            let (spent, budget) = self.swarm.spend(0.0)?;
            *money = (Some(Instant::now()), budget.is_some_and(|b| spent >= b));
        }
        Ok(money.1)
    }

    /// One look for work: false once there is nothing more for this slot.
    fn round(&self) -> Result<bool, String> {
        let (mut todo, anything_left) = self.board()?;
        if self.over_budget()? {
            self.stats.stopped_for_budget.store(true, Ordering::Relaxed);
            return Ok(false); // the swarm's money is spent: take nothing more
        }
        if !anything_left {
            return Ok(false); // every task has a result
        }
        shuffle(&mut todo); // so that workers don't all reach for the same task
        for id in todo {
            if lock(&self.busy).contains(&id) {
                continue;
            }
            let mut hold = Hold::new(self.swarm, &id, &self.options.name);
            self.stats.claims_tried.fetch_add(1, Ordering::Relaxed);
            let stale = lock(&self.board).stale.contains(&id);
            let took = hold.take(stale)?;
            // Taken, by this slot or someone else: the other slots here needn't try.
            lock(&self.board).todo.retain(|t| *t != id);
            if !took {
                continue;
            }
            if self.swarm.bucket.get(&self.swarm.key(&format!("results/{id}.json")))?.is_some() {
                continue; // finished while we were looking: nothing to do
            }
            lock(&self.busy).insert(id.clone());
            let outcome = self.take_on(&id, &mut hold);
            lock(&self.busy).remove(&id);
            let counter = match outcome? {
                Outcome::Done => &self.stats.done,
                Outcome::Duplicate => &self.stats.duplicate,
                Outcome::Lost => &self.stats.lost,
                Outcome::Stopped => return Ok(false),
            };
            counter.fetch_add(1, Ordering::Relaxed);
            return Ok(true);
        }
        // Everything left is held by a live worker: wait for a result or an expiry.
        self.wait(0.5 + (dice() % 1000) as f64 / 1000.0);
        Ok(true)
    }

    fn take_on(&self, id: &str, hold: &mut Hold) -> Result<Outcome, String> {
        let key = self.swarm.key(&format!("tasks/{id}.json"));
        let obj = self.swarm.bucket.get(&key)?.ok_or_else(|| format!("{key} has gone"))?;
        let mut task: Value = serde_json::from_slice(&obj.body).map_err(|e| format!("{key}: {e}"))?;
        if !task.is_object() {
            return Err(format!("{key} is not a task"));
        }
        task["id"] = json!(id); // as the bucket names it
        (self.run)(self.swarm, &task, hold, self.stop)
    }
}

#[cfg(test)]
#[path = "swarm_tests.rs"]
mod tests;
