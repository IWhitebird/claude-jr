// claudejr swarm: workers sharing a job's tasks through a bucket (the fake
// S3 in bench/s3mock.py) and running them against the fake API.

use super::common::*;

/// The fake S3, stopped with the test.
struct S3 {
    port: u16,
    _server: Mock,
}

fn s3() -> S3 {
    s3_refusing("")
}

/// The fake S3, answering 503 to a PUT of any key containing `refuse` (if not empty).
fn s3_refusing(refuse: &str) -> S3 {
    s3_with(refuse, "")
}

/// As s3_refusing, and answering 412 to a renewal of any key containing `lose` (if not empty).
fn s3_with(refuse: &str, lose: &str) -> S3 {
    let mut child = Command::new("python3")
        .args(["-I", &format!("{}/bench/s3mock.py", env!("CARGO_MANIFEST_DIR")), "0", refuse, lose])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("python3 is needed for the fake S3");
    let mut said = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut said).unwrap();
    let port = said.trim().parse().unwrap_or_else(|_| panic!("the fake S3 did not start (it said {said:?})"));
    S3 { port, _server: Mock(child) }
}

impl S3 {
    /// An object's body, read straight from the fake (which only checks that a request looks signed).
    fn get(&self, path: &str) -> String {
        let mut conn = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let ask = format!(
            "GET /swarm/{path} HTTP/1.1\r\nhost: x\r\nauthorization: AWS4-HMAC-SHA256 test\r\n\
             x-amz-content-sha256: x\r\nconnection: close\r\n\r\n"
        );
        conn.write_all(ask.as_bytes()).unwrap();
        let mut reply = String::new();
        conn.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{path}: {reply}");
        reply.split_once("\r\n\r\n").unwrap().1.to_string()
    }

    fn command(&self, e: &Env, args: &[&str]) -> Command {
        let mut cmd = e.command(args);
        cmd.env("CLAUDE_JR_SWARM_S3", format!("http://127.0.0.1:{}", self.port))
            .env("CLAUDE_JR_SWARM_BUCKET", "swarm")
            .env("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE")
            .env("AWS_SECRET_ACCESS_KEY", "secret");
        cmd
    }
}

#[test]
fn two_workers_share_a_job_and_each_task_has_one_result() {
    let e = Env::new();
    let s3 = s3();
    let tasks = e.root.join("tasks.jsonl");
    std::fs::write(
        &tasks,
        r#"{"id": "first", "prompt": "swarm task one", "files": {"notes.md": "kept as given\n", "src/a.txt": "a\n"}}

{"id": "second", "prompt": "swarm task two", "max_cost": 5}
{"id": "third", "prompt": "swarm task three", "model": "claude-haiku-5-5"}
"#,
    )
    .unwrap();
    let tasks = tasks.to_str().unwrap();
    let o = exec(s3.command(&e, &["swarm", "seed", "night", tasks, "--budget", "5"]));
    ok(&o);
    assert_eq!(o.out.trim(), "3 tasks added to night (0 were already there)");
    let o = exec(s3.command(&e, &["swarm", "seed", "night", tasks]));
    assert_eq!(o.out.trim(), "0 tasks added to night (3 were already there)", "{}", o.err);

    // Two workers at once, two slots each; both leave once every task has a result.
    let workers: Vec<_> = ["one", "two"]
        .map(|name| {
            let cmd = s3.command(&e, &["swarm", "work", "night", "--slots", "2", "--name", name, "-y"]);
            std::thread::spawn(move || exec(cmd))
        })
        .into_iter()
        .collect();
    let mut done = 0;
    for w in workers {
        let o = w.join().unwrap();
        ok(&o);
        let figures: serde_json::Value =
            serde_json::from_str(o.out.trim()).unwrap_or_else(|err| panic!("{err}: {}", o.out));
        assert_eq!((figures["lost"].as_u64(), figures["duplicate"].as_u64()), (Some(0), Some(0)), "{figures}");
        assert_eq!(figures["ended"], true);
        done += figures["done"].as_u64().unwrap();
    }
    assert_eq!(done, 3, "each task's result was written once");

    // Each task was run once: one first request per prompt.
    let firsts: Vec<String> = e
        .requests()
        .iter()
        .filter(|r| r["messages"].as_array().is_some_and(|m| m.len() == 1))
        .map(|r| r["messages"][0]["content"].to_string())
        .collect();
    for prompt in ["swarm task one", "swarm task two", "swarm task three"] {
        assert_eq!(firsts.iter().filter(|m| m.contains(prompt)).count(), 1, "{prompt}: {firsts:?}");
    }

    let mut spent = 0.0;
    for id in ["first", "second", "third"] {
        let result: serde_json::Value =
            serde_json::from_str(&s3.get(&format!("jobs/night/results/{id}.json"))).unwrap();
        assert_eq!((result["id"].as_str(), result["exit"].as_i64()), (Some(id), Some(0)), "{result:#}");
        assert!(["one", "two"].contains(&result["worker"].as_str().unwrap()));
        assert_eq!(result["report"]["ok"], true, "{result:#}");
        let cost = result["cost_usd"].as_f64().unwrap();
        assert!(cost > 0.0 && cost == result["report"]["cost_usd"].as_f64().unwrap());
        spent += cost;
        // What the run made is uploaded; what the task supplied, unchanged, is not.
        assert_eq!(result["files"], serde_json::json!(["demo.txt"]), "{result:#}");
        assert_eq!(s3.get(&format!("jobs/night/files/{id}/demo.txt")), "one\nTWO\nthree\n");
    }

    let o = exec(s3.command(&e, &["swarm", "status", "night"]));
    ok(&o);
    let status: serde_json::Value = serde_json::from_str(&o.out).unwrap_or_else(|err| panic!("{err}: {}", o.out));
    assert_eq!((status["tasks"].as_u64(), status["results"].as_u64()), (Some(3), Some(3)), "{status:#}");
    assert_eq!(status["budget_usd"], 5.0);
    assert!((status["spent_usd"].as_f64().unwrap() - spent).abs() < 1e-5, "{status:#}");
    let names: Vec<&str> = status["workers"].as_array().unwrap().iter().map(|w| w["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["one", "two"]);

    // Without a bucket, or with a bad task, it says so.
    let o = e.run(&["swarm", "status", "night"]);
    assert!(o.code == 2 && o.err.contains("CLAUDE_JR_SWARM_S3"), "{}", o.err);
    std::fs::write(e.root.join("bad.jsonl"), "{\"id\": \"a/b\", \"prompt\": \"x\"}\n").unwrap();
    let o = exec(s3.command(&e, &["swarm", "seed", "night", e.root.join("bad.jsonl").to_str().unwrap()]));
    assert!(o.code == 2 && o.err.contains("without slashes"), "{}", o.err);
    let o = e.run(&["swarm", "--help"]);
    assert!(o.code == 0 && o.out.contains("claudejr swarm work JOB"), "{}", o.out);
}

#[test]
fn a_run_whose_upload_fails_is_still_billed_and_its_result_written() {
    let e = Env::new();
    let s3 = s3_refusing("/files/");
    let tasks = e.root.join("tasks.jsonl");
    std::fs::write(&tasks, "{\"id\": \"only\", \"prompt\": \"swarm task one\"}\n").unwrap();
    let o = exec(s3.command(&e, &["swarm", "seed", "up", tasks.to_str().unwrap(), "--budget", "5"]));
    ok(&o);
    let mut cmd = s3.command(&e, &["swarm", "work", "up", "--slots", "1", "--name", "one", "-y"]);
    cmd.env("CLAUDE_JR_SWARM_LEASE", "3");
    let o = exec(cmd);
    ok(&o);
    let figures: serde_json::Value =
        serde_json::from_str(o.out.trim()).unwrap_or_else(|err| panic!("{err}: {} {}", o.out, o.err));
    assert_eq!((figures["done"].as_u64(), figures["gave_up"].as_bool()), (Some(1), Some(false)), "{figures} {}", o.err);

    // The run's cost is on the bill, and its result says what wasn't uploaded.
    let result: serde_json::Value = serde_json::from_str(&s3.get("jobs/up/results/only.json")).unwrap();
    let cost = result["cost_usd"].as_f64().unwrap();
    assert!(cost > 0.0, "{result:#}");
    assert_eq!(result["files"], serde_json::json!([]), "{result:#}");
    assert!(result["upload_failed"].to_string().contains("demo.txt"), "{result:#}");
    let o = exec(s3.command(&e, &["swarm", "status", "up"]));
    let status: serde_json::Value = serde_json::from_str(&o.out).unwrap_or_else(|err| panic!("{err}: {}", o.out));
    assert!((status["spent_usd"].as_f64().unwrap() - cost).abs() < 1e-5, "{status:#}");
}

#[test]
fn a_finished_run_whose_hold_is_lost_while_uploading_is_still_billed() {
    let e = Env::new();
    // Every renewal finds the hold taken over: the run (far shorter than a
    // third of the lease) ends, and the renewal before its upload finds it lost.
    let s3 = s3_with("", "/claims/");
    let tasks = e.root.join("tasks.jsonl");
    std::fs::write(&tasks, "{\"id\": \"only\", \"prompt\": \"swarm task one\"}\n").unwrap();
    let o = exec(s3.command(&e, &["swarm", "seed", "lost", tasks.to_str().unwrap(), "--budget", "0.000001"]));
    ok(&o);
    let mut cmd = s3.command(&e, &["swarm", "work", "lost", "--slots", "1", "--name", "one", "-y"]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut worker = cmd.spawn().unwrap();
    // Billed, the worker sees the budget spent and leaves; unbilled, it would
    // wait for the hold to expire and run the task again.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while worker.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _ = worker.kill();
    let o = worker.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    let o = exec(s3.command(&e, &["swarm", "status", "lost"]));
    let status: serde_json::Value = serde_json::from_str(&o.out).unwrap_or_else(|err| panic!("{err}: {}", o.out));
    assert!(status["spent_usd"].as_f64().unwrap() > 0.0, "{status:#} {out}");
    assert_eq!(status["results"].as_u64(), Some(0), "{status:#}");
    let figures: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or_else(|err| panic!("{err}: {out}"));
    assert_eq!((figures["lost"].as_u64(), figures["stopped_for_budget"].as_bool()), (Some(1), Some(true)), "{figures}");
}
