// Checkpoints for /rewind: before write or edit first changes a file in a
// turn, its original is copied to disk. Rewinding to a turn restores every
// file changed since, newest first.
//
// Only the index lives in memory. Changes made by shell commands aren't
// tracked.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// Files bigger than this aren't copied (and so can't be rewound).
const MAX_FILE: u64 = 10 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone)]
struct Entry {
    /// The turn: where its user message starts in the conversation.
    turn: usize,
    path: PathBuf,
    /// The copy of the original, or None if the file didn't exist yet.
    saved: Option<PathBuf>,
    /// Kept from a turn already cut (its restore failed): trying it again
    /// mustn't stop a rewind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    carried: bool,
}

#[derive(Default)]
pub struct Checkpoints(Mutex<State>);

#[derive(Default)]
struct State {
    dir: Option<PathBuf>,
    turn: usize,
    entries: Vec<Entry>,
    /// Files this session left uncopied (too big, or the copy failed), so a
    /// later change in the same turn doesn't save a changed version instead.
    skipped: Vec<(usize, PathBuf)>,
}

/// The index is read back from disk, so it is checked before use: the target
/// must be an absolute path without `..` or `.`, and the copy a plain file
/// directly inside `dir`.
fn check(e: &Entry, dir: &Path) -> Result<(), String> {
    let plain =
        |p: &Path| p.is_absolute() && !p.components().any(|c| matches!(c, Component::ParentDir | Component::CurDir));
    if !plain(&e.path) {
        return Err(format!("{}: not a plain absolute path, skipped", e.path.display()));
    }
    if let Some(copy) = &e.saved {
        let name_ok = copy.file_name().is_some_and(|n| Path::new(n).components().count() == 1);
        if copy.parent() != Some(dir) || !name_ok || copy.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("{}: backup is not inside the checkpoint folder, skipped", e.path.display()));
        }
    }
    Ok(())
}

/// Writes the index through a temp file in the same folder, then renames it.
fn write_index(dir: &Path, entries: &[Entry]) -> std::io::Result<()> {
    let lines: String = entries.iter().filter_map(|e| serde_json::to_string(e).ok()).map(|l| l + "\n").collect();
    // Nothing may have been saved yet (a rewind before any file changed).
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join("index.jsonl.tmp");
    std::fs::write(&tmp, lines)?;
    std::fs::rename(&tmp, dir.join("index.jsonl"))
}

impl Checkpoints {
    /// Where this session's copies go. Loads what earlier runs recorded.
    pub fn open(&self, dir: PathBuf) {
        let entries = std::fs::read_to_string(dir.join("index.jsonl"))
            .map(|t| {
                t.lines()
                    .filter_map(|l| serde_json::from_str::<Entry>(l).ok())
                    .filter(|e| check(e, &dir).is_ok())
                    .collect()
            })
            .unwrap_or_default();
        *self.0.lock().unwrap() = State { dir: Some(dir), turn: 0, entries, skipped: Vec::new() };
    }

    /// Forgets every checkpoint (the files stay as they are). After /compact
    /// the old turns are gone, so there's nothing to rewind to.
    pub fn clear(&self) {
        let mut s = self.0.lock().unwrap();
        s.entries.clear();
        s.skipped.clear();
        if let Some(dir) = &s.dir {
            let _ = write_index(dir, &[]);
        }
    }

    /// After the conversation is cut at `turn`, those turns are gone and
    /// their numbers will be reused by new ones. What is left for them (kept
    /// after a failed restore) moves to just before the cut, so new turns get
    /// their own checkpoints but a rewind further back still tries it.
    pub fn forget_from(&self, turn: usize) {
        let mut s = self.0.lock().unwrap();
        // Before turn 0 there's nothing to rewind to.
        s.entries.retain(|e| e.turn < turn || turn > 0);
        for e in s.entries.iter_mut().filter(|e| e.turn >= turn) {
            e.turn = turn - 1;
            e.carried = true;
        }
        s.skipped.retain(|(t, _)| *t < turn);
        if let Some(dir) = &s.dir {
            let _ = write_index(dir, &s.entries);
        }
    }

    /// Whether what a restore from `turn` left behind is all kept from turns
    /// already cut: then nothing of the current turns is waiting for a retry.
    pub fn only_carried_left(&self, turn: usize) -> bool {
        let s = self.0.lock().unwrap();
        let mut left = s.entries.iter().filter(|e| e.turn >= turn).peekable();
        left.peek().is_some() && left.all(|e| e.carried)
    }

    pub fn begin_turn(&self, turn: usize) {
        self.0.lock().unwrap().turn = turn;
    }

    /// Call before changing `path`. Copies it the first time in a turn.
    pub fn before_change(&self, path: &Path) {
        let mut s = self.0.lock().unwrap();
        let turn = s.turn;
        let Some(dir) = s.dir.clone() else { return };
        if s.entries.iter().any(|e| e.turn == turn && e.path == path)
            || s.skipped.iter().any(|(t, p)| *t == turn && p == path)
        {
            return;
        }
        let saved = if path.exists() {
            // Entries kept after a failed restore may already use a name.
            let mut n = s.entries.len();
            while s.entries.iter().any(|e| e.saved.as_deref() == Some(&dir.join(format!("{turn}-{n}")))) {
                n += 1;
            }
            let copy = dir.join(format!("{turn}-{n}"));
            if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_FILE)
                || std::fs::create_dir_all(&dir).is_err()
                || std::fs::copy(path, &copy).is_err()
            {
                s.skipped.push((turn, path.to_path_buf()));
                return;
            }
            Some(copy)
        } else {
            None
        };
        let entry = Entry { turn, path: path.to_path_buf(), saved, carried: false };
        if let Ok(line) = serde_json::to_string(&entry) {
            let _ = std::fs::create_dir_all(&dir);
            let index = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("index.jsonl"));
            if let Ok(mut f) = index {
                let _ = writeln!(f, "{line}");
            }
        }
        s.entries.push(entry);
    }

    /// Puts back every file changed in `turn` or later. Returns how many.
    /// Entries that can't be restored stay in the index for another try; the
    /// error names them, and comes with how many files were still restored.
    /// Entries that fail validation are dropped.
    pub fn restore_from(&self, turn: usize) -> Result<usize, (usize, String)> {
        let mut s = self.0.lock().unwrap();
        let dir = s.dir.clone().unwrap_or_default();
        s.skipped.retain(|(t, _)| *t < turn);
        let all = std::mem::take(&mut s.entries);
        let (undo, mut keep): (Vec<Entry>, Vec<Entry>) = all.into_iter().partition(|e| e.turn >= turn);
        let mut restored: Vec<PathBuf> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        // Each with its error; an older entry restored for the path supersedes it.
        let mut failed: Vec<(Entry, String)> = Vec::new();
        for e in undo.into_iter().rev() {
            if let Err(msg) = check(&e, &dir) {
                errors.push(msg);
                continue;
            }
            // A change that never happened (the edit was refused) needs no undoing.
            if let Some(copy) = &e.saved
                && std::fs::read(copy).is_ok_and(|was| std::fs::read(&e.path).is_ok_and(|is| is == was))
            {
                failed.retain(|(f, _)| f.path != e.path);
                continue;
            }
            let done = match &e.saved {
                Some(copy) => std::fs::copy(copy, &e.path).map(|_| ()),
                None => std::fs::remove_file(made(&e.path)).or_else(|err| match err.kind() {
                    std::io::ErrorKind::NotFound => Ok(()),
                    _ => Err(err),
                }),
            };
            match done {
                Ok(()) => {
                    failed.retain(|(f, _)| f.path != e.path);
                    if !restored.contains(&e.path) {
                        restored.push(e.path);
                    }
                }
                Err(err) => {
                    let msg = format!("couldn't restore {}: {err}", e.path.display());
                    failed.push((e, msg));
                }
            }
        }
        // The index is kept oldest first (failed is newest first).
        failed.reverse();
        for (e, msg) in failed {
            errors.push(msg);
            keep.push(e);
        }
        keep.sort_by_key(|e| e.turn);
        s.entries = keep;
        if let Some(Err(err)) = s.dir.as_ref().map(|d| write_index(d, &s.entries)) {
            errors.push(format!("couldn't update the checkpoint index: {err}"));
        }
        if errors.is_empty() { Ok(restored.len()) } else { Err((restored.len(), errors.join("; "))) }
    }
}

/// The file that writing to `path` made when nothing was there. A link that
/// led nowhere was there all along: what was made is its target.
fn made(path: &Path) -> PathBuf {
    let mut target = path.to_path_buf();
    for _ in 0..40 {
        let Ok(next) = std::fs::read_link(&target) else { break };
        target = target.parent().map_or(next.clone(), |d| d.join(&next));
    }
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_link_written_through_stays_and_an_unchanged_file_is_no_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = super::super::test_dir("checkpoint-link");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let (link, locked) = (dir.join(".env"), dir.join("gen.rs"));
        std::os::unix::fs::symlink("conf.local", &link).unwrap();
        std::fs::write(&locked, "locked").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
        cp.begin_turn(0);
        cp.before_change(&link);
        std::fs::write(&link, "X=1").unwrap(); // makes conf.local
        cp.before_change(&locked); // and the edit of gen.rs is then refused
        assert_eq!(cp.restore_from(0), Ok(1));
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is still there");
        assert!(!dir.join("conf.local").exists(), "what the write made is gone");
        assert_eq!(std::fs::read_to_string(&locked).unwrap(), "locked");
    }

    #[test]
    fn restores_newest_first() {
        let dir = super::super::test_dir("checkpoint");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "v1").unwrap();

        cp.begin_turn(1);
        cp.before_change(&a);
        std::fs::write(&a, "v2").unwrap();
        cp.before_change(&b); // b is new in turn 1
        std::fs::write(&b, "new").unwrap();

        cp.begin_turn(5);
        cp.before_change(&a);
        std::fs::write(&a, "v3").unwrap();

        // Back to before turn 5: a is v2 again, b stays.
        assert_eq!(cp.restore_from(5), Ok(1));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v2");
        assert!(b.exists());

        // Back to before turn 1, from a fresh index loaded off disk.
        let again = Checkpoints::default();
        again.open(dir.join("cp"));
        assert_eq!(again.restore_from(1), Ok(2));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");
        assert!(!b.exists());
    }

    fn index(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("cp/index.jsonl")).unwrap_or_default()
    }

    #[test]
    fn failed_entry_stays_for_another_try() {
        let dir = super::super::test_dir("checkpoint-fail");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "a1").unwrap();
        std::fs::write(&b, "b1").unwrap();
        cp.begin_turn(1);
        cp.before_change(&a);
        std::fs::write(&a, "a2").unwrap();
        cp.before_change(&b);
        std::fs::write(&b, "b2").unwrap();

        // Lose the backup of a (entry 0), keep b's.
        std::fs::remove_file(dir.join("cp/1-0")).unwrap();
        let (n, err) = cp.restore_from(1).unwrap_err();
        assert_eq!(n, 1);
        assert!(err.contains("a.txt"), "{err}");
        assert!(!err.contains("b.txt"), "{err}");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "b1");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a2");
        assert_eq!(index(&dir).lines().count(), 1);

        // Put the backup back and try again.
        std::fs::write(dir.join("cp/1-0"), "a1").unwrap();
        assert_eq!(cp.restore_from(1), Ok(1));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a1");
        assert_eq!(index(&dir), "");
    }

    #[test]
    fn a_new_turn_after_a_partial_rewind_keeps_the_failed_backup() {
        let dir = super::super::test_dir("checkpoint-reuse");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let (a, b, c) = (dir.join("a.txt"), dir.join("b.txt"), dir.join("c.txt"));
        std::fs::write(&a, "a1").unwrap();
        std::fs::write(&b, "b1").unwrap();
        std::fs::write(&c, "c1").unwrap();
        cp.begin_turn(4);
        cp.before_change(&b); // 4-0
        std::fs::write(&b, "b2").unwrap();
        cp.before_change(&a); // 4-1
        std::fs::write(&a, "a2").unwrap();

        // a can't be restored (its target is a folder for now); b is.
        std::fs::remove_file(&a).unwrap();
        std::fs::create_dir(&a).unwrap();
        let (n, _) = cp.restore_from(4).unwrap_err();
        assert_eq!(n, 1);
        std::fs::remove_dir(&a).unwrap();
        std::fs::write(&a, "a2").unwrap();

        // The conversation was cut, so turn 4 comes again and changes c.
        cp.begin_turn(4);
        cp.before_change(&c);
        std::fs::write(&c, "c2").unwrap();

        assert_eq!(cp.restore_from(4), Ok(2));
        assert_eq!(std::fs::read_to_string(&c).unwrap(), "c1");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a1", "a's backup wasn't overwritten");
    }

    #[test]
    fn a_kept_entry_that_fails_again_does_not_block_a_rewind() {
        let dir = super::super::test_dir("checkpoint-carried");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let a = dir.join("a.txt");
        std::fs::write(&a, "a1").unwrap();
        cp.begin_turn(4);
        cp.before_change(&a);
        std::fs::remove_file(&a).unwrap();
        std::fs::create_dir(&a).unwrap(); // a's target can never be written
        assert!(cp.restore_from(4).is_err());
        assert!(!cp.only_carried_left(4), "turn 4 is kept for a retry");
        cp.forget_from(4); // the conversation was cut anyway

        // Rewinding further back tries a again; it fails, but that mustn't stop the cut.
        assert_eq!(cp.restore_from(2).unwrap_err().0, 0);
        assert!(cp.only_carried_left(2));
        cp.forget_from(2);
        let again = Checkpoints::default();
        again.open(dir.join("cp"));
        assert!(again.restore_from(0).is_err());
        assert!(again.only_carried_left(0), "still known after reloading the index");
    }

    #[test]
    fn older_restore_supersedes_newer_failure() {
        let dir = super::super::test_dir("checkpoint-supersede");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let a = dir.join("a.txt");
        std::fs::write(&a, "v1").unwrap();
        cp.begin_turn(1);
        cp.before_change(&a); // 1-0 = v1
        std::fs::write(&a, "v2").unwrap();
        cp.begin_turn(5);
        cp.before_change(&a); // 5-1 = v2
        std::fs::write(&a, "v3").unwrap();

        // The newer backup is lost; the older one still puts back v1.
        std::fs::remove_file(dir.join("cp/5-1")).unwrap();
        assert_eq!(cp.restore_from(1), Ok(1));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");
        assert_eq!(index(&dir), "");

        // Even if the backup comes back, a retry can't put v2 over v1.
        std::fs::write(dir.join("cp/5-1"), "v2").unwrap();
        assert_eq!(cp.restore_from(1), Ok(0));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1");
    }

    #[test]
    fn tampered_entries_are_ignored() {
        let dir = super::super::test_dir("checkpoint-tamper");
        let cpdir = dir.join("cp");
        std::fs::create_dir_all(&cpdir).unwrap();
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        let victim = dir.join("v.txt");
        std::fs::write(&victim, "keep").unwrap();
        let entry = |path: &Path, saved: Option<PathBuf>| {
            serde_json::to_string(&Entry { turn: 1, path: path.to_path_buf(), saved, carried: false }).unwrap()
        };
        let lines = [
            entry(Path::new("v.txt"), None),                   // relative target
            entry(&dir.join("sub/../v.txt"), None),            // `..` in the target
            entry(&victim, Some(cpdir.join("../secret.txt"))), // `..` in the backup
            entry(&victim, Some(cpdir.join("sub/x"))),         // separator in the backup
            entry(&victim, Some(secret.clone())),              // backup outside the folder
        ];
        std::fs::write(cpdir.join("index.jsonl"), lines.join("\n")).unwrap();

        let cp = Checkpoints::default();
        cp.open(cpdir.clone());
        assert_eq!(cp.restore_from(0), Ok(0));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");

        // Entries that get past loading are still refused on restore.
        let bad = Entry { turn: 1, path: PathBuf::from("v.txt"), saved: None, carried: false };
        cp.0.lock().unwrap().entries.push(bad);
        let (_, err) = cp.restore_from(0).unwrap_err();
        assert!(err.contains("v.txt"), "{err}");
        assert_eq!(index(&dir), "");
    }

    #[test]
    fn files_outside_the_project_are_restored() {
        let proj = super::super::test_dir("checkpoint-proj");
        let other = super::super::test_dir("checkpoint-other");
        let cp = Checkpoints::default();
        cp.open(proj.join("cp"));
        let f = other.join("f.txt");
        std::fs::write(&f, "old").unwrap();
        cp.begin_turn(1);
        cp.before_change(&f);
        std::fs::write(&f, "new").unwrap();
        assert_eq!(cp.restore_from(1), Ok(1));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "old");
    }

    #[test]
    fn files_created_in_the_turn_are_removed() {
        let dir = super::super::test_dir("checkpoint-new");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let n = dir.join("new.txt");
        cp.begin_turn(2);
        cp.before_change(&n);
        std::fs::write(&n, "x").unwrap();
        assert_eq!(cp.restore_from(2), Ok(1));
        assert!(!n.exists());
    }

    #[test]
    fn a_file_is_copied_once_per_turn() {
        let dir = super::super::test_dir("checkpoint-once");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let a = dir.join("a.txt");
        std::fs::write(&a, "original").unwrap();
        cp.begin_turn(2);
        cp.before_change(&a);
        std::fs::write(&a, "second").unwrap();
        cp.before_change(&a);
        std::fs::write(&a, "third").unwrap();
        assert_eq!(index(&dir).lines().count(), 1, "the second change in a turn adds nothing");
        assert_eq!(cp.restore_from(2), Ok(1));
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "original",
            "back to before the turn, not before the last change"
        );
    }

    #[test]
    fn nothing_is_recorded_without_a_folder_or_for_huge_files() {
        let dir = super::super::test_dir("checkpoint-skip");
        let a = dir.join("a.txt");
        std::fs::write(&a, "x").unwrap();
        let cp = Checkpoints::default();
        cp.before_change(&a); // never opened: nothing to do
        assert_eq!(cp.restore_from(0), Ok(0));

        std::fs::create_dir_all(dir.join("cp")).unwrap();
        cp.open(dir.join("cp"));
        let big = dir.join("big.bin");
        std::fs::File::create(&big).unwrap().set_len(MAX_FILE + 1).unwrap();
        cp.begin_turn(0);
        cp.before_change(&big);
        assert_eq!(index(&dir), "", "files over 10 MB aren't copied, so can't be rewound");
        assert_eq!(cp.restore_from(0), Ok(0));
        let exact = dir.join("exact.bin");
        std::fs::File::create(&exact).unwrap().set_len(MAX_FILE).unwrap();
        cp.before_change(&exact);
        assert_eq!(index(&dir).lines().count(), 1, "exactly 10 MB is still copied");
    }

    #[test]
    fn a_skipped_file_is_not_copied_later_in_the_same_turn() {
        let dir = super::super::test_dir("checkpoint-skip-turn");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let big = dir.join("big.bin");
        std::fs::File::create(&big).unwrap().set_len(MAX_FILE + 1).unwrap();
        cp.begin_turn(3);
        cp.before_change(&big); // too big: skipped
        std::fs::write(&big, "intermediate").unwrap();
        cp.before_change(&big); // now small, but the turn's original was never saved
        std::fs::write(&big, "final").unwrap();
        assert_eq!(index(&dir), "", "the intermediate content isn't taken for the original");
        assert_eq!(cp.restore_from(3), Ok(0));
        assert_eq!(std::fs::read_to_string(&big).unwrap(), "final", "the file is left alone");

        // After the rewind, the same turn number is a new turn: it's copied again.
        cp.begin_turn(3);
        cp.before_change(&big);
        assert_eq!(index(&dir).lines().count(), 1);
    }

    #[test]
    fn a_file_that_cannot_be_copied_is_left_unrecorded() {
        let dir = super::super::test_dir("checkpoint-nocopy");
        let cp = Checkpoints::default();
        // The checkpoint folder's place is taken by a file, so nothing can be stored there.
        std::fs::write(dir.join("cp"), "in the way").unwrap();
        cp.open(dir.join("cp"));
        let a = dir.join("a.txt");
        std::fs::write(&a, "x").unwrap();
        cp.before_change(&a);
        assert!(dir.join("cp").is_file(), "nothing was recorded or created");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "x");
    }

    #[test]
    fn a_file_the_turn_created_may_already_be_gone() {
        let dir = super::super::test_dir("checkpoint-gone");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let new = dir.join("new.txt");
        cp.begin_turn(3);
        cp.before_change(&new);
        std::fs::write(&new, "created").unwrap();
        std::fs::remove_file(&new).unwrap(); // the user deleted it
        assert_eq!(cp.restore_from(3), Ok(1));
        assert_eq!(index(&dir), "", "the entry is spent");
    }

    #[test]
    fn rewinding_a_session_that_changed_no_files_is_fine() {
        let dir = super::super::test_dir("checkpoint-untouched");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        assert_eq!(cp.restore_from(0), Ok(0));
    }

    #[test]
    fn clearing_forgets_every_turn() {
        let dir = super::super::test_dir("checkpoint-clear");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let a = dir.join("a.txt");
        std::fs::write(&a, "v1").unwrap();
        cp.begin_turn(0);
        cp.before_change(&a);
        std::fs::write(&a, "v2").unwrap();
        cp.clear();
        assert_eq!(index(&dir), "");
        assert_eq!(cp.restore_from(0), Ok(0));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v2");
    }

    #[test]
    fn a_blocked_index_update_is_reported() {
        let dir = super::super::test_dir("checkpoint-index");
        let cp = Checkpoints::default();
        cp.open(dir.join("cp"));
        let a = dir.join("a.txt");
        std::fs::write(&a, "v1").unwrap();
        cp.begin_turn(0);
        cp.before_change(&a);
        std::fs::write(&a, "v2").unwrap();
        // A folder where the temp index file goes makes writing the new index fail.
        std::fs::create_dir(dir.join("cp/index.jsonl.tmp")).unwrap();
        let (n, err) = cp.restore_from(0).unwrap_err();
        assert_eq!(n, 1);
        assert!(err.starts_with("couldn't update the checkpoint index: "), "{err}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "v1", "the file itself was still restored");
    }
}
