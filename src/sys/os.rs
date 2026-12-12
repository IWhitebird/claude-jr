// The few things files and processes do differently on Unix and on Windows:
// reading a file at an offset, telling two files apart, keeping a file to
// its owner, and starting, finding and stopping processes.

use std::fs::{File, OpenOptions};
use std::io;
use std::process::Command;

/// Reads into `buf` from `at`, without moving the file's own position.
#[cfg(unix)]
pub fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    std::os::unix::fs::FileExt::read_at(file, buf, at)
}

#[cfg(windows)]
pub fn read_at(file: &File, buf: &mut [u8], at: u64) -> io::Result<usize> {
    match std::os::windows::fs::FileExt::seek_read(file, buf, at) {
        // Windows reports the end of a file as an error here.
        Err(e) if e.raw_os_error() == Some(38) => Ok(0),
        other => other,
    }
}

pub fn read_exact_at(file: &File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    while !buf.is_empty() {
        match read_at(file, buf, at) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn write_all_at(file: &File, mut bytes: &[u8], mut at: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        #[cfg(unix)]
        let wrote = std::os::unix::fs::FileExt::write_at(file, bytes, at);
        #[cfg(windows)]
        let wrote = std::os::windows::fs::FileExt::seek_write(file, bytes, at);
        match wrote {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n..];
                at += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Two numbers that are the same for the same file and differ between files.
#[cfg(unix)]
pub fn file_id(file: &File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
pub fn file_id(file: &File) -> io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    let mut info = win::FileInfo::default();
    // SAFETY: the handle is this open file's, and `info` is the struct the call fills in.
    if unsafe { win::GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.volume as u64, (info.index_high as u64) << 32 | info.index_low as u64))
}

/// Gives `file`, a new copy meant to be renamed over the file `old` describes
/// (at `old_path`), that file's owner and group. False when the copy can't stand in for it:
/// other names link to the old file, or its owner can't be given away.
#[cfg(unix)]
pub fn take_place(file: &File, old: &std::fs::Metadata, _old_path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    old.nlink() <= 1 && std::os::unix::fs::fchown(file, Some(old.uid()), Some(old.gid())).is_ok()
}

#[cfg(windows)]
pub fn take_place(_file: &File, _old: &std::fs::Metadata, old_path: &std::path::Path) -> bool {
    use std::os::windows::io::AsRawHandle;
    // std's Metadata has no stable link count here: ask the file itself.
    let Ok(old) = File::open(old_path) else { return false };
    let mut info = win::FileInfo::default();
    // SAFETY: the handle is this open file's, and `info` is the struct the call fills in.
    unsafe { win::GetFileInformationByHandle(old.as_raw_handle(), &mut info) != 0 && info.links <= 1 }
}

/// Takes `file` for this process until it is closed, if no one else has:
/// false means another holder (another window on the same conversation).
/// The file can still be read and written by anyone.
#[cfg(unix)]
pub fn claim(file: &File) -> bool {
    !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// On Windows a locked stretch of a file can't be read by others, so the
/// lock is put on one byte far past anything the file will hold.
#[cfg(windows)]
pub fn claim(file: &File) -> bool {
    use std::os::windows::io::AsRawHandle;
    const FAIL_AT_ONCE_AND_EXCLUSIVE: u32 = 1 | 2;
    let mut at = win::Overlapped { offset_high: 0x4000_0000, ..Default::default() };
    // SAFETY: the handle is this open file's; `at` lives through the call.
    unsafe { win::LockFileEx(file.as_raw_handle(), FAIL_AT_ONCE_AND_EXCLUSIVE, 0, 1, 0, &mut at) != 0 }
}

/// Makes a file that is about to be created readable by its owner only
/// (`mode` on Unix; on Windows a file in the user's folder already is).
pub fn owner_only(options: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, mode);
    #[cfg(windows)]
    let _ = mode;
    options
}

/// The same for a file that already exists.
pub fn keep_to_owner(file: &File, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    return file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode));
    #[cfg(windows)]
    {
        let _ = (file, mode);
        Ok(())
    }
}

/// Creates `dir` (and its parents) and keeps the directory itself to its owner.
pub fn private_dir(dir: &std::path::Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// Starts `cmd` apart from us, so that a Ctrl+C meant for claude-jr doesn't
/// reach it and it can be stopped together with everything it starts.
/// `detached`: it also outlives the terminal it was started from.
pub fn apart(cmd: &mut Command, detached: bool) -> &mut Command {
    #[cfg(unix)]
    {
        let _ = detached;
        std::os::unix::process::CommandExt::process_group(cmd, 0);
    }
    #[cfg(windows)]
    {
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        // A console of its own that nobody sees: not ours, so closing our
        // terminal leaves it running, yet there for the shells it starts.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let flags = CREATE_NEW_PROCESS_GROUP | if detached { CREATE_NO_WINDOW } else { 0 };
        if detached {
            // A child gets every handle of ours that may be inherited. If it
            // got our output pipe, whoever reads that pipe (a script capturing
            // what we print) would wait for the child to finish too.
            const INHERIT: u32 = 1;
            for stream in [-10i32, -11, -12] {
                // SAFETY: changes a flag on this process's own standard handles.
                unsafe { win::SetHandleInformation(win::GetStdHandle(stream as u32), INHERIT, 0) };
            }
        }
        std::os::windows::process::CommandExt::creation_flags(cmd, flags);
    }
    cmd
}

/// Call once `child`, started with `apart`, is running, so that `kill_tree`
/// reaches everything it goes on to start. On Unix the process group already
/// does that. On Windows the child is put in a job: the processes of Git's
/// bash don't keep the parent links a kill of "the tree" would follow.
pub fn hold(child: &std::process::Child) {
    #[cfg(unix)]
    let _ = child;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: makes a job, puts the child in it, and keeps the job's handle.
        unsafe {
            let job = win::CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if !job.is_null() && win::AssignProcessToJobObject(job, child.as_raw_handle()) != 0 {
                win::keep_job(child.id(), job as usize);
            } else if !job.is_null() {
                win::CloseHandle(job);
            }
        }
    }
}

/// Call when a held process has ended by itself (what it left running stays).
pub fn release(pid: u32) {
    #[cfg(unix)]
    let _ = pid;
    #[cfg(windows)]
    if let Some(job) = win::take_job(pid) {
        // SAFETY: closes the handle `hold` kept.
        unsafe { win::CloseHandle(job as *mut std::ffi::c_void) };
    }
}

/// Kills a process started with `apart` and everything it started.
pub fn kill_tree(pid: u32) {
    #[cfg(unix)]
    signal(-i64::from(pid), 9);
    #[cfg(windows)]
    {
        if let Some(job) = win::take_job(pid) {
            // SAFETY: ends every process in the job `hold` made, then closes it.
            unsafe {
                win::TerminateJobObject(job as *mut std::ffi::c_void, 1);
                win::CloseHandle(job as *mut std::ffi::c_void);
            }
        }
        // And by parent links, for a process that was never held (a worker).
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// This machine's name, for telling workers apart ("host" if it can't be found).
pub fn host_name() -> String {
    #[cfg(unix)]
    let found = std::env::var("HOSTNAME").ok().or_else(|| {
        ["/proc/sys/kernel/hostname", "/etc/hostname"]
            .iter()
            .find_map(|p| std::fs::read_to_string(p).ok())
            .or_else(|| Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()))
    });
    #[cfg(windows)]
    let found = std::env::var("COMPUTERNAME").ok();
    found.map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| "host".into())
}

/// Sends a signal to process `pid`, or, when `pid` is negative, to the whole
/// group that process -`pid` leads. Never to 0 or -1: those mean "my own
/// group" and "every process I may signal".
#[cfg(unix)]
fn signal(pid: i64, signal: i32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: a system call that takes two numbers.
    !(-1..=0).contains(&pid) && unsafe { kill(pid, signal) } == 0
}

/// Asks a process to stop (SIGTERM), leaving it time to tidy up.
#[cfg(unix)]
pub fn terminate(pid: u64) {
    signal(i64::try_from(pid).unwrap_or(0), 15);
}

/// Whether a process with this id exists. Signal 0 sends nothing; it only asks.
#[cfg(unix)]
pub fn alive(pid: u64) -> bool {
    signal(i64::try_from(pid).unwrap_or(0), 0)
}

#[cfg(windows)]
pub fn alive(pid: u64) -> bool {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const STILL_RUNNING: u32 = 258; // WAIT_TIMEOUT
    if pid == 0 {
        return false;
    }
    // SAFETY: plain system calls on a handle that is opened and closed here.
    unsafe {
        let handle = win::OpenProcess(SYNCHRONIZE, 0, pid as u32);
        if handle.is_null() {
            return false;
        }
        let running = win::WaitForSingleObject(handle, 0) == STILL_RUNNING;
        win::CloseHandle(handle);
        running
    }
}

/// This process's own CPU time so far and the most memory it has held, in
/// kB, as the system counts them. What the commands it started used is not in
/// it. (Exact, where /proc's figures come in hundredths of a second.)
#[cfg(unix)]
pub fn own_usage() -> Option<(std::time::Duration, u64)> {
    #[repr(C)]
    struct Time {
        seconds: i64,
        #[cfg(target_os = "macos")]
        micros: i32,
        #[cfg(not(target_os = "macos"))]
        micros: i64,
    }
    /// The system's `struct rusage`: two times, the peak, thirteen counts we don't read.
    #[repr(C)]
    struct Usage {
        user: Time,
        system: Time,
        peak: i64,
        rest: [i64; 13],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Usage) -> i32;
    }
    let mut usage = std::mem::MaybeUninit::<Usage>::zeroed();
    // SAFETY: the system fills a struct of the size it documents; 0 is "this process".
    let usage = unsafe {
        if getrusage(0, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let time = |t: &Time| std::time::Duration::new(t.seconds.max(0) as u64, (t.micros.max(0) as u32) * 1000);
    // (macOS gives the peak in bytes, Linux in kB.)
    let peak = if cfg!(target_os = "macos") { usage.peak / 1024 } else { usage.peak };
    // On Linux that peak is no less than the size of whoever started us (it
    // is carried across exec), so a small program started by a big one looks
    // big. /proc's VmHWM is this program's own.
    let own = std::fs::read_to_string("/proc/self/status").ok().and_then(|status| {
        status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .and_then(|v| v.split_whitespace().next()?.parse::<i64>().ok())
    });
    Some((time(&usage.user) + time(&usage.system), own.unwrap_or(peak).max(0) as u64))
}

#[cfg(windows)]
pub fn own_usage() -> Option<(std::time::Duration, u64)> {
    usage(None).map(|(_, peak, cpu)| (cpu, peak))
}

/// What Windows knows about a process's use (None: this process): memory
/// now and at its peak in kB, and CPU time. Linux and macOS are read where
/// /stats is (ui/stats.rs), from /proc and ps.
#[cfg(windows)]
pub fn usage(pid: Option<u32>) -> Option<(u64, u64, std::time::Duration)> {
    const QUERY_LIMITED: u32 = 0x1000;
    // SAFETY: plain system calls filling structs of the documented sizes, on
    // a handle that is opened and closed here (or the process's own).
    unsafe {
        let handle = match pid {
            Some(pid) => win::OpenProcess(QUERY_LIMITED, 0, pid),
            None => win::GetCurrentProcess(),
        };
        if handle.is_null() {
            return None;
        }
        let mut memory = [0usize; 9]; // PROCESS_MEMORY_COUNTERS: two u32, then eight sizes
        let size = std::mem::size_of_val(&memory) as u32;
        *memory.as_mut_ptr().cast::<u32>() = size;
        let mut times = [[0u32; 2]; 4]; // created, exited, in the kernel, in the program
        let ok = win::K32GetProcessMemoryInfo(handle, memory.as_mut_ptr().cast(), size) != 0
            && win::GetProcessTimes(handle, &mut times[0], &mut times[1], &mut times[2], &mut times[3]) != 0;
        if pid.is_some() {
            win::CloseHandle(handle);
        }
        let ticks = |t: [u32; 2]| (t[1] as u64) << 32 | t[0] as u64; // 100 ns each
        let cpu = std::time::Duration::from_nanos((ticks(times[2]) + ticks(times[3])) * 100);
        ok.then_some((memory[2] as u64 / 1024, memory[1] as u64 / 1024, cpu))
    }
}

/// The Windows calls used above and in signals.rs, declared here so that no
/// extra crate is needed for them.
#[cfg(windows)]
pub mod win {
    use std::ffi::c_void;
    use std::sync::Mutex;

    /// The job each held process is in: (process id, the job's handle).
    static JOBS: Mutex<Vec<(u32, usize)>> = Mutex::new(Vec::new());

    pub fn keep_job(pid: u32, job: usize) {
        JOBS.lock().unwrap_or_else(|e| e.into_inner()).push((pid, job));
    }

    pub fn take_job(pid: u32) -> Option<usize> {
        let mut jobs = JOBS.lock().unwrap_or_else(|e| e.into_inner());
        let at = jobs.iter().position(|j| j.0 == pid)?;
        Some(jobs.swap_remove(at).1)
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct FileInfo {
        pub attributes: u32,
        pub times: [u32; 6],
        pub volume: u32,
        pub size_high: u32,
        pub size_low: u32,
        pub links: u32,
        pub index_high: u32,
        pub index_low: u32,
    }

    #[repr(C)]
    pub struct Overlapped {
        pub internal: usize,
        pub internal_high: usize,
        pub offset: u32,
        pub offset_high: u32,
        pub event: *mut c_void,
    }

    impl Default for Overlapped {
        fn default() -> Self {
            Overlapped { internal: 0, internal_high: 0, offset: 0, offset_high: 0, event: std::ptr::null_mut() }
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn LockFileEx(
            file: *mut c_void,
            flags: u32,
            reserved: u32,
            low: u32,
            high: u32,
            at: *mut Overlapped,
        ) -> i32;
        pub fn GetFileInformationByHandle(file: *mut c_void, info: *mut FileInfo) -> i32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        pub fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        pub fn CreateJobObjectW(security: *mut c_void, name: *const u16) -> *mut c_void;
        pub fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        pub fn TerminateJobObject(job: *mut c_void, code: u32) -> i32;
        pub fn GetStdHandle(which: u32) -> *mut c_void;
        pub fn GetCurrentProcess() -> *mut c_void;
        pub fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut c_void, size: u32) -> i32;
        pub fn GetProcessTimes(
            process: *mut c_void,
            created: *mut [u32; 2],
            exited: *mut [u32; 2],
            kernel: *mut [u32; 2],
            user: *mut [u32; 2],
        ) -> i32;
        pub fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
        pub fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_read_and_written_at_an_offset_and_told_apart() {
        let dir = std::env::temp_dir().join(format!("cjr-os-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::write(&a, "0123456789").unwrap();
        std::fs::write(&b, "").unwrap();
        let file = OpenOptions::new().read(true).write(true).open(&a).unwrap();
        let mut four = [0u8; 4];
        read_exact_at(&file, &mut four, 3).unwrap();
        assert_eq!(&four, b"3456");
        assert_eq!(read_at(&file, &mut four, 8).unwrap(), 2, "what is left");
        assert_eq!(read_at(&file, &mut four, 10).unwrap(), 0, "the end is not an error");
        assert_eq!(read_exact_at(&file, &mut four, 8).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        write_all_at(&file, b"ab", 9).unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "012345678ab");

        let again = File::open(&a).unwrap();
        assert_eq!(file_id(&file).unwrap(), file_id(&again).unwrap());
        assert_ne!(file_id(&file).unwrap(), file_id(&File::open(&b).unwrap()).unwrap());

        // Whoever claims a file first has it; it stays readable meanwhile.
        assert!(claim(&file));
        assert!(!claim(&again), "someone else has it");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "012345678ab");
        drop(file);
        // (A program another test is just starting can hold a copy of the file for a moment.)
        let freed = (0..100).any(|_| {
            claim(&again) || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        });
        assert!(freed, "free once the holder closed it");

        let private = dir.join("private");
        let made = owner_only(OpenOptions::new().create(true).write(true), 0o600).open(&private).unwrap();
        keep_to_owner(&made, 0o600).unwrap();
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&made.metadata().unwrap().permissions()) & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn its_own_cpu_and_peak_memory_are_read() {
        let (before, peak) = own_usage().unwrap();
        assert!(peak > 500, "{peak} kB");
        // Work costs CPU, and holding memory raises the peak. (Windows counts
        // CPU in steps of 1/64 s: work until the count has moved.)
        let held: Vec<u64> = (0..2_000_000).map(|n| n * n % 7).collect();
        let (started, mut sum) = (std::time::Instant::now(), held.iter().sum::<u64>());
        while own_usage().unwrap().0 <= before && started.elapsed() < std::time::Duration::from_secs(20) {
            sum = sum.wrapping_add(held.iter().sum::<u64>());
        }
        assert!(sum > 0);
        let (after, grown) = own_usage().unwrap();
        assert!(after > before, "{before:?} then {after:?}");
        assert!(grown >= peak && grown > 8_000, "{peak} kB then {grown} kB");
    }

    #[test]
    fn a_process_is_found_while_it_runs_and_killed_with_what_it_started() {
        assert!(alive(std::process::id() as u64));
        assert!(!alive(0));
        // 0 and -1 would reach this whole group, or everything: nothing is sent to them.
        #[cfg(unix)]
        {
            assert!(!signal(0, 0) && !signal(-1, 0) && !signal(i64::MAX, 0));
            terminate(0);
            kill_tree(0);
            kill_tree(1);
        }
        let shell = crate::sys::shell::shell();
        let mut child = apart(&mut shell.command("sleep 30 & sleep 30"), false).spawn().unwrap();
        hold(&child);
        let pid = child.id();
        assert!(alive(pid as u64));
        kill_tree(pid);
        let _ = child.wait();
        assert!(!alive(pid as u64));
    }
}
