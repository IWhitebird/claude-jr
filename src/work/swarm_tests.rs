// Tests of the swarm against a fake S3 of its own: a thread with a
// TcpListener that keeps objects in memory and implements what the swarm
// uses (PUT with If-None-Match: * and If-Match, GET, ListObjectsV2 with
// LastModified and a Date header). Its clock can be moved on, so a hold goes
// stale without waiting for it.

use super::*;
use crate::api::bedrock::{Keys, hash};
use crate::work::bucket::{Bucket, encode};
use crate::work::swarm_run::{finish, upload};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Barrier};

#[derive(Default)]
struct Store {
    /// key -> (body, etag, written at by the store's clock)
    objects: BTreeMap<String, (Vec<u8>, String, f64)>,
    writes: u64,
    /// Added to the real time: the store's clock moved on.
    ahead: f64,
    /// How many listing pages were asked for.
    pages: u64,
    /// How many writes to apply and then hang up on without a reply.
    drop_replies: u64,
    /// How many reads to hang up on without a reply.
    fail_gets: u64,
}

struct Fake {
    url: String,
    store: Arc<Mutex<Store>>,
}

impl Fake {
    fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let store = Arc::new(Mutex::new(Store::default()));
        let shared = store.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let store = shared.clone();
                std::thread::spawn(move || serve(conn, &store));
            }
        });
        Fake { url, store }
    }

    fn swarm(&self, job: &str) -> Swarm {
        let keys = Keys { id: "AKID".into(), secret: "secret".into(), session: None, region: "us-east-1".into() };
        Swarm { bucket: Bucket::new(&self.url, "bucket", keys), job: job.into(), lease: 60.0 }
    }

    /// Moves the store's clock on.
    fn later(&self, secs: f64) {
        lock(&self.store).ahead += secs;
    }

    fn body(&self, key: &str) -> Option<Value> {
        lock(&self.store).objects.get(key).map(|o| serde_json::from_slice(&o.0).unwrap())
    }

    fn keys(&self, prefix: &str) -> Vec<String> {
        lock(&self.store).objects.keys().filter(|k| k.starts_with(prefix)).cloned().collect()
    }
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// (date, h, m, s) of a time.
fn parts(t: f64) -> ((i64, u32, u32), i64, i64, i64) {
    let secs = t as i64;
    let s = secs.rem_euclid(86_400);
    (crate::prompt::civil_from_days(secs.div_euclid(86_400)), s / 3600, s % 3600 / 60, s % 60)
}

/// As a header has it. (The day of the week is never read.)
fn http_date(t: f64) -> String {
    let ((y, m, d), h, mi, s) = parts(t);
    format!("Mon, {d:02} {} {y} {h:02}:{mi:02}:{s:02} GMT", MONTHS[m as usize - 1])
}

/// As a listing has it.
fn iso(t: f64) -> String {
    let ((y, m, d), h, mi, s) = parts(t);
    let ms = ((t - t.floor()) * 1000.0) as i64;
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z")
}

fn decode(text: &str) -> String {
    let b = text.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

type Reply = (u16, Vec<(String, String)>, Vec<u8>);

fn serve(mut conn: TcpStream, store: &Mutex<Store>) {
    let mut reader = BufReader::new(conn.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut words = line.split_whitespace();
    let (method, target) = (words.next().unwrap().to_string(), words.next().unwrap().to_string());
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        if h.trim().is_empty() {
            break;
        }
        let (k, v) = h.split_once(':').unwrap();
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    let head = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let mut body = vec![0; head("content-length").map_or(0, |n| n.parse().unwrap())];
    reader.read_exact(&mut body).unwrap();

    // Every request is signed, over a body whose hash it sends.
    assert!(head("authorization").unwrap().starts_with("AWS4-HMAC-SHA256 Credential=AKID/"));
    assert_eq!(head("x-amz-content-sha256").unwrap(), hash(&body[..]).unwrap());

    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let key = decode(path.strip_prefix("/bucket").unwrap().trim_start_matches('/'));
    let query: BTreeMap<String, String> = query
        .split('&')
        .filter(|q| !q.is_empty())
        .map(|q| q.split_once('=').unwrap())
        .map(|(k, v)| (k.into(), decode(v)))
        .collect();

    let mut s = lock(store);
    let clock = now() + s.ahead;
    let (status, mut extra, out): Reply = match method.as_str() {
        "PUT" => {
            let there = s.objects.get(&key).map(|o| o.1.clone());
            let refused = match (head("if-none-match"), head("if-match")) {
                (Some(_), _) => there.is_some(),
                (_, Some(tag)) => there.as_deref() != Some(tag.as_str()),
                _ => false,
            };
            if refused {
                (412, vec![], b"<Error><Code>PreconditionFailed</Code></Error>".to_vec())
            } else {
                s.writes += 1;
                let tag = format!("\"v{}\"", s.writes);
                s.objects.insert(key, (body, tag.clone(), clock));
                (200, vec![("etag".into(), tag)], vec![])
            }
        }
        "GET" if key.is_empty() => {
            assert_eq!(query.get("list-type").map(String::as_str), Some("2"));
            s.pages += 1;
            let prefix = query.get("prefix").cloned().unwrap_or_default();
            let max: usize = query["max-keys"].parse().unwrap();
            let after = query.get("continuation-token").cloned().unwrap_or_default();
            let all: Vec<_> = s.objects.iter().filter(|(k, _)| k.starts_with(&prefix) && **k > after).collect();
            let page = &all[..all.len().min(max)];
            let mut xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult \
                 xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>bucket</Name><IsTruncated>{}</IsTruncated>",
                all.len() > max
            );
            for (k, (b, tag, at)) in page {
                xml += &format!(
                    "<Contents><Key>{}</Key><LastModified>{}</LastModified><ETag>{}</ETag><Size>{}</Size></Contents>",
                    xml_escape(k),
                    iso(*at),
                    xml_escape(tag),
                    b.len()
                );
            }
            if all.len() > max {
                xml += &format!("<NextContinuationToken>{}</NextContinuationToken>", xml_escape(page[max - 1].0));
            }
            (200, vec![], (xml + "</ListBucketResult>").into_bytes())
        }
        "GET" => match s.objects.get(&key) {
            Some((b, tag, at)) => {
                (200, vec![("etag".into(), tag.clone()), ("last-modified".into(), http_date(*at))], b.clone())
            }
            None => (404, vec![], b"<Error><Code>NoSuchKey</Code></Error>".to_vec()),
        },
        _ => (405, vec![], vec![]),
    };
    if method == "GET" && !target.contains("list-type") && s.fail_gets > 0 {
        s.fail_gets -= 1;
        return; // the read fails in transit
    }
    if method == "PUT" && status == 200 && s.drop_replies > 0 {
        s.drop_replies -= 1;
        return; // applied, but the reply is lost
    }
    drop(s);
    extra.push(("date".into(), http_date(clock)));
    let mut reply = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n", out.len());
    for (k, v) in extra {
        reply += &format!("{k}: {v}\r\n");
    }
    let _ = conn.write_all(&[reply.as_bytes(), b"\r\n", &out].concat());
}

/// Runs `f` on `n` threads at once; what each returned.
fn at_once<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let gate = Barrier::new(n);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let (gate, f) = (&gate, &f);
                s.spawn(move || {
                    gate.wait();
                    f(i)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

#[test]
fn of_two_takers_one_wins() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    for task in ["a", "b", "c"] {
        let won = at_once(2, |i| Hold::new(&swarm, task, &format!("w{i}")).take(false).unwrap());
        assert_eq!(won.iter().filter(|w| **w).count(), 1, "{task}: {won:?}");
    }
    // And of many, still one; a fresh hold is not taken over even when asked.
    let won = at_once(12, |i| Hold::new(&swarm, "d", &format!("w{i}")).take(true).unwrap());
    assert_eq!(won.iter().filter(|w| **w).count(), 1);
    let claim = fake.body("jobs/j/claims/d").unwrap();
    assert!(claim["until"].as_f64().unwrap() > now() + 50.0, "{claim}");
}

#[test]
fn a_hold_is_renewed_and_noticed_once_lost() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let mut mine = Hold::new(&swarm, "t", "me");
    assert!(mine.take(false).unwrap());
    for _ in 0..3 {
        let before = lock(&fake.store).objects["jobs/j/claims/t"].1.clone();
        assert!(mine.renew().unwrap());
        assert_ne!(lock(&fake.store).objects["jobs/j/claims/t"].1, before, "a new version each time");
    }
    // Renewed, it stays fresh: nobody takes it over.
    fake.later(50.0);
    assert!(mine.renew().unwrap());
    fake.later(50.0);
    assert!(!Hold::new(&swarm, "t", "other").take(true).unwrap());
    // Left too long, someone else takes it, and the next renewal says it is lost.
    fake.later(61.0);
    let mut other = Hold::new(&swarm, "t", "other");
    assert!(other.take(true).unwrap() && other.took_over);
    assert!(!mine.renew().unwrap());
    assert!(!mine.renew().unwrap(), "and stays lost");
    assert!(other.renew().unwrap());
    assert_eq!(fake.body("jobs/j/claims/t").unwrap()["worker"], "other");
}

#[test]
fn a_renewal_whose_reply_was_lost_is_not_taken_for_a_lost_hold() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let mut mine = Hold::new(&swarm, "t", "me");
    assert!(mine.take(false).unwrap());
    // The renewal lands but its reply doesn't come back: an error, not "lost".
    lock(&fake.store).drop_replies = 1;
    assert!(mine.renew().is_err());
    // The next one finds the claim is still its own and renews it.
    assert!(mine.renew().unwrap());
    assert!(mine.renew().unwrap());
    assert_eq!(fake.body("jobs/j/claims/t").unwrap()["worker"], "me");
}

#[test]
fn a_renewal_that_landed_unanswered_still_counts_after_more_failures() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let mut mine = Hold::new(&swarm, "t", "me");
    assert!(mine.take(false).unwrap());
    // The renewal lands but its reply is lost.
    lock(&fake.store).drop_replies = 1;
    assert!(mine.renew().is_err());
    // The next one is refused, and the read that would show why fails too.
    lock(&fake.store).fail_gets = 2;
    assert!(mine.renew().is_err());
    // What is there is still the renewal that landed: the hold is this worker's.
    assert!(mine.renew().unwrap());
    assert!(mine.renew().unwrap());
    assert_eq!(fake.body("jobs/j/claims/t").unwrap()["worker"], "me");
}

#[test]
fn a_stale_hold_is_taken_over_by_exactly_one_of_several() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    for round in 0..5 {
        let task = format!("t{round}");
        assert!(Hold::new(&swarm, &task, "dead").take(false).unwrap());
        fake.later(61.0);
        let won = at_once(10, |i| {
            let mut h = Hold::new(&swarm, &task, &format!("w{i}"));
            h.take(true).unwrap().then_some(h.took_over)
        });
        let winners: Vec<_> = won.iter().flatten().collect();
        assert_eq!(winners, [&true], "round {round}: {won:?}");
        // Not stale by the listing's word: not taken over.
        assert!(!Hold::new(&swarm, &task, "late").take(false).unwrap());
    }
}

#[test]
fn the_first_result_stands() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let mut first = Hold::new(&swarm, "t", "first");
    assert!(first.take(false).unwrap());
    fake.later(61.0);
    let mut second = Hold::new(&swarm, "t", "second");
    assert!(second.take(true).unwrap());
    assert!(matches!(finish(&swarm, &second, "t", json!({ "said": 2 }), 0.0).unwrap(), Outcome::Done));
    assert!(matches!(finish(&swarm, &first, "t", json!({ "said": 1 }), 0.0).unwrap(), Outcome::Duplicate));
    let result = fake.body("jobs/j/results/t.json").unwrap();
    assert_eq!(
        (result["said"].as_i64(), result["worker"].as_str(), result["took_over"].as_bool()),
        (Some(2), Some("second"), Some(true))
    );
}

#[test]
fn uploading_keeps_the_hold_and_stops_once_it_is_lost() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let work = std::env::temp_dir().join(format!("claudejr-upload-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(work.join("out")).unwrap();
    for name in ["a.txt", "out/b.txt"] {
        std::fs::write(work.join(name), name).unwrap();
    }
    let supplied = [("a.txt".to_string(), "a.txt".to_string())];
    let (go, stop) = (AtomicBool::new(false), AtomicBool::new(true));
    let mut mine = Hold::new(&swarm, "t", "me");
    assert!(mine.take(false).unwrap());
    // The run ended late in the lease: uploading renews it, so nobody takes it over.
    fake.later(50.0);
    let files = upload(&swarm, &mut mine, "t", &work, &supplied, &go).unwrap();
    assert_eq!(files.ok(), Some((vec!["out/b.txt".to_string()], Vec::new())));
    fake.later(50.0);
    assert!(!Hold::new(&swarm, "t", "other").take(true).unwrap(), "renewed while uploading");
    // Told to stop: nothing more is uploaded.
    let mut keep = Hold::new(&swarm, "u", "me");
    assert!(keep.take(false).unwrap());
    assert!(matches!(upload(&swarm, &mut keep, "u", &work, &supplied, &stop).unwrap(), Err(Outcome::Stopped)));
    // Lost to another worker: nothing is uploaded over what its run makes.
    fake.later(61.0);
    let mut other = Hold::new(&swarm, "t", "other");
    assert!(other.take(true).unwrap());
    std::fs::write(work.join("out/b.txt"), "changed").unwrap();
    assert!(matches!(upload(&swarm, &mut mine, "t", &work, &supplied, &go).unwrap(), Err(Outcome::Lost)));
    let _ = std::fs::remove_dir_all(&work);
    assert_eq!(lock(&fake.store).objects["jobs/j/files/t/out/b.txt"].0, b"out/b.txt");
    assert!(fake.keys("jobs/j/files/u/").is_empty());
}

#[test]
fn the_bill_loses_no_ones_addition() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    assert_eq!(swarm.spend(1.0).unwrap(), (0.0, None), "no budget: nothing to add to");
    swarm.seed(&[], Some(100.0)).unwrap();
    swarm.seed(&[], Some(5.0)).unwrap(); // written once: the first budget stands
    at_once(8, |_| {
        for _ in 0..20 {
            swarm.spend(0.01).unwrap();
        }
    });
    assert_eq!(swarm.spend(0.0).unwrap(), (1.6, Some(100.0)));
}

#[test]
fn a_listing_goes_on_across_pages() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    {
        let mut s = lock(&fake.store);
        for n in 0..2345 {
            s.objects.insert(format!("jobs/j/tasks/{n:05}.json"), (vec![], "\"x\"".into(), 1_000.0 + n as f64));
        }
        s.objects.insert("jobs/j/tasks/a&b <c>.json".into(), (vec![], "\"x\"".into(), 0.0));
        s.objects.insert("jobs/other/tasks/x.json".into(), (vec![], "\"x\"".into(), 0.0));
    }
    let listing = swarm.bucket.list("jobs/j/tasks/").unwrap();
    assert_eq!(lock(&fake.store).pages, 3, "a thousand a page");
    assert_eq!(listing.objects.len(), 2346);
    assert_eq!(listing.objects[0], ("jobs/j/tasks/00000.json".to_string(), 1_000.0));
    assert_eq!(listing.objects[2344], ("jobs/j/tasks/02344.json".to_string(), 3_344.0));
    assert_eq!(listing.objects[2345].0, "jobs/j/tasks/a&b <c>.json");
    assert!((listing.clock - now()).abs() < 5.0, "the store's clock: {}", listing.clock);
    assert_eq!(encode("a&b <c>.json", true), "a%26b%20%3Cc%3E.json");
    assert!(swarm.bucket.list("jobs/none/").unwrap().objects.is_empty());
}

#[test]
fn workers_run_every_task_once_and_take_over_a_dead_ones() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let tasks: Vec<Value> = (0..30).map(|n| json!({ "id": format!("t{n}"), "prompt": "p" })).collect();
    assert_eq!(swarm.seed(&tasks, Some(100.0)).unwrap(), (30, 0));
    assert_eq!(swarm.seed(&tasks[..5], None).unwrap(), (0, 5), "each task is written once");
    // A worker that took t0 and died.
    assert!(Hold::new(&swarm, "t0", "dead").take(false).unwrap());
    fake.later(61.0);

    let runs: Mutex<BTreeMap<String, u32>> = Mutex::default();
    let runner: &Runner = &|swarm: &Swarm, task: &Value, hold: &mut Hold, _stop: &AtomicBool| {
        let id = task["id"].as_str().unwrap();
        *lock(&runs).entry(id.to_string()).or_default() += 1;
        std::thread::sleep(Duration::from_millis(20));
        finish(swarm, hold, id, json!({ "ok": true }), 0.01)
    };
    let stop = AtomicBool::new(false);
    let figures =
        at_once(3, |i| Worker::new(&swarm, Options { slots: 4, name: format!("w{i}") }, &stop, runner).work());
    let runs = lock(&runs);
    assert_eq!(runs.len(), 30);
    assert!(runs.values().all(|n| *n == 1), "{runs:?}");
    assert_eq!(fake.keys("jobs/j/results/").len(), 30);
    assert_eq!(figures.iter().map(|f| f["done"].as_u64().unwrap()).sum::<u64>(), 30, "{figures:?}");
    assert!(figures.iter().all(|f| f["ended"] == true && f["duplicate"] == 0 && f["lost"] == 0));
    assert_eq!(fake.body("jobs/j/results/t0.json").unwrap()["took_over"], true);
    assert_eq!(swarm.spend(0.0).unwrap().0, 0.3);

    let status = swarm.status().unwrap();
    let counts = (status["tasks"].as_u64(), status["results"].as_u64(), status["claims"].as_u64());
    assert_eq!(counts, (Some(30), Some(30), Some(30)));
    let workers = status["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 3);
    assert!(workers.iter().all(|w| w["ended"] == true && w["seconds_ago"].as_f64().unwrap() < 5.0), "{workers:?}");
}

#[test]
fn a_spent_budget_stops_workers_taking_more() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let tasks: Vec<Value> = (0..10).map(|n| json!({ "id": format!("t{n}"), "prompt": "p" })).collect();
    swarm.seed(&tasks, Some(0.05)).unwrap();
    let runs = AtomicU64::new(0);
    let runner: &Runner = &|swarm: &Swarm, task: &Value, hold: &mut Hold, _stop: &AtomicBool| {
        runs.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(1000));
        finish(swarm, hold, task["id"].as_str().unwrap(), json!({}), 0.03)
    };
    let stop = AtomicBool::new(false);
    let figures = Worker::new(&swarm, Options { slots: 1, name: "w".into() }, &stop, runner).work();
    // The second task brings the bill past the budget. The budget is read at
    // most every three seconds, so one or two more may be taken; not all ten.
    let n = runs.load(Ordering::Relaxed);
    assert!((2..=5).contains(&n), "{n} ran");
    assert_eq!(figures["stopped_for_budget"], true);
    assert_eq!(fake.keys("jobs/j/results/").len() as u64, n);
}

#[test]
fn a_worker_whose_bucket_keeps_failing_gives_up_after_a_lease() {
    // A port nobody listens on any more.
    let url = format!("http://{}", TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap());
    let keys = Keys { id: "AKID".into(), secret: "secret".into(), session: None, region: "us-east-1".into() };
    let swarm = Swarm { bucket: Bucket::new(&url, "bucket", keys), job: "j".into(), lease: 2.0 };
    let runner: &Runner = &|_: &Swarm, _: &Value, _: &mut Hold, _: &AtomicBool| unreachable!("nothing to take");
    let stop = AtomicBool::new(false);
    let started = Instant::now();
    let figures = Worker::new(&swarm, Options { slots: 2, name: "w".into() }, &stop, runner).work();
    assert_eq!(figures["gave_up"], true, "{figures}");
    // (Windows takes a couple of seconds to refuse each connection.)
    assert!(started.elapsed() < Duration::from_secs(90), "{:?}", started.elapsed());
}

#[test]
fn an_id_ending_in_the_suffix_keeps_it() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let tasks = [json!({ "id": "report.json", "prompt": "p" }), json!({ "id": "report", "prompt": "p" })];
    swarm.seed(&tasks, None).unwrap();
    assert_eq!(swarm.ids("tasks", ".json").unwrap(), ["report", "report.json"]);
}

#[test]
fn a_task_whose_files_cant_be_written_gets_that_as_its_result() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    // "a" as a file and as a folder: no worker can ever write both.
    let task = json!({ "id": "t", "prompt": "p", "files": { "a": "x", "a/b": "y" } });
    let mut hold = Hold::new(&swarm, "t", "me");
    assert!(hold.take(false).unwrap());
    let outcome = crate::work::swarm_run::run(&swarm, &task, &mut hold, &[], &AtomicBool::new(false));
    assert!(matches!(outcome, Ok(Outcome::Done)), "{:?}", outcome.err());
    let result = fake.body("jobs/j/results/t.json").unwrap();
    assert!(result["error"].as_str().unwrap().contains("a/b"), "{result}");
}

#[test]
fn a_file_at_a_folder_is_the_tasks_fault_whatever_error_the_os_gives() {
    // Windows refuses to open a folder for writing with "access denied"
    // ({"A/b", "a"} on a case-insensitive disk); that is still the task's.
    let dir = std::env::temp_dir().join(format!("claudejr-swarm-dir-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let at_folder = crate::work::swarm_run::unwritable(&denied, &dir);
    let at_file = crate::work::swarm_run::unwritable(&denied, &dir.join("f"));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(at_folder);
    assert!(!at_file, "no permission here is this machine's");
}

#[cfg(unix)] // /dev/full: a disk that is always full
#[test]
fn a_task_whose_files_this_machine_cant_write_is_left_for_another_worker() {
    let fake = Fake::start();
    let swarm = fake.swarm("j");
    let home = std::env::temp_dir().join(format!("claudejr-swarm-full-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join("work")).unwrap();
    std::os::unix::fs::symlink("/dev/full", home.join("work/f")).unwrap();
    let task = json!({ "id": "t", "prompt": "p", "files": { "f": "x" } });
    let mut hold = Hold::new(&swarm, "t", "me");
    assert!(hold.take(false).unwrap());
    let outcome = crate::work::swarm_run::run_in(&swarm, &task, "t", &mut hold, &[], &AtomicBool::new(false), &home);
    let _ = std::fs::remove_dir_all(&home);
    assert!(outcome.is_err(), "a full disk here is not the task's result");
    assert!(fake.body("jobs/j/results/t.json").is_none());
}
