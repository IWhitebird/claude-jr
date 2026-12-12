// memory: notes the model keeps about this user and project across sessions,
// in ~/.local/share/claude-jr/memory/<project>/MEMORY.md, one "- note" per
// line. The file is read into the system prompt when a session starts.

use super::{Output, def};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::LazyLock;

/// Kept small: it's in every request's system prompt.
const MAX_BYTES: usize = 8 * 1024;

pub static MEMORY: LazyLock<Box<RawValue>> = LazyLock::new(|| {
    def(json!({
        "name": "memory",
        "description": "Your notes about this user and project, kept across sessions and shown to you at the \
            start of each one. Add a short note when you learn something durable: a preference the user states, \
            a project convention, a command that works, a mistake to avoid. Remove notes that turn out wrong or \
            outdated. Don't save what's already in the code or the instruction files, or details of the current task.",
        "input_schema": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["add", "remove"] },
                "note": { "type": "string", "description": "For remove: the note, or a unique part of it" }
            },
            "required": ["action", "note"]
        }
    }))
});

/// This project's memory file.
#[cfg(test)]
pub fn path() -> PathBuf {
    path_in(&std::env::current_dir().unwrap_or_default())
}

fn path_in(cwd: &std::path::Path) -> PathBuf {
    crate::store::config::data_dir().join("memory").join(folder_name(cwd)).join("MEMORY.md")
}

/// The memory folder's name for a project folder: readable, plus a hash of
/// the whole path so that /a/my-app and /a/my_app get folders of their own
/// (case-folded on Windows, so one folder opened as C:\App and c:\app shares).
fn folder_name(cwd: &std::path::Path) -> String {
    let hash = crate::sys::path_key(cwd).iter().fold(0xcbf29ce484222325u64, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3) // FNV-1a
    });
    // Cut, so a deep path stays under the 255-byte limit on a file name.
    let mut name = legacy_name(cwd);
    let mut cut = name.len().min(200);
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    name.truncate(cut);
    format!("{name}-{hash:016x}")
}

/// The name folders had before the hash, which several projects could share.
fn legacy_name(cwd: &std::path::Path) -> String {
    cwd.to_string_lossy().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect()
}

/// The notes file's text.
fn read() -> Option<String> {
    read_in(&std::env::current_dir().ok()?)
}

/// Notes from before the hash are moved into the first project that reads
/// them, so other projects sharing the old folder name don't inherit them.
fn read_in(cwd: &std::path::Path) -> Option<String> {
    let file = path_in(cwd);
    match std::fs::read_to_string(&file) {
        Ok(text) => return Some(text),
        // Unreadable (not UTF-8, no permission): leave it, never move old notes over it.
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return None,
        Err(_) => {}
    }
    let old_dir = crate::store::config::data_dir().join("memory").join(legacy_name(cwd));
    let old = old_dir.join("MEMORY.md");
    if !old.is_file() {
        return None;
    }
    let moved =
        file.parent().is_some_and(|d| std::fs::create_dir_all(d).is_ok()) && std::fs::rename(&old, &file).is_ok();
    if moved {
        let _ = std::fs::remove_dir(&old_dir); // only if now empty
        std::fs::read_to_string(&file).ok()
    } else {
        std::fs::read_to_string(old).ok()
    }
}

/// The notes, for the system prompt.
pub fn load() -> Option<String> {
    read().filter(|t| !t.trim().is_empty())
}

pub fn update(input: &Value) -> Output {
    update_in(&std::env::current_dir().unwrap_or_default(), input)
}

fn update_in(cwd: &std::path::Path, input: &Value) -> Output {
    let note = input["note"].as_str().unwrap_or("").trim().replace('\n', " ");
    if note.is_empty() {
        return Err("the note is empty".into());
    }
    let file = path_in(cwd);
    let text = match read_in(cwd) {
        Some(text) => text,
        // There but unreadable (not UTF-8, no permission): don't write over it.
        None if !matches!(file.try_exists(), Ok(false)) => {
            return Err(format!("{}: can't read the notes file; fix or remove it first", file.display()));
        }
        None => String::new(),
    };
    let notes: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("- ")).collect();

    // Change only the note's own line: anything else the user wrote stays.
    let (out, count) = match input["action"].as_str() {
        Some("add") => {
            if notes.contains(&note.as_str()) {
                return Ok("Already noted.".into());
            }
            let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
            (format!("{text}{sep}- {note}\n"), notes.len() + 1)
        }
        Some("remove") => {
            let matching: Vec<usize> = text
                .lines()
                .enumerate()
                .filter(|(_, l)| l.strip_prefix("- ").is_some_and(|n| n.contains(&note)))
                .map(|(i, _)| i)
                .collect();
            match matching[..] {
                [i] => {
                    let out: String =
                        text.lines().enumerate().filter(|&(j, _)| j != i).map(|(_, l)| format!("{l}\n")).collect();
                    (out, notes.len() - 1)
                }
                [] => return Err("no note matches that".into()),
                _ => return Err(format!("{} notes match that; give more of the text", matching.len())),
            }
        }
        _ => return Err("action must be add or remove".into()),
    };

    // Only growth is refused: a remove from a file over the limit must still work.
    if out.len() > MAX_BYTES && input["action"] == "add" {
        return Err("memory is full (8 KB). Remove outdated notes first.".into());
    }
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&file, out).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(format!("Saved. {count} notes in memory."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_reads_correctly() {
        let d = MEMORY.get();
        assert!(!d.contains("\\\\"), "{d}");
        assert!(d.contains("shown to you at the start of each one"));
    }

    // These never reach the file write, so they can't disturb the notes the
    // other test makes (every test in the process shares one project's notes).
    #[test]
    fn bad_requests_are_refused_without_changing_anything() {
        super::super::test_home();
        let ask = |action: &str, note: &str| update(&json!({"action": action, "note": note}));
        assert_eq!(ask("add", "  \n ").unwrap_err(), "the note is empty");
        assert_eq!(update(&json!({"action": "add"})).unwrap_err(), "the note is empty");
        assert_eq!(ask("forget", "x").unwrap_err(), "action must be add or remove");
        assert_eq!(update(&json!({"note": "x"})).unwrap_err(), "action must be add or remove");
        assert_eq!(ask("remove", "no note could contain this zzq-unique").unwrap_err(), "no note matches that");
        assert_eq!(ask("add", &"x".repeat(9000)).unwrap_err(), "memory is full (8 KB). Remove outdated notes first.");
    }

    #[test]
    fn the_notes_file_lives_under_the_data_folder() {
        super::super::test_home();
        let file = path();
        assert!(file.starts_with(crate::store::config::data_dir().join("memory")));
        assert!(file.ends_with("MEMORY.md"));
        let folder = file.parent().unwrap().file_name().unwrap().to_string_lossy().into_owned();
        assert!(folder.chars().all(|c| c.is_alphanumeric() || c == '-'), "{folder}");
    }

    #[test]
    fn a_long_project_path_still_gives_a_valid_folder_name() {
        for long in ["/a".repeat(300), format!("/{}", "项目".repeat(100)), format!("/x/{}", "é".repeat(200))] {
            let name = folder_name(std::path::Path::new(&long));
            assert!(name.len() <= 255, "{} bytes", name.len());
            assert_ne!(name, folder_name(std::path::Path::new(&format!("{long}2"))));
        }
    }

    #[test]
    fn projects_whose_paths_differ_only_in_punctuation_get_their_own_folders() {
        let names: Vec<String> = ["/home/u/my-app", "/home/u/my_app", "/home/u/my/app", "/home/u/my app"]
            .iter()
            .map(|p| folder_name(std::path::Path::new(p)))
            .collect();
        for (i, a) in names.iter().enumerate() {
            assert!(a.chars().all(|c| c.is_alphanumeric() || c == '-'), "{a}");
            assert!(names[i + 1..].iter().all(|b| b != a), "{names:?}");
        }
        assert_eq!(folder_name(std::path::Path::new("/a/b")), folder_name(std::path::Path::new("/a/b")));
    }

    #[test]
    fn old_notes_go_to_one_project_only() {
        super::super::test_home();
        let (mine, other) = (std::path::Path::new("/zq/my-app"), std::path::Path::new("/zq/my_app"));
        let old_dir = crate::store::config::data_dir().join("memory").join(legacy_name(mine));
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("MEMORY.md"), "- my-app note\n").unwrap();
        assert_eq!(read_in(mine).unwrap(), "- my-app note\n");
        assert_eq!(std::fs::read_to_string(path_in(mine)).unwrap(), "- my-app note\n");
        assert_eq!(read_in(other), None);
        assert_eq!(read_in(mine).unwrap(), "- my-app note\n");
    }

    #[test]
    fn an_unreadable_notes_file_is_not_replaced_by_old_notes() {
        super::super::test_home();
        let mine = std::path::Path::new("/zq/latin1-app");
        let old_dir = crate::store::config::data_dir().join("memory").join(legacy_name(mine));
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("MEMORY.md"), "- stale note\n").unwrap();
        let file = path_in(mine);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let current = b"- caf\xe9 note\n"; // saved as Latin-1, not UTF-8
        std::fs::write(&file, current).unwrap();
        assert_eq!(read_in(mine), None);
        assert_eq!(std::fs::read(&file).unwrap(), current);
        assert!(old_dir.join("MEMORY.md").is_file());

        // Adding a note doesn't write over it either.
        let err = update_in(mine, &json!({"action": "add", "note": "x"})).unwrap_err();
        assert!(err.contains("can't read the notes file"), "{err}");
        assert_eq!(std::fs::read(&file).unwrap(), current);
        assert!(old_dir.join("MEMORY.md").is_file());
    }

    #[test]
    fn add_and_remove() {
        super::super::test_home();
        let add = |n: &str| update(&json!({"action": "add", "note": n}));
        assert_eq!(add("uses pnpm, not npm").unwrap(), "Saved. 1 notes in memory.");
        assert_eq!(add("uses pnpm, not npm").unwrap(), "Already noted.");
        add("tailwind for styles").unwrap();
        assert!(update(&json!({"action": "remove", "note": "s"})).unwrap_err().contains("2 notes match"));
        update(&json!({"action": "remove", "note": "pnpm"})).unwrap();
        assert_eq!(load().unwrap(), "- tailwind for styles\n");

        // Lines the user wrote by hand survive an add and a remove.
        let hand = "# Notes\n* starred\n-tight\n- tailwind for styles\n  continued\n- old note";
        std::fs::write(path(), hand).unwrap();
        assert_eq!(add("runs on musl").unwrap(), "Saved. 3 notes in memory.");
        update(&json!({"action": "remove", "note": "old note"})).unwrap();
        let want = "# Notes\n* starred\n-tight\n- tailwind for styles\n  continued\n- runs on musl\n";
        assert_eq!(load().unwrap(), want);

        // A file over the limit (edited by hand) can still be shrunk.
        let big: String = (0..400).map(|i| format!("- hand note number {i:04}\n")).collect();
        assert!(big.len() > MAX_BYTES + 100);
        std::fs::write(path(), &big).unwrap();
        assert!(add("one more").unwrap_err().contains("memory is full"));
        assert_eq!(update(&json!({"action": "remove", "note": "number 0007"})).unwrap(), "Saved. 399 notes in memory.");
        assert!(!load().unwrap().contains("number 0007"));
    }
}
