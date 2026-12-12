// What depends on the operating system: files and processes (os.rs), the
// shell commands run in, the sandbox (Linux), handing unused memory back
// (Linux), exit signals, and turning on escape codes in the console (Windows).

pub mod mem;
pub mod os;
pub mod sandbox;
pub mod shell;
pub mod signals;

/// Makes the terminal act on escape codes written to stdout, rather than
/// print them. Unix terminals always do; a Windows console has to be told
/// (ENABLE_VIRTUAL_TERMINAL_PROCESSING). Returns whether they'll work.
pub fn escape_codes() -> bool {
    #[cfg(windows)]
    {
        crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn escape_codes_work_on_unix_terminals() {
        assert!(super::escape_codes());
    }
}
