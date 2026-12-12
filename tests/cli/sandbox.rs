// --sandbox keeps writes inside the project.

use super::common::*;

#[test]
fn sandbox_confines_writes() {
    if !bwrap_works() {
        eprintln!("bwrap is not usable here; sandbox_error_paths covers the error side");
        return;
    }
    let outside = PathBuf::from(format!("/var/tmp/cjr-outside-{}", std::process::id()));
    std::fs::create_dir_all(&outside).unwrap();
    let target = outside.join("new.txt");
    let cmd = format!("touch {}; echo ok > inside.txt", target.display());
    let e = Env::with(&[("MOCK_ROUNDS", "1"), ("MOCK_CMD", &cmd)]);
    let o = e.run(&["--sandbox", "-y", "-p", "try to escape"]);
    let escaped = target.exists();
    let _ = std::fs::remove_dir_all(&outside);
    ok(&o);
    assert!(!escaped, "wrote outside the project");
    assert!(e.proj.join("inside.txt").exists(), "write inside the project failed: {}", o.err);
    assert!(e.requests_text().contains("Read-only file system"), "touch should have failed: {}", o.err);
}

#[test]
fn sandbox_hides_home_without_home_variable() {
    // A fake bwrap that writes down what it was asked to do.
    let e = Env::new();
    let bin = e.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let args = e.root.join("bwrap-args");
    let script = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", args.display());
    std::fs::write(bin.join("bwrap"), script).unwrap();
    std::fs::set_permissions(bin.join("bwrap"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let mut cmd = e.command(&["--sandbox", "-p", "hi"]);
    cmd.env_remove("HOME").env("PATH", path);
    let o = exec(cmd);
    let args = std::fs::read_to_string(&args).unwrap_or_else(|_| panic!("bwrap was not run: {}", o.err));
    let args: Vec<&str> = args.lines().collect();
    let hidden: Vec<&str> = args.windows(2).filter(|w| w[0] == "--tmpfs" && w[1] != "/tmp").map(|w| w[1]).collect();
    assert!(!hidden.is_empty(), "nothing over the home directory: {args:?}");
    // The home the system has on record for this user, as the rest of the program finds it.
    let passwd = Command::new("sh").args(["-c", "getent passwd $(id -u) | cut -d: -f6"]).output().unwrap();
    let passwd = String::from_utf8_lossy(&passwd.stdout).trim().to_string();
    if !passwd.is_empty() {
        assert!(hidden.contains(&passwd.as_str()), "{passwd} is not hidden: {args:?}");
    }
}

#[test]
fn sandbox_refuses_a_folder_that_holds_home() {
    // Binding such a folder would put the real home back over the hidden one.
    let e = Env::new();
    let bin = e.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let ran = e.root.join("bwrap-ran");
    std::fs::write(bin.join("bwrap"), format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
    std::fs::set_permissions(bin.join("bwrap"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let inner = e.proj.join("me");
    std::fs::create_dir_all(&inner).unwrap();
    let link = e.root.join("home-link");
    std::os::unix::fs::symlink(&e.proj, &link).unwrap();
    // A home inside the project, and the project itself as home through a symlink.
    for home in [&inner, &link] {
        let mut cmd = e.command(&["--sandbox", "-p", "hi"]);
        cmd.env("HOME", home).env("PATH", &path);
        let o = exec(cmd);
        assert!(!ran.exists(), "sandbox started with HOME={}: {}", home.display(), o.err);
        assert_ne!(o.code, 0, "HOME={}", home.display());
        assert!(o.err.contains("not from / or your home directory"), "HOME={}: {}", home.display(), o.err);
    }
}
