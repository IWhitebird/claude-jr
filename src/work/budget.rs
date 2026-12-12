// A group's shared budget (--group NAME --budget USD): every worker in the
// group adds what it spends to one file, and all of them stop when it is
// used up.

use super::task::{read_json, write_json};
use crate::store::config::data_dir;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

/// Set for a worker in a group: the file the group's spending is kept in.
pub const ENV: &str = "CLAUDE_JR_BUDGET";

/// The file for group `name`'s spending. A budget given now replaces the one
/// it had; without one the group must already exist.
pub fn open(name: &str, budget: Option<f64>) -> Result<PathBuf, String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!("a group's name is letters, digits, - _ and . only (got {name:?})"));
    }
    let dir = data_dir().join("groups");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{name}.json"));
    match (budget, path.exists()) {
        (Some(usd), _) => {
            let _lock = lock(&path).map_err(|e| e.to_string())?;
            let spent = read_json(&path).and_then(|v| v["spent_usd"].as_f64()).unwrap_or(0.0);
            write_json(&path, &json!({ "budget_usd": usd, "spent_usd": spent })).map_err(|e| e.to_string())?;
        }
        (None, false) => return Err(format!("group {name:?} has no budget yet: give --budget USD")),
        (None, true) => {}
    }
    Ok(path)
}

/// Holds the lock on a group's file while it lives. The lock is on a file
/// beside it, as the data itself is replaced whole by write_json.
fn lock(file: &Path) -> std::io::Result<fs::File> {
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(file.with_extension("lock"))?;
    f.lock()?;
    Ok(f)
}

/// Adds `usd` to what the group has spent and returns (spent, budget). The
/// file is locked meanwhile, so workers adding at once don't lose a sum, and
/// replaced whole, so a failed write leaves the old sums in place.
pub fn spend(file: &Path, usd: f64) -> Option<(f64, f64)> {
    let _lock = lock(file).ok()?;
    let mut v = read_json(file)?;
    let spent = v["spent_usd"].as_f64().unwrap_or(0.0) + usd;
    v["spent_usd"] = json!(spent);
    write_json(file, &v).ok()?;
    Some((spent, v["budget_usd"].as_f64().unwrap_or(f64::MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run in a child under `ulimit -f 1` by the test below: any write past
    /// 512 bytes fails there, as on a full disk.
    #[test]
    fn spend_child() {
        if let Some(file) = std::env::var_os("BUDGET_TEST_FILE") {
            assert_eq!(spend(Path::new(&file), 1.0), None);
        }
    }

    #[cfg(target_os = "linux")] // the file size limit behaves this way there
    #[test]
    fn a_failed_write_leaves_the_budget_whole() {
        let dir = std::env::temp_dir().join(format!("claude-jr-budget-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("g.json");
        // Over 512 bytes, so rewriting it fails in the child.
        let before = json!({ "budget_usd": 5.0, "spent_usd": 2.0, "pad": "x".repeat(800) });
        fs::write(&file, format!("{before:#}\n")).unwrap();
        let exe = std::env::current_exe().unwrap();
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg("trap '' XFSZ; ulimit -f 1; exec \"$0\" --exact work::budget::tests::spend_child --test-threads=1")
            .arg(&exe)
            .env("BUDGET_TEST_FILE", &file)
            .status()
            .unwrap();
        assert!(status.success());
        let after = read_json(&file).expect("the budget file is still whole JSON");
        assert_eq!((after["spent_usd"].as_f64(), after["budget_usd"].as_f64()), (Some(2.0), Some(5.0)));
        assert_eq!(spend(&file, 1.0), Some((3.0, 5.0)));
        fs::remove_dir_all(&dir).unwrap();
    }
}
