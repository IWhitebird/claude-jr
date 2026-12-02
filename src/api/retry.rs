// Waiting before a request is sent again. A request that failed is tried
// five times. One the API turned away only because it is busy (a rate limit,
// too many requests at once, "overloaded") wasn't worked on or billed, so it
// uses up no tries: it is sent again for as long as patience allows. A
// spending limit is the exception: waiting doesn't lift it.

use super::Cancelled;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// How long to keep asking an API that says it is rate-limited or overloaded.
pub(super) const BUSY_PATIENCE: Duration = Duration::from_secs(300);

/// The shortest pause before asking a busy API again, whatever it says.
const FLOOR: Duration = Duration::from_millis(100);

pub(super) fn backoff(attempt: u32, retry_after: Option<u64>) -> Duration {
    match retry_after {
        Some(s) => Duration::from_secs(s.min(60)),
        None => Duration::from_millis(500 << (attempt - 1).min(5)).min(Duration::from_secs(16)),
    }
}

/// Sleeps, unless Esc is pressed first.
pub(super) fn wait(d: Duration, cancel: &AtomicBool) -> Result<()> {
    let step = Duration::from_millis(100);
    let mut left = d;
    while !left.is_zero() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Cancelled.into());
        }
        let s = left.min(step);
        sleep(s);
        left -= s;
    }
    Ok(())
}

/// Since when the API has been turning one request away as busy, and how often.
#[derive(Default)]
pub(super) struct Busy {
    since: Option<Instant>,
    tries: u32,
}

impl Busy {
    /// Whether this is the first time the request was turned away.
    pub(super) fn first(&self) -> bool {
        self.tries == 1
    }

    /// Whole seconds spent being turned away.
    pub(super) fn secs(&self) -> u64 {
        self.since.map_or(0, |s| s.elapsed().as_secs())
    }

    /// How long to wait before asking again; None once patience has run out.
    pub(super) fn pause(&mut self, retry_after: Option<u64>, patience: Duration) -> Option<Duration> {
        let waited = self.since.get_or_insert_with(Instant::now).elapsed();
        let left = patience.checked_sub(waited).filter(|left| !left.is_zero())?;
        self.tries += 1;
        let base = match retry_after {
            // What the server asks for (never nothing at all), and more the
            // longer it has kept refusing.
            Some(s) => Duration::from_secs(s.min(60)).max(FLOOR) + (waited / 4).min(Duration::from_secs(60)),
            None => backoff(self.tries, None),
        };
        Some(spread(base).min(left))
    }
}

/// Whether a refusal says the account's spending limit is reached: it comes
/// as a 429 like a rate limit, but goes on until the account is changed.
/// (Anthropic marks it with a code in the error's details; OpenAI and those
/// who copy it call it "insufficient_quota".)
pub(super) fn spent_out(body: &str) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else { return false };
    let e = &v["error"];
    e["details"]["error_code"] == "enforced_spend_limit_reached"
        || e["code"] == "insufficient_quota"
        || e["type"] == "insufficient_quota"
}

/// Up to half as long again, differently in every process and at every call:
/// a thousand workers told "come back in five seconds" must not all come back
/// in the same instant.
fn spread(d: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let dice = std::collections::hash_map::RandomState::new().build_hasher().finish() % 1000;
    d + d.mul_f64(dice as f64 / 2000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_api_is_asked_again_until_patience_runs_out() {
        let mut busy = Busy::default();
        let patience = Duration::from_secs(300);
        // The server's own time, and up to half as long again.
        let first = busy.pause(Some(10), patience).unwrap();
        assert!(busy.first() && (Duration::from_secs(10)..Duration::from_secs(15)).contains(&first), "{first:?}");
        // With no time given, the pauses grow by themselves, to a limit.
        let mut quiet = Busy::default();
        let grown: Vec<Duration> = (0..9).map(|_| quiet.pause(None, patience).unwrap()).collect();
        assert!(grown[0] >= Duration::from_millis(500) && grown[0] < Duration::from_millis(750), "{grown:?}");
        assert!(grown[8] >= Duration::from_secs(16) && grown[8] < Duration::from_secs(24), "{grown:?}");
        assert!(!quiet.first());
        // A server's time is capped, and no pause is longer than the patience left.
        assert!(Busy::default().pause(Some(100_000), patience).unwrap() < Duration::from_secs(90));
        assert!(Busy::default().pause(Some(60), Duration::from_secs(3)).unwrap() <= Duration::from_secs(3));
        // A server that says "now" is still given a moment.
        assert!(Busy::default().pause(Some(0), patience).unwrap() >= FLOOR);
        // Out of patience: no more asking.
        assert!(Busy::default().pause(Some(1), Duration::ZERO).is_none());
        // (A machine that has only just started can't count back five minutes.)
        if let Some(long_ago) = Instant::now().checked_sub(Duration::from_secs(301)) {
            let mut late = Busy { since: Some(long_ago), tries: 9 };
            assert!(late.pause(Some(1), patience).is_none() && late.secs() >= 301);
        }
    }

    #[test]
    fn a_spending_limit_is_told_from_a_rate_limit() {
        let limit = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Number of concurrent requests has exceeded your limit."}}"#;
        let cap = r#"{"type":"error","error":{"type":"rate_limit_error","message":"You have reached your API usage limits.","details":{"error_code":"enforced_spend_limit_reached"}}}"#;
        let ramp = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down","details":{"error_code":"ramp_limit_exceeded"}}}"#;
        let quota = r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        assert!(spent_out(cap) && spent_out(quota));
        assert!(!spent_out(limit) && !spent_out(ramp) && !spent_out("<html>busy</html>") && !spent_out(""));
    }

    #[test]
    fn two_workers_told_the_same_time_come_back_at_different_times() {
        let pauses: std::collections::HashSet<Duration> = (0..40).map(|_| spread(Duration::from_secs(20))).collect();
        assert!(pauses.len() > 20, "only {} different pauses in 40", pauses.len());
        assert!(pauses.iter().all(|p| (Duration::from_secs(20)..Duration::from_secs(30)).contains(p)));
        assert_eq!(spread(Duration::ZERO), Duration::ZERO);
    }
}
