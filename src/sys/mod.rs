// What depends on the operating system: files and processes (os.rs), the
// shell commands run in, the sandbox (Linux), handing unused memory back
// (Linux), exit signals, turning on escape codes in the console (Windows),
// and comparing paths with or without case.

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

/// The bytes that tell one folder path from another: as written on Unix,
/// case-folded on Windows, whose file system ignores case (C:\Work\App and
/// c:\work\app are the same folder).
pub fn path_key(path: &std::path::Path) -> Vec<u8> {
    path_key_folded(path, cfg!(windows))
}

fn path_key_folded(path: &std::path::Path, fold_case: bool) -> Vec<u8> {
    match path.to_str() {
        Some(s) if fold_case => s.to_lowercase().into_bytes(),
        _ => path.as_os_str().as_encoded_bytes().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn escape_codes_work_on_unix_terminals() {
        assert!(super::escape_codes());
    }

    #[test]
    fn a_path_key_ignores_case_only_where_the_file_system_does() {
        use std::path::Path;
        let (a, b) = (Path::new(r"C:\Work\App"), Path::new(r"c:\work\app"));
        assert_eq!(super::path_key_folded(a, true), super::path_key_folded(b, true));
        assert_ne!(super::path_key_folded(a, false), super::path_key_folded(b, false));
        assert_ne!(super::path_key_folded(a, true), super::path_key_folded(Path::new(r"C:\Work\Ap"), true));
        assert_eq!(super::path_key(a), super::path_key_folded(a, cfg!(windows)));
    }
}
