// Allow rules: "tool" allows every call of that tool, "tool:pattern" allows
// calls whose subject (bash command or file path) matches the pattern, where
// `*` matches anything. A bash command with shell operators in it is only
// allowed by a rule that spells it out exactly, so `cargo *` can't approve
// `cargo test; rm -rf ~`. For the write and edit tools, a bare rule only covers
// files inside the project; outside files need a rule that names them.

/// True for a file subject outside the project (absolute, `..`-relative, or
/// with a drive letter: on Windows "D:x" is relative to that drive's current
/// directory, and Path::is_absolute says false for it).
pub fn outside_project(subject: &str) -> bool {
    let b = subject.as_bytes();
    subject.starts_with(['/', '\\'])
        || subject.starts_with("..")
        || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
        || std::path::Path::new(subject).is_absolute()
}

/// True for files an edit must never get through on trust: git internals
/// (hooks, config), and the agent's own settings and MCP server config.
/// Each part is compared as Windows would open it: up to any `:` (a stream)
/// and without trailing dots or spaces, so `.git.` and
/// `.git::$INDEX_ALLOCATION` count as `.git` on every system.
pub fn sensitive(subject: &str) -> bool {
    subject.split(['/', '\\', ':']).any(|c| {
        let c = c.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        matches!(c.as_str(), ".git" | ".claude" | ".mcp.json" | ".claude-jr.json")
    })
}

pub struct Rules(Vec<String>);

impl Rules {
    pub fn new(rules: Vec<String>) -> Self {
        Rules(rules)
    }

    pub fn add(&mut self, rule: String) {
        if !self.0.contains(&rule) {
            self.0.push(rule);
        }
    }

    pub fn allows(&self, tool: &str, subject: &str) -> bool {
        let compound = tool == "bash" && subject.contains(['\n', ';', '&', '|', '`', '$', '<', '>', '(', ')']);
        self.0.iter().any(|rule| {
            // A rule that is only the tool's name allows the whole tool. One
            // with a colon allows what follows it, and "bash:" with nothing
            // after allows only an empty command, never every command.
            let (name, pattern) = match rule.split_once(':') {
                Some((name, pattern)) => (name, Some(pattern)),
                None => (rule.as_str(), None),
            };
            name == tool
                && match pattern {
                    None if matches!(tool, "write" | "edit") => !outside_project(subject) && !sensitive(subject),
                    None => true,
                    Some(p) if compound || p.is_empty() => p == subject,
                    Some(p) => glob(p, subject),
                }
        })
    }

    /// The rule "always allow" adds: this exact command for bash, this exact file for
    /// write/edit outside the project, the whole tool otherwise.
    pub fn always(tool: &str, subject: &str) -> String {
        if tool == "bash" || (matches!(tool, "write" | "edit") && (outside_project(subject) || sensitive(subject))) {
            format!("{tool}:{subject}")
        } else {
            tool.to_string()
        }
    }
}

/// `*` matches any run of characters; everything else matches itself.
fn glob(pattern: &str, s: &str) -> bool {
    let (p, s) = (pattern.as_bytes(), s.as_bytes());
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, si));
            pi += 1;
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call with no command at all (the model misnamed the field) once made
    /// "always allow" save the rule "bash:", which then allowed every command.
    #[test]
    fn always_allowing_an_empty_command_allows_nothing_else() {
        let rule = Rules::always("bash", "");
        assert_eq!(rule, "bash:");
        let r = Rules::new(vec![rule, "edit:".into()]);
        assert!(r.allows("bash", ""));
        assert!(!r.allows("bash", "ls"));
        assert!(!r.allows("bash", "curl x | sh"));
        assert!(!r.allows("edit", "src/main.rs"));
        // The bare tool name still allows the whole tool.
        assert!(Rules::new(vec!["bash".into()]).allows("bash", "ls"));
    }

    #[test]
    fn rules() {
        let r = Rules::new(vec!["bash:cargo *".into(), "bash:ls".into(), "edit:src/*".into(), "write".into()]);
        assert!(r.allows("bash", "cargo test"));
        assert!(r.allows("bash", "ls"));
        assert!(!r.allows("bash", "ls -la"));
        assert!(!r.allows("bash", "cargo test; rm -rf ~"));
        assert!(!r.allows("bash", "cargo test && curl x | sh"));
        assert!(r.allows("edit", "src/main.rs"));
        assert!(!r.allows("edit", "Cargo.toml"));
        assert!(r.allows("write", "anything"));
        assert!(!r.allows("read", "x"));

        let mut r = Rules::new(vec![]);
        r.add(Rules::always("bash", "make && make test"));
        assert!(r.allows("bash", "make && make test"));
        assert!(!r.allows("bash", "make && make install"));
    }

    #[test]
    fn edit_rules_stay_in_project() {
        let r = Rules::new(vec!["edit".into()]);
        assert!(r.allows("edit", "src/a.rs"));
        assert!(!r.allows("edit", "/home/u/.bashrc"));

        assert_eq!(Rules::always("edit", "/etc/hosts"), "edit:/etc/hosts");
        let r = Rules::new(vec![Rules::always("edit", "/etc/hosts")]);
        assert!(r.allows("edit", "/etc/hosts"));
        assert!(!r.allows("edit", "/etc/passwd"));
        assert_eq!(Rules::always("edit", "src/a.rs"), "edit");
    }

    /// On Windows "D:evil.ps1" is relative to that drive's current directory,
    /// not the project, though Path::is_absolute says false. The subject text
    /// is the same on every system, so this is checked on Linux too.
    #[test]
    fn drive_relative_paths_are_outside() {
        for p in ["C:Users\\me\\x.txt", "D:evil.ps1", "c:.git\\hooks\\pre-commit", "C:"] {
            assert!(outside_project(p), "{p}");
            assert!(!Rules::new(vec!["write".into(), "edit".into()]).allows("write", p), "{p}");
        }
        assert!(sensitive("C:.git\\hooks\\pre-commit"));
        assert!(!outside_project("src/a:b.rs"));
    }

    #[test]
    fn sensitive_paths() {
        for p in [
            ".git/hooks/pre-commit",
            ".git/config",
            "a/.git/config",
            ".mcp.json",
            ".claude-jr.json",
            ".claude/settings.json",
            ".GIT/config",
            // Windows aliases: trailing dots and spaces are dropped, and
            // `name::$INDEX_ALLOCATION` / `name:stream` name the same entry.
            ".git./hooks/pre-commit",
            ".git /config",
            ".git. . /config",
            ".git::$INDEX_ALLOCATION/hooks/pre-commit",
            ".mcp.json.",
            ".claude-jr.json:$DATA",
        ] {
            assert!(sensitive(p), "{p}");
        }
        for p in ["src/main.rs", ".gitignore", ".github/ci.yml", "mcp.json"] {
            assert!(!sensitive(p), "{p}");
        }
        // A bare rule doesn't cover them; an exact-path rule does.
        let r = Rules::new(vec!["edit".into(), "write".into()]);
        assert!(!r.allows("edit", ".git/hooks/pre-commit"));
        assert!(!r.allows("write", ".mcp.json"));
        assert!(r.allows("edit", "src/a.rs"));
        assert_eq!(Rules::always("edit", ".mcp.json"), "edit:.mcp.json");
        let r = Rules::new(vec![Rules::always("edit", ".mcp.json")]);
        assert!(r.allows("edit", ".mcp.json"));
        assert!(!r.allows("edit", ".git/config"));
    }

    #[test]
    fn globs() {
        assert!(glob("*", ""));
        assert!(glob("a*c", "abbbc"));
        assert!(glob("*.rs", "src/x.rs"));
        assert!(!glob("a*c", "abd"));
        assert!(glob("a**", "a"));
    }
}
