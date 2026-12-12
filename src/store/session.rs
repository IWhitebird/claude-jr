// Conversations stored as JSONL: a header line with the system prompt, then one
// message per line, exactly as sent to the API. The history is append-only,
// so the file is too.
//
// The file is also where the history lives while the app runs: once a message
// is saved, memory keeps only where its line is, and requests read it from
// there. A long session then takes no more memory than a short one.

use super::order::{Order, Shape};
use crate::sys::os::read_exact_at;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// One message: the JSON text that goes over the wire, or where that text is
/// in the session file.
pub struct Msg {
    pub user: bool,
    body: Body,
}

enum Body {
    Memory(String),
    Saved { file: Arc<File>, at: u64, len: usize },
}

impl Msg {
    pub fn new(role: &str, content: Value) -> Msg {
        // Written straight from `content`, in the order a JSON object would
        // have (content, then role), and with no room to spare: a pasted
        // megabyte would otherwise be copied once more and held at double size.
        #[derive(Serialize)]
        struct Line<'a> {
            content: &'a Value,
            role: &'a str,
        }
        let mut json = serde_json::to_string(&Line { content: &content, role }).expect("message serializes");
        json.shrink_to_fit();
        Msg { user: role == "user", body: Body::Memory(json) }
    }

    /// A message line of a session file, which starts at byte `at` of `file`.
    fn parse(line: &str, file: &Arc<File>, at: u64) -> Option<(Msg, Shape)> {
        let shape = super::order::shape(line)?;
        let mut msg = Msg { user: shape.user, body: Body::Memory(String::new()) };
        // A message with stored images is spliced together when it's sent,
        // which needs its text at hand.
        if shape.blank {
            msg.body = Body::Memory(super::order::without_blank_text(line)?);
        } else if crate::store::images::pieces(line).len() > 1 {
            msg.body = Body::Memory(line.to_string());
        } else {
            msg.body = Body::Saved { file: file.clone(), at, len: line.len() };
        }
        Some((msg, shape))
    }

    /// The message's JSON, read back from the session file if that's where it is.
    pub fn json(&self) -> Cow<'_, str> {
        match &self.body {
            Body::Memory(json) => Cow::Borrowed(json),
            Body::Saved { file, at, len } => {
                let mut buf = vec![0; *len];
                let read = read_exact_at(file, &mut buf, *at).ok().and_then(|()| String::from_utf8(buf).ok());
                Cow::Owned(read.unwrap_or_default())
            }
        }
    }

    /// The text the user typed, if this message started a turn (not tool
    /// results, reminders or shell output).
    pub fn prompt(&self) -> Option<String> {
        if !self.user {
            return None;
        }
        let content = self.content();
        if content.iter().any(|b| b["type"] == "tool_result") {
            return None;
        }
        content.iter().filter_map(|b| b["text"].as_str()).find(|t| !t.starts_with('<')).map(String::from)
    }

    pub fn has_results(&self) -> bool {
        self.content().iter().any(|b| b["type"] == "tool_result")
    }

    pub fn content(&self) -> Vec<Value> {
        let v: Value = serde_json::from_str(&self.json()).unwrap_or_default();
        match v.get("content") {
            Some(Value::Array(a)) => a.clone(),
            Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
            _ => Vec::new(),
        }
    }
}

impl crate::api::Message for Msg {
    fn text(&self) -> crate::api::Text<'_> {
        match &self.body {
            Body::Memory(json) => crate::api::Text::Memory(json),
            Body::Saved { file, at, len } => crate::api::Text::Saved { file, at: *at, len: *len },
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    system: String,
}

/// Which saved session to open.
pub enum Pick {
    Latest,
    /// By name (set with /rename) or by id (the file name without .jsonl).
    Named(String),
}

/// A loaded session: where to keep saving, plus what it held.
pub struct Loaded {
    pub session: Session,
    /// The session is open in another window, so this is a copy of it that
    /// goes its own way from here.
    pub copy: bool,
    pub system: String,
    pub messages: Vec<Msg>,
    /// Messages left out because the file was damaged (see order.rs).
    pub dropped: usize,
}

/// One line of `--sessions`.
pub struct Summary {
    pub id: String,
    pub name: Option<String>,
    pub messages: usize,
    pub first_prompt: String,
    pub modified: SystemTime,
}

pub struct Session {
    path: PathBuf,
    file: Option<Arc<File>>,
    /// How many messages are already in the file.
    saved: usize,
    pub name: Option<String>,
    /// Saving failed last time (a full disk, say); it is tried again with each save.
    failing: bool,
    /// A cut (/rewind, /compact) that couldn't be written yet: it goes in
    /// before any message does.
    cut: Option<usize>,
}

/// Lines starting with this hold session metadata, not messages.
const META: &str = "{\"meta\":";

/// A metadata line: `{"meta":{"name":"..."}}` or `{"meta":{"truncate":12}}`.
/// They're replayed in order when a session is loaded.
#[derive(Serialize, Deserialize)]
struct Meta {
    meta: MetaFields,
}

#[derive(Serialize, Deserialize, Default)]
struct MetaFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// Keep only the first this-many messages (/rewind, /compact).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    truncate: Option<usize>,
}

impl Session {
    pub fn new() -> Session {
        // Named by when it started, so they sort by age, and by which process
        // started it: runs launched side by side in one folder can begin in
        // the same millisecond, and must not share a file.
        static LAST: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        // Never the same twice in one process either.
        let ms = {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            *last = now.max(*last + 1);
            *last
        };
        let path = dir().join(format!("{ms}-{}.jsonl", std::process::id()));
        Session { path, file: None, saved: 0, name: None, failing: false, cut: None }
    }

    pub fn load(pick: &Pick) -> Option<Loaded> {
        let files = files().into_iter().rev();
        let (path, Read { system, name, messages, dropped }) = match pick {
            // The newest that holds a conversation: a file whose first save
            // failed (a full disk) has nothing in it to continue.
            Pick::Latest => {
                files.filter_map(|p| Some((read(&p)?, p))).find(|(r, _)| !r.messages.is_empty()).map(|(r, p)| (p, r))?
            }
            Pick::Named(want) => {
                let path = files
                    .into_iter()
                    .find(|p| stem(p) == *want || read(p).is_some_and(|r| r.name.as_deref() == Some(want)))?;
                let read = read(&path)?;
                (path, read)
            }
        };
        let mut session = Session { path, file: None, saved: messages.len(), name, failing: false, cut: None };
        // Two windows writing one conversation would leave a file that is
        // neither's. Whoever has it open keeps it; a latecomer gets a new
        // file, which the first save fills with everything so far.
        let opened = session.open(&system).ok();
        let copy = opened.as_ref().is_some_and(|(_, ours)| !ours);
        session.file = opened.map(|(file, _)| file);
        if copy {
            session = Session { name: session.name, ..Session::new() };
        }
        Some(Loaded { session, copy, system, messages, dropped })
    }

    /// Saved sessions for this directory, oldest first.
    pub fn list() -> Vec<Summary> {
        files()
            .iter()
            .filter_map(|p| {
                let Read { name, messages, .. } = read(p)?;
                if messages.is_empty() && name.is_none() {
                    return None;
                }
                let first_prompt = messages.iter().find_map(Msg::prompt).unwrap_or_default();
                let modified = fs::metadata(p).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
                Some(Summary { id: stem(p), name, messages: messages.len(), first_prompt, modified })
            })
            .collect()
    }

    /// Appends finished messages, and from then on they are read from the
    /// file instead of being kept in memory. A trailing user prompt is held
    /// back because the next turn may still add to it. Tool results are
    /// written at once: they are what tells a resumed session the tools ran.
    ///
    /// Messages that can't be written stay in memory and are tried again with
    /// the next save. The first failure in a row is returned, to be shown.
    pub fn save(&mut self, system: &str, messages: &mut [Msg]) -> Option<String> {
        let end = match messages.last() {
            Some(m) if m.user && !m.has_results() => messages.len() - 1,
            _ => messages.len(),
        };
        if end <= self.saved {
            return None;
        }
        // Messages after a cut the file doesn't know of would be read as
        // following the ones it cut.
        if let Some(len) = self.cut {
            let meta = Meta { meta: MetaFields { truncate: Some(len), ..Default::default() } };
            match serde_json::to_vec(&meta).map_err(std::io::Error::from).and_then(|j| self.line(system, &j)) {
                Ok(_) => self.cut = None,
                Err(e) if !std::mem::replace(&mut self.failing, true) => return Some(self.unsaved(&e)),
                Err(_) => return None,
            }
        }
        // Written one message at a time: a copy of everything unsaved would
        // double the memory a long turn needs.
        for m in &mut messages[self.saved..end] {
            // (A message can already be in a file: another session's, which
            // this one is a copy of.)
            let json = m.json();
            let end = match self.line(system, json.as_bytes()) {
                Ok(end) => end,
                Err(e) if !std::mem::replace(&mut self.failing, true) => return Some(self.unsaved(&e)),
                Err(_) => return None,
            };
            self.failing = false;
            self.saved += 1;
            if let Some(file) = &self.file
                && crate::store::images::pieces(&json).len() == 1
            {
                let len = json.len();
                m.body = Body::Saved { file: file.clone(), at: end - 1 - len as u64, len };
            }
        }
        None
    }

    fn unsaved(&self, e: &std::io::Error) -> String {
        format!(
            "Couldn't save the conversation to {} ({e}). It is kept in memory, and saved once that works again.",
            self.path.display()
        )
    }

    /// Names the session; the newest name wins when it's loaded again.
    pub fn rename(&mut self, system: &str, name: &str) {
        if self.meta(system, MetaFields { name: Some(name.to_string()), ..Default::default() }) {
            self.name = Some(name.to_string());
        }
    }

    /// Whether the first `len` messages are already in the file.
    pub fn is_saved(&self, len: usize) -> bool {
        len <= self.saved
    }

    /// Records that the conversation was cut back to its first `len` messages.
    /// If that can't be written now, it is written by the next save.
    pub fn truncate(&mut self, system: &str, len: usize) {
        if len < self.saved {
            let wrote = self.meta(system, MetaFields { truncate: Some(len), ..Default::default() });
            self.cut = if wrote { None } else { Some(self.cut.map_or(len, |c| c.min(len))) };
            self.saved = len;
        }
    }

    /// The folder for this session's /rewind copies.
    pub fn checkpoint_dir(&self) -> PathBuf {
        let parent = self.path.parent().map(Path::to_path_buf).unwrap_or_default();
        parent.join("checkpoints").join(stem(&self.path))
    }

    fn meta(&mut self, system: &str, fields: MetaFields) -> bool {
        let Ok(mut line) = serde_json::to_vec(&Meta { meta: fields }) else { return false };
        line.push(b'\n');
        self.append(system, &line)
    }

    /// Appends one message as a line and returns where the line ends. It goes
    /// out in a single write, so another window writing to the same session
    /// can't land in the middle of it, and where this write ended is where
    /// the line ends whoever else has been appending. A line that couldn't be
    /// finished is taken back off, so the next one doesn't run into it.
    fn line(&mut self, system: &str, json: &[u8]) -> std::io::Result<u64> {
        if self.file.is_none() {
            self.file = Some(self.open(system)?.0);
        }
        let file = self.file.as_deref().ok_or_else(|| std::io::Error::other("no file"))?;
        let before = file.metadata()?.len();
        let written = write_line(file, json);
        if written.is_err() {
            let _ = file.set_len(before);
        }
        written
    }

    fn append(&mut self, system: &str, bytes: &[u8]) -> bool {
        if self.file.is_none() {
            self.file = self.open(system).ok().map(|(file, _)| file);
        }
        let Some(f) = self.file.as_deref() else { return false };
        let Ok(before) = f.metadata().map(|m| m.len()) else { return false };
        // Half a line taken back off, as in line().
        let wrote = (&*f).write_all(bytes).is_ok();
        if !wrote {
            let _ = f.set_len(before);
        }
        wrote
    }

    /// The session's file, ready to be added to, and whether it is ours:
    /// false if another process has it open.
    fn open(&self, system: &str) -> std::io::Result<(Arc<File>, bool)> {
        if let Some(dir) = self.path.parent() {
            crate::sys::os::private_dir(dir)?;
        }
        let mut f = crate::sys::os::owner_only(OpenOptions::new().create(true).read(true).append(true), 0o600)
            .open(&self.path)?;
        // One written before files were made private.
        let _ = crate::sys::os::keep_to_owner(&f, 0o600);
        // Empty: new, or its header couldn't be written last time.
        if f.metadata()?.len() == 0 {
            let mut line = serde_json::to_vec(&Header { system: system.to_string() })?;
            line.push(b'\n');
            if let Err(e) = f.write_all(&line) {
                // Half a header would make the whole file unreadable.
                let _ = f.set_len(0);
                return Err(e);
            }
        } else if !ends_with_newline(&f) {
            // The last write was cut off (a crash, a full disk). What comes
            // next must start its own line, or it would be lost with it.
            f.write_all(b"\n")?;
        }
        // Held for as long as the session is open.
        let ours = crate::sys::os::claim(&f);
        Ok((Arc::new(f), ours))
    }
}

/// Appends `json` and a newline; returns where the line ends.
fn write_line(mut file: &File, json: &[u8]) -> std::io::Result<u64> {
    if cfg!(windows) {
        // Windows writes the pieces of a vectored write one at a time, so
        // the line is put together first.
        file.write_all(&[json, b"\n"].concat())?;
        return file.stream_position();
    }
    let wrote = file.write_vectored(&[std::io::IoSlice::new(json), std::io::IoSlice::new(b"\n")])?;
    // Only a full disk or the like writes less; finish the line then.
    if wrote < json.len() {
        file.write_all(&json[wrote..])?;
    }
    if wrote <= json.len() {
        file.write_all(b"\n")?;
    }
    file.stream_position()
}

fn ends_with_newline(f: &File) -> bool {
    let Ok(len) = f.metadata().map(|m| m.len()) else { return true };
    let mut last = [0];
    len == 0 || (read_exact_at(f, &mut last, len - 1).is_ok() && last[0] == b'\n')
}

/// Session files for this directory, oldest first (names are millisecond timestamps).
fn files() -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir()) else { return Vec::new() };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files
}

struct Read {
    system: String,
    name: Option<String>,
    messages: Vec<Msg>,
    dropped: usize,
}

/// Replays a session file: header, then messages and metadata in order. The
/// messages stay in the file; only where each one is gets remembered.
fn read(path: &Path) -> Option<Read> {
    let file = Arc::new(File::open(path).ok()?);
    let mut lines = BufReader::new(&*file);
    let mut line = String::new();
    let mut at = lines.read_line(&mut line).ok()? as u64;
    let header: Header = serde_json::from_str(&line).ok()?;
    let (mut name, mut messages, mut order) = (None, Vec::new(), Order::default());
    loop {
        line.clear();
        let start = at;
        match lines.read_line(&mut line) {
            Ok(n) if n > 0 => at += n as u64,
            _ => break,
        }
        let line = line.trim_end_matches('\n');
        if !line.starts_with(META) {
            // Whatever the file has been through, what is replayed is a
            // conversation the API takes.
            match Msg::parse(line, &file, start) {
                Some((msg, shape)) => order.take(&mut messages, msg, shape),
                None if line.trim().is_empty() => {}
                None => order.dropped += 1,
            }
            continue;
        }
        let Ok(Meta { meta }) = serde_json::from_str::<Meta>(line) else { continue };
        if let Some(n) = meta.truncate {
            messages.truncate(n);
            order.cut(messages.len());
        }
        name = meta.name.or(name);
    }
    Some(Read { system: header.system, name, messages, dropped: order.dropped })
}

fn stem(p: &Path) -> String {
    p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Sessions are grouped by working directory.
fn dir() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    let name: String = cwd.to_string_lossy().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    crate::store::config::data_dir().join("sessions").join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_rename_truncate_and_load() {
        crate::tools::test_home();
        let msg = |role: &str, text: &str| Msg::new(role, json!([{ "type": "text", "text": text }]));
        let mut s = Session::new();
        // Agent tests start sessions too; the same millisecond must not mean the same file.
        s.path.set_file_name(format!("{}-main.jsonl", stem(&s.path)));
        let id = stem(&s.path);
        let mut messages = vec![msg("user", "first"), msg("assistant", "one"), msg("user", "second")];

        // A trailing user message is held back until its turn finishes.
        s.save("SYSTEM", &mut messages);
        assert_eq!(s.saved, 2);
        messages.push(msg("assistant", "two"));
        s.save("SYSTEM", &mut messages);
        s.rename("SYSTEM", "my work");
        s.truncate("SYSTEM", 2); // rewind to before "second"
        s.save(
            "SYSTEM",
            &mut [msg("user", "first"), msg("assistant", "one"), msg("user", "again"), msg("assistant", "ok")],
        );

        let loaded = Session::load(&Pick::Named("my work".into())).expect("found by name");
        assert_eq!(loaded.system, "SYSTEM");
        assert_eq!(loaded.session.name.as_deref(), Some("my work"));
        let prompts: Vec<String> = loaded.messages.iter().filter_map(Msg::prompt).collect();
        assert_eq!(prompts, ["first", "again"]);
        assert!(Session::load(&Pick::Named(id)).is_some(), "found by id too");
        assert!(Session::list().iter().any(|s| s.name.as_deref() == Some("my work") && s.messages == 4));
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        crate::tools::test_home();
        let mut s = Session::new();
        s.path.set_file_name(format!("{}-private.jsonl", stem(&s.path)));
        let dir = s.path.parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        s.save("SYSTEM", &mut [Msg::new("user", json!("secret")), Msg::new("assistant", json!("ok"))]);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&s.path), 0o600, "the transcript");
        assert_eq!(mode(&dir), 0o700, "the folder it is in");
    }

    #[test]
    fn tool_results_are_saved_even_when_they_end_the_conversation() {
        crate::tools::test_home();
        let mut s = Session::new();
        // Another test may have taken the same millisecond-stamped name.
        s.path.set_file_name(format!("{}-results.jsonl", stem(&s.path)));
        let id = stem(&s.path);
        let mut messages = vec![
            Msg::new("user", json!([{ "type": "text", "text": "run it" }])),
            Msg::new("assistant", json!([{ "type": "tool_use", "id": "t1", "name": "bash", "input": {} }])),
            Msg::new("user", json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "hi" }])),
        ];
        // The turn stopped (error, cancel) right after the tools ran.
        s.save("SYSTEM", &mut messages);
        let loaded = Session::load(&Pick::Named(id)).expect("found by id");
        assert_eq!(loaded.messages.len(), 3, "the real result was saved");
        assert!(loaded.messages[2].user && loaded.messages[2].json().contains("\"hi\""));
        assert!(s.is_saved(3));
    }

    #[test]
    fn saved_messages_live_in_the_file_and_read_back_the_same() {
        crate::tools::test_home();
        let mut s = Session::new();
        s.path.set_file_name(format!("{}-disk.jsonl", stem(&s.path)));
        let id = stem(&s.path);
        let text = |n: usize| json!([{ "type": "text", "text": format!("message {n} \u{1F600} \"quoted\"\nline") }]);
        let mut messages = vec![Msg::new("user", text(0)), Msg::new("assistant", text(1))];
        let before: Vec<String> = messages.iter().map(|m| m.json().into_owned()).collect();
        s.save("SYSTEM", &mut messages);
        assert!(messages.iter().all(|m| matches!(m.body, Body::Saved { .. })), "nothing is kept in memory");
        // Something else appending to the file (a second window on the same
        // session) must not shift where later messages are found.
        fs::OpenOptions::new().append(true).open(&s.path).unwrap().write_all(b"{\"meta\":{}}\n").unwrap();
        s.rename("SYSTEM", "disk");
        messages.push(Msg::new("user", text(2)));
        messages.push(Msg::new("assistant", text(3)));
        s.save("SYSTEM", &mut messages);
        let after: Vec<String> = messages.iter().map(|m| m.json().into_owned()).collect();
        assert_eq!(after[..2], before[..]);
        assert_eq!(messages[3].content()[0]["text"], text(3)[0]["text"]);

        let loaded = Session::load(&Pick::Named(id)).unwrap();
        assert!(loaded.messages.iter().all(|m| matches!(m.body, Body::Saved { .. })));
        let reloaded: Vec<String> = loaded.messages.iter().map(|m| m.json().into_owned()).collect();
        assert_eq!(reloaded, after);
        assert_eq!(loaded.messages.iter().map(|m| m.user).collect::<Vec<_>>(), [true, false, true, false]);
    }

    #[test]
    fn a_message_with_a_stored_image_stays_in_memory() {
        crate::tools::test_home();
        let mut s = Session::new();
        s.path.set_file_name(format!("{}-image.jsonl", stem(&s.path)));
        let id = stem(&s.path);
        let png = crate::tools::test_dir("session-image").join("x.png");
        fs::write(&png, b"\x89PNG\r\n\x1a\nnot much of a picture").unwrap();
        let image = crate::store::images::block(&png).unwrap();
        let mut messages =
            vec![Msg::new("user", json!([image])), Msg::new("assistant", json!([{ "type": "text", "text": "ok" }]))];
        assert!(crate::store::images::pieces(&messages[0].json()).len() > 1, "the test's marker is a real one");
        s.save("SYSTEM", &mut messages);
        assert!(matches!(messages[0].body, Body::Memory(_)), "its image is spliced in when it's sent");
        assert!(matches!(messages[1].body, Body::Saved { .. }));
        let loaded = Session::load(&Pick::Named(id)).unwrap();
        assert!(matches!(loaded.messages[0].body, Body::Memory(_)));
        assert_eq!(loaded.messages[0].json(), messages[0].json());
    }

    /// A session file with `body` after the header, and its id.
    fn file_with(tag: &str, body: &str) -> (PathBuf, String) {
        crate::tools::test_home();
        let mut s = Session::new();
        s.path.set_file_name(format!("{}-{tag}.jsonl", stem(&s.path)));
        fs::create_dir_all(s.path.parent().unwrap()).unwrap();
        fs::write(&s.path, format!("{{\"system\":\"SYSTEM\"}}\n{body}")).unwrap();
        (s.path.clone(), stem(&s.path))
    }

    const USER: &str = r#"{"role":"user","content":[{"type":"text","text":"hello"}]}"#;
    const REPLY: &str = r#"{"role":"assistant","content":[{"type":"text","text":"hi"}]}"#;

    #[test]
    fn a_damaged_file_loads_what_is_whole() {
        // Cut off mid-line (a crash while writing), junk lines, blank lines, a
        // truncate past the end: none of it may lose the lines that are whole.
        let body = format!(
            "{USER}\n\nnot json at all\n{{\"meta\":{{\"truncate\":99}}}}\n{{\"meta\":broken\n{REPLY}\n{{\"role\":\"us"
        );
        let (_, id) = file_with("damaged", &body);
        let loaded = Session::load(&Pick::Named(id)).expect("it still loads");
        let texts: Vec<String> = loaded.messages.iter().map(|m| m.json().into_owned()).collect();
        assert_eq!(texts, [USER, REPLY]);
    }

    #[test]
    fn files_with_nothing_usable_do_not_load_or_crash() {
        for (tag, whole) in
            [("empty", ""), ("binary", "\u{0}\u{1}\u{2}\n\u{3}"), ("no-header", "{\"role\":\"user\"}\n")]
        {
            let (path, id) = file_with(tag, "");
            fs::write(&path, whole).unwrap();
            assert!(Session::load(&Pick::Named(id)).is_none(), "{tag}");
        }
        let (_, id) = file_with("header-only", "");
        let loaded = Session::load(&Pick::Named(id)).expect("a session with no messages yet");
        assert!(loaded.messages.is_empty());
        let _ = Session::list();
    }

    #[test]
    fn saving_after_a_cut_off_line_starts_a_new_line() {
        let (path, id) = file_with("cut", &format!("{USER}\n{REPLY}\n{{\"role\":\"assis"));
        let Loaded { mut session, mut messages, .. } = Session::load(&Pick::Named(id.clone())).unwrap();
        assert_eq!(messages.len(), 2);
        messages.push(Msg::new("user", json!([{ "type": "text", "text": "more" }])));
        messages.push(Msg::new("assistant", json!([{ "type": "text", "text": "done" }])));
        session.save("SYSTEM", &mut messages);
        assert_eq!(messages[3].content()[0]["text"], "done", "read back from where it was written");

        let again = Session::load(&Pick::Named(id)).unwrap();
        let prompts: Vec<String> = again.messages.iter().filter_map(Msg::prompt).collect();
        assert_eq!(prompts, ["hello", "more"], "{}", fs::read_to_string(&path).unwrap());
        assert_eq!(again.messages.len(), 4);
    }

    #[test]
    fn a_message_whose_file_is_gone_reads_as_empty_not_a_crash() {
        let (path, id) = file_with("shrunk", &format!("{USER}\n{REPLY}\n"));
        let loaded = Session::load(&Pick::Named(id)).unwrap();
        fs::write(&path, "").unwrap();
        assert_eq!(loaded.messages[1].json(), "");
        assert!(loaded.messages[1].content().is_empty());
        assert_eq!(loaded.messages[0].prompt(), None);
    }

    #[test]
    fn big_and_odd_messages_round_trip_through_the_file() {
        crate::tools::test_home();
        let mut s = Session::new();
        s.path.set_file_name(format!("{}-odd.jsonl", stem(&s.path)));
        let id = stem(&s.path);
        let odd = [
            "x".repeat(3_000_000),
            "line one\nline two\r\n\ttabbed \u{0} nul \u{1b}[31m escape".to_string(),
            "quotes \" and \\ backslashes \\n and {\"meta\": 1}".to_string(),
            "{\"meta\":{\"truncate\":0}}".to_string(),
            "emoji 👨‍👩‍👧‍👦 漢字 \u{202e} \u{feff}".to_string(),
            "0".to_string(),
        ];
        let mut messages: Vec<Msg> = odd
            .iter()
            .enumerate()
            .map(|(i, t)| {
                Msg::new(if i % 2 == 0 { "user" } else { "assistant" }, json!([{ "type": "text", "text": t }]))
            })
            .collect();
        s.save("SYSTEM", &mut messages);
        let loaded = Session::load(&Pick::Named(id)).unwrap();
        assert_eq!(loaded.messages.len(), odd.len());
        for (i, want) in odd.iter().enumerate() {
            assert_eq!(messages[i].content()[0]["text"], want.as_str(), "message {i}, as saved");
            assert_eq!(loaded.messages[i].content()[0]["text"], want.as_str(), "message {i}, as loaded");
        }
    }

    #[test]
    fn sessions_started_together_get_their_own_files() {
        crate::tools::test_home();
        let paths: Vec<PathBuf> = (0..8)
            .map(|_| std::thread::spawn(|| (0..200).map(|_| Session::new().path).collect::<Vec<_>>()))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect();
        let distinct: std::collections::HashSet<&PathBuf> = paths.iter().collect();
        assert_eq!(distinct.len(), paths.len());
        // The process is in the name, so two programs can't pick the same one,
        // and the time comes first, so they still sort by age.
        let name = stem(&paths[0]);
        let (ms, pid) = name.split_once('-').expect("time-process");
        assert_eq!(pid, std::process::id().to_string());
        assert!(ms.parse::<u64>().unwrap() > 1_700_000_000_000);
    }

    /// Several handles appending to one file at once (as two programs would,
    /// should the lock ever not hold): every line still lands whole, and each
    /// writer reads back exactly what it wrote.
    #[test]
    fn concurrent_appends_do_not_tear_each_others_lines() {
        let (path, id) = file_with("shared", &format!("{USER}\n{REPLY}\n"));
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut session = Session { path, file: None, saved: 0, name: None, failing: false, cut: None };
                    let mut messages = Vec::new();
                    for i in 0..150 {
                        let text = format!("writer {w} message {i} {}", "x".repeat(1 + (i * 37) % 9000));
                        let role = if i % 2 == 0 { "user" } else { "assistant" };
                        messages.push(Msg::new(role, json!([{ "type": "text", "text": text }])));
                        if i % 2 == 1 {
                            session.save("SYSTEM", &mut messages);
                            let last = messages.last().unwrap();
                            assert!(matches!(last.body, Body::Saved { .. }));
                            assert_eq!(last.content()[0]["text"], text, "writer {w} reads back its own message {i}");
                        }
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        let loaded = Session::load(&Pick::Named(id)).unwrap();
        assert_eq!(loaded.messages.len(), 2 + 4 * 150, "every message is there, none torn");
        for m in &loaded.messages {
            assert!(serde_json::from_str::<Value>(&m.json()).is_ok());
        }
    }

    /// A disk that takes nothing (/dev/full): saving says so once, keeps the
    /// messages in memory, and once writing works again saves them all.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_is_reported_once_and_loses_nothing() {
        let dir = crate::tools::test_dir("session-full");
        let path = dir.join("full.jsonl");
        std::os::unix::fs::symlink("/dev/full", &path).unwrap();
        let mut s = Session { path: path.clone(), file: None, saved: 0, name: None, failing: false, cut: None };
        let mut messages = vec![
            Msg::new("user", json!([{ "type": "text", "text": "hello" }])),
            Msg::new("assistant", json!([{ "type": "text", "text": "hi" }])),
        ];
        let said = s.save("SYSTEM", &mut messages).expect("the first failure is reported");
        assert!(said.contains("Couldn't save the conversation") && said.contains("No space left"), "{said}");
        assert_eq!(s.save("SYSTEM", &mut messages), None, "and not again while it keeps failing");
        assert!(messages.iter().all(|m| matches!(m.body, Body::Memory(_))), "nothing was given up");
        assert_eq!(messages[1].prompt(), None);
        assert!(messages[0].json().contains("hello"));

        // Room again: everything not yet saved goes in, and the session loads.
        fs::remove_file(&path).unwrap();
        s.file = None;
        assert_eq!(s.save("SYSTEM", &mut messages), None);
        let back = read(&path).unwrap();
        assert_eq!(back.messages.len(), 2);
        assert_eq!(back.messages[0].prompt().as_deref(), Some("hello"));
        // Failing again after working is reported again.
        s.file = Some(Arc::new(OpenOptions::new().append(true).open("/dev/full").unwrap()));
        messages.push(Msg::new("user", json!([{ "type": "tool_result", "tool_use_id": "t", "content": "x" }])));
        assert!(s.save("SYSTEM", &mut messages).is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A /rewind whose cut can't be written (a full disk): the cut is written
    /// before anything else once writing works, so the new turns are all
    /// saved and the old ones are not brought back.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_cut_that_could_not_be_written_is_written_before_the_next_messages() {
        let dir = crate::tools::test_dir("session-cut");
        let path = dir.join("cut.jsonl");
        let msg = |role: &str, text: &str| Msg::new(role, json!([{ "type": "text", "text": text }]));
        let mut s = Session { path: path.clone(), file: None, saved: 0, name: None, failing: false, cut: None };
        let mut messages = vec![msg("user", "a"), msg("assistant", "1"), msg("user", "old"), msg("assistant", "2")];
        assert_eq!(s.save("SYSTEM", &mut messages), None);

        s.file = Some(Arc::new(OpenOptions::new().append(true).open("/dev/full").unwrap()));
        messages.truncate(2);
        s.truncate("SYSTEM", 2);
        messages.extend([msg("user", "new"), msg("assistant", "3")]);
        assert!(s.save("SYSTEM", &mut messages).is_some(), "the failure is reported");

        // Room again.
        s.file = None;
        assert_eq!(s.save("SYSTEM", &mut messages), None);
        let back = read(&path).unwrap();
        let prompts: Vec<String> = back.messages.iter().filter_map(Msg::prompt).collect();
        assert_eq!(prompts, ["a", "new"]);
        assert_eq!(back.messages.len(), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A /rename whose line is only partly written (the file hits its size
    /// limit halfway): the part is taken back off, so the next message isn't
    /// glued onto it and lost. Runs in a child with `ulimit -f` and SIGXFSZ
    /// ignored, where a write past the limit is short and then fails.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_meta_line_cut_off_by_a_full_disk_is_taken_back() {
        if std::env::var_os("CJR_FSIZE_CHILD").is_none() {
            let exe = std::env::current_exe().unwrap();
            let out = std::process::Command::new("sh")
                .args(["-c", "trap '' XFSZ; ulimit -f 4 && exec \"$0\" --exact \"$1\" --test-threads=1"])
                .arg(exe)
                .arg("store::session::tests::a_meta_line_cut_off_by_a_full_disk_is_taken_back")
                .env("CJR_FSIZE_CHILD", "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && text.contains("1 passed"),
                "{text}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        let limits = fs::read_to_string("/proc/self/limits").unwrap();
        let limit: u64 = limits.lines().find(|l| l.starts_with("Max file size")).unwrap()[26..]
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let dir = crate::tools::test_dir("session-fsize");
        let path = dir.join("fsize.jsonl");
        let mut s = Session { path: path.clone(), file: None, saved: 0, name: None, failing: false, cut: None };
        let mut messages = vec![
            Msg::new("user", json!([{ "type": "text", "text": "hello" }])),
            Msg::new("assistant", json!([{ "type": "text", "text": "hi" }])),
        ];
        assert_eq!(s.save("SYSTEM", &mut messages), None);
        let before = fs::metadata(&path).unwrap().len();
        s.rename("SYSTEM", &"n".repeat((limit - before) as usize));
        assert_eq!(s.name, None, "the rename failed");
        assert_eq!(fs::metadata(&path).unwrap().len(), before, "nothing of it is left in the file");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_open_elsewhere_is_continued_as_a_copy() {
        let (path, id) = file_with("twice", &format!("{USER}\n{REPLY}\n"));
        let pick = Pick::Named(id.clone());
        let first = Session::load(&pick).unwrap();
        assert!(!first.copy);
        let Loaded { session: mut second, copy, mut messages, .. } = Session::load(&pick).unwrap();
        assert!(copy, "the first one still has it open");
        assert_ne!(second.path, path);
        assert_eq!(messages.len(), 2);

        // The copy holds the whole conversation once something is saved,
        // and the original is left exactly as it was.
        let before = fs::read_to_string(&path).unwrap();
        messages.push(Msg::new("user", json!([{ "type": "text", "text": "in the second window" }])));
        messages.push(Msg::new("assistant", json!([{ "type": "text", "text": "noted" }])));
        second.save("SYSTEM", &mut messages);
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let copied = Session::load(&Pick::Named(stem(&second.path))).unwrap();
        let prompts: Vec<String> = copied.messages.iter().filter_map(Msg::prompt).collect();
        assert_eq!(prompts, ["hello", "in the second window"]);
        assert_eq!(copied.messages.len(), 4);
        assert_eq!(messages[0].json(), USER, "and its messages now read from its own file");

        // Once the first window is closed, the original can be continued again.
        // (A program another test is just starting can hold a copy of the file for a moment.)
        drop(first);
        let freed = (0..100).any(|_| {
            !Session::load(&pick).unwrap().copy || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(freed, "free once the first window closed it");
    }
}
