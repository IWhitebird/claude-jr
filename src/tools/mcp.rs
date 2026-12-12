// MCP servers.
//
// Local servers (a command to run) speak JSON-RPC over stdin/stdout. We start
// them, list their tools once, and expose each as `mcp__<server>__<tool>`.
// The server runs as its own process, so its memory is its own; ours is a
// reader thread and a little bookkeeping per server.
//
// Remote servers (a URL) aren't contacted by us at all: they're passed to the
// API's MCP connector and Anthropic calls them. That costs nothing locally,
// but the URL must be reachable from the internet.
//
// Config, in .mcp.json (Claude Code's format) or under "mcp_servers" in
// claude-jr's config:
//   { "mcpServers": {
//       "files":  { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
//       "linear": { "url": "https://mcp.linear.app/mcp", "headers": { "Authorization": "Bearer ${LINEAR_TOKEN}" } }
//   } }

use super::{Output, def};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PROTOCOL: &str = "2025-06-18";
const START_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// The longest line taken from a server; one that goes on past this is no message.
const MAX_LINE: u64 = 64 * 1024 * 1024;
const MAX_DESCRIPTION: usize = 1024;
const MAX_OUTPUT: usize = 50 * 1024;

#[derive(Deserialize, Clone, Default)]
pub struct ServerConfig {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    authorization_token: Option<String>,
}

/// Every configured server: `.mcp.json` first, then claude-jr's config.
pub fn configured(extra: &BTreeMap<String, ServerConfig>) -> BTreeMap<String, ServerConfig> {
    #[derive(Deserialize)]
    struct McpJson {
        #[serde(rename = "mcpServers", default)]
        servers: BTreeMap<String, ServerConfig>,
    }
    let mut all = if crate::store::config::is_trusted() { std::fs::read_to_string(".mcp.json").ok() } else { None }
        .and_then(|t| serde_json::from_str::<McpJson>(&t).ok())
        .map(|m| m.servers)
        .unwrap_or_default();
    all.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    all
}

#[derive(Default)]
pub struct Servers {
    local: Vec<Local>,
    remote: Vec<Remote>,
}

struct Local {
    name: String,
    tools: Vec<ToolInfo>,
    conn: Arc<Conn>,
}

struct Remote {
    name: String,
    url: String,
    token: Option<String>,
}

struct ToolInfo {
    /// The name the model sees: mcp__server__tool.
    full: String,
    /// The name the server knows.
    name: String,
    description: String,
    schema: Value,
}

impl Servers {
    /// Starts every local server in parallel. Returns the servers that came
    /// up and a message for each one that didn't.
    pub fn start(configs: BTreeMap<String, ServerConfig>) -> (Servers, Vec<String>) {
        let mut servers = Servers::default();
        let mut errors = Vec::new();
        let mut pending = Vec::new();
        for (name, cfg) in configs {
            if let Some(url) = &cfg.url {
                let token = cfg.authorization_token.as_deref().map(expand).or_else(|| {
                    let auth = cfg.headers.get("Authorization").or(cfg.headers.get("authorization"))?;
                    Some(expand(auth).trim_start_matches("Bearer ").to_string())
                });
                servers.remote.push(Remote { name, url: expand(url), token });
            } else if cfg.command.is_some() {
                pending.push((name.clone(), thread::spawn(move || Local::start(name, &cfg))));
            } else {
                errors.push(format!("MCP server {name}: needs a command or a url"));
            }
        }
        for (name, handle) in pending {
            match handle.join() {
                Ok(Ok(local)) => servers.local.push(local),
                Ok(Err(e)) => errors.push(format!("MCP server {name}: {e}")),
                Err(_) => errors.push(format!("MCP server {name}: crashed while starting")),
            }
        }
        make_unique(servers.local.iter_mut().flat_map(|l| l.tools.iter_mut()));
        (servers, errors)
    }

    /// One line per server, for the UI.
    pub fn describe(&self) -> Vec<String> {
        let local = self.local.iter().map(|l| format!("{} (local, {} tools)", l.name, l.tools.len()));
        let remote = self.remote.iter().map(|r| format!("{} (remote, via the API)", r.name));
        local.chain(remote).collect()
    }

    pub fn definitions(&self) -> Vec<Box<RawValue>> {
        let local = self
            .local
            .iter()
            .flat_map(|l| &l.tools)
            .map(|t| def(json!({ "name": t.full, "description": t.description, "input_schema": t.schema })));
        let remote = self.remote.iter().map(|r| def(json!({ "type": "mcp_toolset", "mcp_server_name": r.name })));
        local.chain(remote).collect()
    }

    /// The `mcp_servers` request field for remote servers, if there are any.
    pub fn connector(&self) -> Option<Box<RawValue>> {
        if self.remote.is_empty() {
            return None;
        }
        let list: Vec<Value> = self
            .remote
            .iter()
            .map(|r| {
                let mut v = json!({ "type": "url", "url": r.url, "name": r.name });
                if let Some(t) = &r.token {
                    v["authorization_token"] = json!(t);
                }
                v
            })
            .collect();
        serde_json::value::to_raw_value(&list).ok()
    }

    pub fn call(&self, full: &str, input: &Value, cancel: &AtomicBool) -> Output {
        let (local, tool) = self
            .local
            .iter()
            .find_map(|l| l.tools.iter().find(|t| t.full == full).map(|t| (l, t)))
            .ok_or_else(|| format!("unknown MCP tool {full}"))?;
        let params = json!({ "name": tool.name, "arguments": input });
        let result = local.conn.request("tools/call", params, CALL_TIMEOUT, Some(cancel))?;
        let text = result_text(&result);
        if result["isError"] == true { Err(text) } else { Ok(text) }
    }

    pub fn pids(&self) -> Vec<u32> {
        self.local.iter().map(|l| l.conn.pid).collect()
    }

    pub fn stop(&self) {
        for l in &self.local {
            l.conn.stop();
        }
    }
}

pub fn is_mcp(name: &str) -> bool {
    name.starts_with("mcp__")
}

/// `mcp__github__create_issue` -> `github: create_issue`.
pub fn display_name(full: &str) -> String {
    let rest = full.trim_start_matches("mcp__");
    match rest.split_once("__") {
        Some((server, tool)) => format!("{server}: {tool}"),
        None => rest.to_string(),
    }
}

/// A short look at the arguments, for labels and permission rules.
pub fn summarize_args(input: &Value) -> String {
    let Some(obj) = input.as_object() else { return String::new() };
    obj.iter()
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}: {s}"),
            v => format!("{k}: {v}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

impl Local {
    fn start(name: String, cfg: &ServerConfig) -> Result<Local, String> {
        let command = expand(cfg.command.as_deref().unwrap_or_default());
        // On Windows a bare name is often a script (npx is npx.cmd), which
        // only the command interpreter knows how to find and run.
        let by_name =
            cfg!(windows) && !command.contains(['/', '\\']) && std::path::Path::new(&command).extension().is_none();
        let args: Vec<String> = cfg.args.iter().map(|a| expand(a)).collect();
        let mut cmd = if by_name { crate::sys::shell::through_cmd(&command, &args) } else { Command::new(&command) };
        if !by_name {
            cmd.args(&args);
        }
        cmd.envs(cfg.env.iter().map(|(k, v)| (k, expand(v))))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // In a group (a job on Windows) of its own, so stopping it also stops
        // the real server behind a wrapper such as npx or cmd /C.
        crate::sys::os::apart(&mut cmd, false);
        let conn = Conn::spawn(cmd).map_err(|e| format!("can't run {command}: {e}"))?;

        let init = json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": { "name": "claude-jr", "version": env!("CARGO_PKG_VERSION") }
        });
        conn.request("initialize", init, START_TIMEOUT, None)?;
        conn.notify("notifications/initialized");

        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({ "cursor": c }));
            let page = conn.request("tools/list", params, START_TIMEOUT, None)?;
            for t in page["tools"].as_array().into_iter().flatten() {
                let Some(tool_name) = t["name"].as_str() else { continue };
                let mut description = t["description"].as_str().unwrap_or("").to_string();
                if description.len() > MAX_DESCRIPTION {
                    let cut = (0..=MAX_DESCRIPTION).rev().find(|&i| description.is_char_boundary(i)).unwrap_or(0);
                    description.truncate(cut);
                }
                let mut schema = t["inputSchema"].clone();
                if !schema.is_object() {
                    schema = json!({ "type": "object", "properties": {} });
                }
                tools.push(ToolInfo {
                    full: tool_id(&name, tool_name),
                    name: tool_name.to_string(),
                    description,
                    schema,
                });
            }
            cursor = page["nextCursor"].as_str().map(String::from);
            if cursor.is_none() {
                break;
            }
        }
        Ok(Local { name, tools, conn: Arc::new(conn) })
    }
}

/// API tool names allow letters, digits, _ and -, up to 64 characters.
fn tool_id(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
    };
    let mut id = format!("mcp__{}__{}", clean(server), clean(tool));
    id.truncate(64);
    id
}

/// Cleaning and the 64-character cut can give two tools the same id, which
/// the API rejects; later ones get a _2, _3... suffix within the limit. Every
/// tool's own id is reserved first, so a suffix never lands on another tool's.
fn make_unique<'a>(tools: impl Iterator<Item = &'a mut ToolInfo>) {
    let tools: Vec<_> = tools.collect();
    let mut taken: std::collections::HashSet<String> = tools.iter().map(|t| t.full.clone()).collect();
    let mut kept = std::collections::HashSet::new();
    for t in tools {
        if kept.insert(t.full.clone()) {
            continue;
        }
        let base = t.full.clone();
        let mut n = 1;
        while !taken.insert(t.full.clone()) {
            n += 1;
            let suffix = format!("_{n}");
            let mut id = base.clone();
            id.truncate(64 - suffix.len());
            t.full = id + &suffix;
        }
    }
}

/// Joins the text parts of a tools/call result.
fn result_text(result: &Value) -> String {
    let mut out = String::new();
    for part in result["content"].as_array().into_iter().flatten() {
        if !out.is_empty() {
            out.push('\n');
        }
        match part["type"].as_str() {
            Some("text") => out.push_str(part["text"].as_str().unwrap_or("")),
            Some(other) => out.push_str(&format!("[{other} content]")),
            None => {}
        }
    }
    if out.len() > MAX_OUTPUT {
        let cut = (0..=MAX_OUTPUT).rev().find(|&i| out.is_char_boundary(i)).unwrap_or(0);
        out.truncate(cut);
        out.push_str("\n... [truncated]");
    }
    if out.is_empty() { "(no output)".into() } else { out }
}

/// Replaces ${VAR} with the environment variable's value.
fn expand(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        let Some(end) = rest[start..].find('}') else { break };
        out.push_str(&rest[..start]);
        let var = &rest[start + 2..start + end];
        out.push_str(&std::env::var(var).unwrap_or_default());
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

// ---- JSON-RPC over stdio ------------------------------------------------

type Reply = Result<Value, String>;

/// A running server. A reader thread routes each reply to whoever is waiting
/// for its id, so calls from several threads can be in flight at once.
struct Conn {
    /// Shared with the reader thread, which answers the server's own requests.
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<u64, Sender<Reply>>>>,
    /// Set once the server has stopped talking: nothing is asked of it after that.
    gone: Arc<AtomicBool>,
    next: AtomicU64,
    child: Mutex<Child>,
    pid: u32,
    /// Set by the first stop: after that the pid may belong to someone else.
    stopped: AtomicBool,
}

impl Conn {
    fn spawn(mut cmd: Command) -> std::io::Result<Conn> {
        let mut child = cmd.spawn()?;
        crate::sys::os::hold(&child);
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stdin = Arc::new(Mutex::new(stdin));
        let pending: Arc<Mutex<HashMap<u64, Sender<Reply>>>> = Arc::default();
        let routes = pending.clone();
        let answers = stdin.clone();
        let gone = Arc::new(AtomicBool::new(false));
        let ended = gone.clone();
        let _ = thread::Builder::new().name("mcp-read".into()).spawn(move || {
            // Lines are read as bytes: one that isn't UTF-8 (a stray log
            // line) is skipped like any other that is no message, where
            // reading text would have ended here with the server still up.
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                let read = std::io::Read::take(&mut reader, MAX_LINE).read_until(b'\n', &mut line);
                // The end, an error, or a line that is not going to end.
                if !read.is_ok_and(|n| n > 0) || (line.len() as u64 == MAX_LINE && !line.ends_with(b"\n")) {
                    break;
                }
                // One message a line; some servers still send several as a
                // list, as older versions of the protocol allowed.
                let messages = match serde_json::from_slice::<Value>(&line) {
                    Ok(Value::Array(several)) => several,
                    Ok(one) => vec![one],
                    Err(_) => continue,
                };
                for msg in messages {
                    // A request from the server: answer ping, decline anything else.
                    if let (Some(method), Some(id)) = (msg["method"].as_str(), msg.get("id")) {
                        let reply = if method == "ping" {
                            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                        } else {
                            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } })
                        };
                        let mut line = reply.to_string();
                        line.push('\n');
                        let _ = answers.lock().unwrap().write_all(line.as_bytes());
                        continue;
                    }
                    // Notifications are ignored; replies go to whoever is waiting.
                    let Some(id) = msg["id"].as_u64() else { continue };
                    let reply = match msg.get("error") {
                        Some(e) => Err(e["message"].as_str().unwrap_or("error").to_string()),
                        None => Ok(msg["result"].clone()),
                    };
                    if let Some(tx) = routes.lock().unwrap().remove(&id) {
                        let _ = tx.send(reply);
                    }
                }
            }
            // The server exited: fail everything still waiting, and
            // whatever is asked from now on.
            ended.store(true, Ordering::Relaxed);
            for (_, tx) in routes.lock().unwrap().drain() {
                let _ = tx.send(Err("the server exited".into()));
            }
        });
        let pid = child.id();
        Ok(Conn {
            stdin,
            pending,
            gone,
            next: AtomicU64::new(1),
            child: Mutex::new(child),
            pid,
            stopped: AtomicBool::new(false),
        })
    }

    fn send(&self, msg: &Value) -> Result<(), String> {
        let mut line = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let mut stdin = self.stdin.lock().unwrap();
        stdin.write_all(&line).and_then(|_| stdin.flush()).map_err(|e| format!("server stopped reading: {e}"))
    }

    fn notify(&self, method: &str) {
        let _ = self.send(&json!({ "jsonrpc": "2.0", "method": method }));
    }

    fn request(&self, method: &str, params: Value, timeout: Duration, cancel: Option<&AtomicBool>) -> Reply {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        // (Looked at after the route is in place: a server that goes just
        // now has either been seen here or will answer the route.)
        let asked = match self.gone.load(Ordering::Relaxed) {
            true => Err("the server exited".to_string()),
            false => self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })),
        };
        if let Err(e) = asked {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }

        let start = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(reply) => return reply,
                Err(RecvTimeoutError::Disconnected) => return Err("the server exited".into()),
                Err(RecvTimeoutError::Timeout) => {}
            }
            let cancelled = cancel.is_some_and(|c| c.load(Ordering::Relaxed));
            if cancelled || start.elapsed() > timeout {
                self.pending.lock().unwrap().remove(&id);
                let note =
                    json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id } });
                let _ = self.send(&note);
                return Err(if cancelled { "Cancelled by the user".into() } else { format!("{method} timed out") });
            }
        }
    }
}

impl Conn {
    fn stop(&self) {
        let mut child = self.child.lock().unwrap();
        if !self.stopped.swap(true, Ordering::Relaxed) {
            crate::sys::os::kill_tree(self.pid);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny MCP server in bash: answers initialize, tools/list and one tool.
    const SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{}}}\n' "$id" ;;
    *'"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echo","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":"p1","method":"ping"}\n'
      IFS= read -r answer
      case "$answer" in *'"id":"p1"'*'"result"'*) text=pong ;; *) text=no-ping-answer ;; esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$text" ;;
  esac
done"#;

    #[test]
    fn local_server_lists_and_calls_tools() {
        let mut configs = BTreeMap::new();
        configs.insert(
            "demo".to_string(),
            ServerConfig { command: Some(bash()), args: vec!["-c".into(), SERVER.into()], ..Default::default() },
        );
        configs.insert("bad".to_string(), ServerConfig::default());
        let (servers, errors) = Servers::start(configs);
        assert_eq!(errors, ["MCP server bad: needs a command or a url"]);
        assert_eq!(servers.describe(), ["demo (local, 1 tools)"]);
        let out = servers.call("mcp__demo__echo", &json!({"text": "ping"}), &AtomicBool::new(false)).unwrap();
        assert_eq!(out, "pong");
    }

    #[test]
    fn colliding_tool_ids_are_made_unique_and_each_tool_is_callable() {
        let cfg =
            || ServerConfig { command: Some(bash()), args: vec!["-c".into(), SERVER.into()], ..Default::default() };
        let configs = BTreeMap::from([("my.server".to_string(), cfg()), ("my_server".to_string(), cfg())]);
        let (servers, errors) = Servers::start(configs);
        assert!(errors.is_empty());
        let names: Vec<String> = servers.local.iter().flat_map(|l| &l.tools).map(|t| t.full.clone()).collect();
        assert_eq!(names, ["mcp__my_server__echo", "mcp__my_server__echo_2"]);
        for name in &names {
            assert_eq!(servers.call(name, &json!({}), &AtomicBool::new(false)).unwrap(), "pong");
        }
        // A long id gets its suffix within the 64-character limit.
        let mut tools: Vec<ToolInfo> = (0..3)
            .map(|_| ToolInfo {
                full: tool_id("s", &"t".repeat(80)),
                name: String::new(),
                description: String::new(),
                schema: json!({}),
            })
            .collect();
        make_unique(tools.iter_mut());
        assert_eq!(tools[1].full.len(), 64);
        assert!(tools[1].full.ends_with("t_2") && tools[2].full.ends_with("t_3") && tools[0].full != tools[1].full);
    }

    #[test]
    fn a_renamed_duplicate_never_takes_another_tools_natural_id() {
        let info = |server: &str, tool: &str| ToolInfo {
            full: tool_id(server, tool),
            name: tool.to_string(),
            description: String::new(),
            schema: json!({}),
        };
        let mut tools = [info("my.server", "echo"), info("my_server", "echo"), info("my_server", "echo_2")];
        make_unique(tools.iter_mut());
        let names: Vec<&str> = tools.iter().map(|t| t.full.as_str()).collect();
        assert_eq!(names, ["mcp__my_server__echo", "mcp__my_server__echo_3", "mcp__my_server__echo_2"]);
    }

    #[test]
    fn a_subagents_shutdown_leaves_the_shared_servers_running() {
        let cfg = ServerConfig { command: Some(bash()), args: vec!["-c".into(), SERVER.into()], ..Default::default() };
        let (servers, _) = Servers::start(BTreeMap::from([("demo".to_string(), cfg)]));
        let dir = crate::tools::test_dir("mcp_sub_shutdown");
        let tools = crate::tools::Tools::new(dir.clone(), Vec::new(), servers);
        tools.child_in(dir).shutdown();
        let out = tools.run("mcp__demo__echo", &json!({}), &AtomicBool::new(false));
        assert_eq!(out.unwrap(), "pong");
    }

    #[test]
    fn names_and_expansion() {
        assert_eq!(tool_id("my server", "do.thing"), "mcp__my_server__do_thing");
        assert_eq!(display_name("mcp__github__create_issue"), "github: create_issue");
        unsafe { std::env::set_var("CJR_TEST_TOKEN", "abc") };
        assert_eq!(expand("Bearer ${CJR_TEST_TOKEN}!"), "Bearer abc!");
    }

    /// A fuller server: two pages of tools, and a tool for each odd result.
    const SERVER2: &str = r#"
big=$(head -c 60000 /dev/zero | tr '\0' y)
long=$(head -c 1100 /dev/zero | tr '\0' x)
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  name=$(printf '%s' "$line" | sed -n 's/.*"name":"\([a-z]*\)".*/\1/p')
  case "$line" in
    *'"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *'"tools/list"'*)
      case "$line" in
        *'"cursor":"c2"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"two","inputSchema":{"type":"object","properties":{"a":{}}}},{"name":"big"},{"name":"boom"},{"name":"rpcerr"},{"name":"rpcbare"},{"name":"listed"},{"name":"latin"},{"name":"sampling"}]}}\n' "$id" ;;
        *)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"one","description":"%s"},{"description":"has no name"}],"nextCursor":"c2"}}\n' "$id" "$long" ;;
      esac ;;
    *'"tools/call"'*)
      case "$name" in
        big) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$big" ;;
        boom) printf '{"jsonrpc":"2.0","id":%s,"result":{"isError":true,"content":[{"type":"text","text":"bad"}]}}\n' "$id" ;;
        rpcerr) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":1,"message":"nope"}}\n' "$id" ;;
        rpcbare) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":1}}\n' "$id" ;;
        latin) printf 'caf\351 is not UTF-8\n'; printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"still here"}]}}\n' "$id" ;;
        listed) printf '[{"jsonrpc":"2.0","method":"notifications/message"},{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"in a list"}]}}]\n' "$id" ;;
        sampling)
          printf '{"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage"}\n'
          IFS= read -r answer
          case "$answer" in *'-32601'*) text=declined ;; *) text=answered ;; esac
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$text" ;;
        die) exit 0 ;;
        slow) : ;;
      esac ;;
  esac
done"#;

    /// The bash on this machine (on Windows a bare "bash" may be WSL's).
    fn bash() -> String {
        crate::sys::shell::shell().program()
    }

    fn local(command: &str, args: &[&str]) -> ServerConfig {
        ServerConfig {
            command: Some(command.into()),
            args: args.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn start_one(name: &str, cfg: ServerConfig) -> (Servers, Vec<String>) {
        Servers::start(BTreeMap::from([(name.to_string(), cfg)]))
    }

    fn call(servers: &Servers, tool: &str) -> Output {
        servers.call(&format!("mcp__s2__{tool}"), &json!({}), &AtomicBool::new(false))
    }

    #[test]
    fn tools_are_listed_across_pages_and_cleaned_up() {
        let (servers, errors) = start_one("s2", local(&bash(), &["-c", SERVER2]));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(servers.describe(), ["s2 (local, 9 tools)"], "the nameless tool is skipped");
        let defs: Vec<Value> = servers.definitions().iter().map(|d| serde_json::from_str(d.get()).unwrap()).collect();
        assert_eq!(defs[0]["name"], "mcp__s2__one");
        assert_eq!(defs[0]["description"].as_str().unwrap().len(), MAX_DESCRIPTION, "long descriptions are cut");
        assert_eq!(
            defs[0]["input_schema"],
            json!({"type": "object", "properties": {}}),
            "a missing schema is filled in"
        );
        assert_eq!(defs[1]["name"], "mcp__s2__two");
        assert_eq!(defs[1]["input_schema"]["properties"], json!({"a": {}}));
        assert_eq!(servers.pids().len(), 1);
        assert!(servers.connector().is_none(), "no remote servers, no connector field");
    }

    #[test]
    fn results_errors_and_server_requests() {
        let (servers, _) = start_one("s2", local(&bash(), &["-c", SERVER2]));
        let big = call(&servers, "big").unwrap();
        assert!(big.ends_with("\n... [truncated]"));
        assert_eq!(big.len(), MAX_OUTPUT + "\n... [truncated]".len());
        assert_eq!(call(&servers, "boom"), Err("bad".to_string()));
        assert_eq!(call(&servers, "rpcerr"), Err("nope".to_string()));
        assert_eq!(call(&servers, "rpcbare"), Err("error".to_string()));
        // A reply inside a list, as older versions of the protocol allowed.
        assert_eq!(call(&servers, "listed"), Ok("in a list".to_string()));
        // A line that isn't UTF-8 is skipped; the server is still listened to after it.
        assert_eq!(call(&servers, "latin"), Ok("still here".to_string()));
        assert_eq!(call(&servers, "listed"), Ok("in a list".to_string()));
        assert_eq!(call(&servers, "sampling"), Ok("declined".to_string()), "requests we don't support are declined");
        assert_eq!(
            servers.call("mcp__s2__nothing", &json!({}), &AtomicBool::new(false)),
            Err("unknown MCP tool mcp__s2__nothing".to_string())
        );
    }

    #[test]
    fn a_call_can_be_cancelled_or_time_out_or_lose_the_server() {
        let (servers, _) = start_one("s2", local(&bash(), &["-c", SERVER2]));
        let conn = servers.local[0].conn.clone();
        let slow = json!({"name": "slow", "arguments": {}});

        let started = Instant::now();
        let err = conn.request("tools/call", slow.clone(), Duration::from_millis(250), None).unwrap_err();
        assert_eq!(err, "tools/call timed out");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(conn.pending.lock().unwrap().is_empty(), "the abandoned request is forgotten");

        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            flag.store(true, Ordering::Relaxed);
        });
        let err = conn.request("tools/call", slow, Duration::from_secs(60), Some(&cancel)).unwrap_err();
        stopper.join().unwrap();
        assert_eq!(err, "Cancelled by the user");

        // The server dies while a call is waiting for it.
        let err = conn.request("tools/call", json!({"name": "die"}), Duration::from_secs(30), None).unwrap_err();
        assert_eq!(err, "the server exited");
        // And from then on nothing is asked of it: the answer is at once, not after the time limit.
        let asked = Instant::now();
        let err = conn.request("tools/call", json!({"name": "two"}), Duration::from_secs(30), None).unwrap_err();
        assert!(err == "the server exited" || err.starts_with("server stopped reading"), "{err}");
        assert!(asked.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_server_that_cannot_start_is_reported_by_name() {
        let (servers, errors) = start_one("gone", local("/no/such/mcp-server-binary", &[]));
        assert!(servers.describe().is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("MCP server gone: can't run /no/such/mcp-server-binary: "), "{errors:?}");

        let (_, errors) = start_one("quits", local(&bash(), &["-c", "read x; exit 0"]));
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("MCP server quits: "), "{errors:?}");
        assert!(errors[0].contains("the server exited") || errors[0].contains("stopped reading"), "{errors:?}");
    }

    /// A server behind a wrapper (as with npx) that fails to start is
    /// stopped as a whole, not only the wrapper.
    #[cfg(unix)]
    #[test]
    fn a_wrapped_server_that_fails_to_start_is_stopped_with_its_wrapper() {
        let dir = crate::tools::test_dir("mcp_wrapped_fail");
        let pid_file = dir.join("pid");
        let inner = format!(
            r#"echo $$ > '{}'; IFS= read -r line; printf '{{"jsonrpc":"2.0","id":1,"error":{{"code":1,"message":"bad version"}}}}\n'; while read -r l; do :; done"#,
            pid_file.display()
        );
        // `; true` keeps the outer bash as a wrapper instead of exec'ing the server.
        let wrapper = format!("{} -c \"$0\"; true", bash());
        let (_, errors) = start_one("wrapped", local(&bash(), &["-c", &wrapper, &inner]));
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("bad version"), "{errors:?}");
        let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let alive = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| !r.trim_start().starts_with('Z')))
        };
        let start = Instant::now();
        while alive() && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(50));
        }
        let left = alive();
        if left {
            let _ = Command::new("kill").args(["-9", &pid]).status();
        }
        assert!(!left, "the server behind the wrapper is still running");
    }

    #[test]
    fn remote_servers_go_to_the_connector_with_their_token() {
        unsafe { std::env::set_var("CJR_TEST_MCP_HOST", "mcp.example.test") };
        unsafe { std::env::set_var("CJR_TEST_MCP_TOKEN", "t0k") };
        let parse = |json: &str| serde_json::from_str::<ServerConfig>(json).unwrap();
        let configs = BTreeMap::from([
            (
                "a".to_string(),
                parse(r#"{"url":"https://${CJR_TEST_MCP_HOST}/mcp","authorization_token":"${CJR_TEST_MCP_TOKEN}"}"#),
            ),
            (
                "b".to_string(),
                parse(r#"{"url":"https://b.test","headers":{"Authorization":"Bearer ${CJR_TEST_MCP_TOKEN}"}}"#),
            ),
            ("c".to_string(), parse(r#"{"url":"https://c.test","headers":{"authorization":"raw-token"}}"#)),
            ("d".to_string(), parse(r#"{"url":"https://d.test"}"#)),
        ]);
        let (servers, errors) = Servers::start(configs);
        assert!(errors.is_empty());
        assert_eq!(
            servers.describe(),
            [
                "a (remote, via the API)",
                "b (remote, via the API)",
                "c (remote, via the API)",
                "d (remote, via the API)"
            ]
        );
        let connector: Value = serde_json::from_str(servers.connector().unwrap().get()).unwrap();
        assert_eq!(
            connector,
            json!([
                {"type": "url", "url": "https://mcp.example.test/mcp", "name": "a", "authorization_token": "t0k"},
                {"type": "url", "url": "https://b.test", "name": "b", "authorization_token": "t0k"},
                {"type": "url", "url": "https://c.test", "name": "c", "authorization_token": "raw-token"},
                {"type": "url", "url": "https://d.test", "name": "d"},
            ])
        );
        let defs: Vec<Value> = servers.definitions().iter().map(|d| serde_json::from_str(d.get()).unwrap()).collect();
        assert_eq!(defs[0], json!({"type": "mcp_toolset", "mcp_server_name": "a"}));
        assert!(servers.pids().is_empty());
        servers.stop();
    }

    #[test]
    fn result_text_joins_parts_and_marks_other_content() {
        assert_eq!(result_text(&json!({})), "(no output)");
        assert_eq!(result_text(&json!({"content": []})), "(no output)");
        let mixed = json!({"content": [{"type": "text", "text": "a"}, {"type": "image", "data": "x"}, {"type": "text", "text": "b"}]});
        assert_eq!(result_text(&mixed), "a\n[image content]\nb");
        // Cut on a character boundary.
        let wide = json!({"content": [{"type": "text", "text": "\u{20ac}".repeat(30_000)}]});
        let out = result_text(&wide);
        assert!(out.ends_with("\n... [truncated]"));
        assert_eq!(out.len(), 51_198 + "\n... [truncated]".len());
    }

    #[test]
    fn an_unclosed_variable_is_kept_once() {
        assert_eq!(expand("a${unclosed"), "a${unclosed");
    }

    #[test]
    fn names_are_made_safe_and_arguments_summarized() {
        let id = tool_id(&"s".repeat(40), &"t".repeat(40));
        assert_eq!(id.len(), 64);
        assert!(id.starts_with("mcp__sss"));
        assert_eq!(tool_id("a b", "c/d\u{e9}"), "mcp__a_b__c_d_");
        assert_eq!(display_name("mcp__only"), "only");
        assert!(is_mcp("mcp__x__y") && !is_mcp("bash"));
        assert_eq!(summarize_args(&json!({"b": 1, "a": "x y"})), "a: x y, b: 1");
        assert_eq!(summarize_args(&json!("text")), "");
        assert_eq!(summarize_args(&json!({})), "");
        assert_eq!(expand("${CJR_TEST_UNSET_VARIABLE}x"), "x");

        assert_eq!(expand("plain"), "plain");
    }
}
