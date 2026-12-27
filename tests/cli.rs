// SPDX-FileCopyrightText: 2022 Dinko Korunic <dinko.korunic@gmail.com>
// SPDX-License-Identifier: MIT

//! Tests of the compiled binary, for behaviour that only a process shows: exit
//! status, stderr, signals, resource limits and latency.
#![cfg(unix)]

use std::io::{BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Far above what a passing test needs, far below what the slow walk takes.
const DEADLINE: Duration = Duration::from_secs(10);

fn minifind(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_minifind"));
    cmd.args(args).arg(dir);
    cmd
}

fn output(dir: &Path, args: &[&str]) -> Output {
    minifind(dir, args).output().unwrap()
}

/// File names printed, sorted.
fn names(out: &Output) -> Vec<String> {
    let mut v: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.rsplit('/').next().unwrap().to_string())
        .collect();
    v.sort();
    v
}

fn signal(child: &Child, sig: i32) {
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    // SAFETY: plain syscall on a child that has not been reaped yet.
    assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
}

/// Waits for exit, killing the child and failing once `DEADLINE` has passed.
fn wait(child: &mut Child) -> ExitStatus {
    let start = Instant::now();
    while start.elapsed() < DEADLINE {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    panic!("still running after {DEADLINE:?}");
}

/// One match at the top of a tree that takes a minute to walk with `-s 5`.
fn slow_tree() -> TempDir {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("hit"), b"x").unwrap();
    for i in 0..300 {
        std::fs::create_dir(tmp.path().join(format!("d{i}"))).unwrap();
    }
    tmp
}

#[test]
fn clean_walk_exits_zero() {
    let tmp = TempDir::new().unwrap();
    let out = output(tmp.path(), &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

#[test]
fn unreadable_directory_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return; // root can read everything
    }
    let tmp = TempDir::new().unwrap();
    let locked = tmp.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(tmp.path().join("seen"), b"x").unwrap();
    let mode = std::fs::Permissions::from_mode;
    std::fs::set_permissions(&locked, mode(0o000)).unwrap();
    let out = output(tmp.path(), &["-mindepth", "1"]);
    std::fs::set_permissions(&locked, mode(0o755)).unwrap();

    assert_eq!(names(&out), ["locked", "seen"], "the walk must continue");
    assert!(String::from_utf8_lossy(&out.stderr).contains("locked"));
    assert_eq!(out.status.code(), Some(1));
}

#[cfg(target_os = "linux")]
#[test]
fn full_disk_exits_nonzero() {
    let tmp = TempDir::new().unwrap();
    let full = std::fs::File::options().write(true).open("/dev/full").unwrap();
    let out = minifind(tmp.path(), &[])
        .stdout(full)
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("write error"));
}

#[test]
fn control_characters_in_errors_are_escaped() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return; // root can read everything
    }
    let tmp = TempDir::new().unwrap();
    let locked = tmp.path().join("a\x1b[2Jb\nminifind: fake");
    std::fs::create_dir(&locked).unwrap();
    let mode = std::fs::Permissions::from_mode;
    std::fs::set_permissions(&locked, mode(0o000)).unwrap();
    let out = output(tmp.path(), &[]);
    std::fs::set_permissions(&locked, mode(0o755)).unwrap();

    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("fake") && !err.contains('\x1b'), "{err:?}");
    assert_eq!(err.lines().count(), 1, "{err:?}");
}

/// A comb: siblings at every level keep each level's fd pinned.
fn comb() -> (TempDir, usize) {
    let tmp = TempDir::new().unwrap();
    let mut dir = tmp.path().to_path_buf();
    for _ in 0..60 {
        for j in 0..4 {
            std::fs::create_dir_all(dir.join(format!("s{j}/x"))).unwrap();
        }
        dir.push("n");
        std::fs::create_dir(&dir).unwrap();
    }
    (tmp, 1 + 60 * 9)
}

#[test]
fn low_fd_limit_loses_nothing() {
    let (tmp, total) = comb();
    for threads in ["2", "9"] {
        let out = Command::new("sh")
            .args(["-c", "ulimit -n 20; exec \"$@\"", "sh"])
            .args([env!("CARGO_BIN_EXE_minifind"), "-x", threads])
            .arg(tmp.path())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(names(&out).len(), total, "threads={threads}: {err}");
        assert_eq!(out.status.code(), Some(0), "{err}");
    }
}

#[test]
fn size_range_is_an_intersection() {
    let tmp = TempDir::new().unwrap();
    for (name, len) in [("small", 100), ("mid", 5000), ("big", 50_000)] {
        std::fs::write(tmp.path().join(name), vec![0u8; len]).unwrap();
    }
    let args = ["-type", "f", "-size", "+1k", "-size", "-10k"];
    assert_eq!(names(&output(tmp.path(), &args)), ["mid"]);
}

#[test]
fn newer_sees_subsecond_differences() {
    let tmp = TempDir::new().unwrap();
    let base = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (name, ms) in [("older", 50), ("ref", 100), ("later", 900)] {
        let f = std::fs::File::create(tmp.path().join(name)).unwrap();
        f.set_modified(base + Duration::from_millis(ms)).unwrap();
    }
    let reference = tmp.path().join("ref");
    let args = ["-type", "f", "-newer", reference.to_str().unwrap()];
    assert_eq!(names(&output(tmp.path(), &args)), ["later"]);
}

#[test]
fn follow_applies_type_to_the_target() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("file"), b"x").unwrap();
    for (to, link) in [("file", "link"), ("gone", "broken")] {
        std::os::unix::fs::symlink(to, tmp.path().join(link)).unwrap();
    }
    let run = |args: &[&str]| names(&output(tmp.path(), args));
    assert_eq!(run(&["-L", "-type", "f"]), ["file", "link"]);
    assert_eq!(run(&["-L", "-type", "l"]), ["broken"]);
    assert_eq!(run(&["-type", "l"]), ["broken", "link"]);
}

#[test]
fn quit_does_not_finish_the_walk() {
    // The only match comes first, so no later match can end the walk.
    let tmp = slow_tree();
    let mut child =
        minifind(tmp.path(), &["-s", "5", "-name", "hit", "-quit"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
    assert_eq!(wait(&mut child).code(), Some(0));
}

#[test]
fn sparse_match_is_printed_during_the_walk_and_sigint_exits_130() {
    let tmp = slow_tree();
    let mut child = minifind(tmp.path(), &["-s", "5", "-name", "hit"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    assert!(line.ends_with("hit\n"));
    assert!(start.elapsed() < DEADLINE, "took {:?}", start.elapsed());

    signal(&child, libc::SIGINT);
    assert_eq!(wait(&mut child).code(), Some(130));
}

#[test]
fn second_signal_ends_a_walk_stalled_on_its_reader() {
    let tmp = TempDir::new().unwrap();
    for i in 0..3000 {
        let name = format!("{i:0>150}");
        std::fs::write(tmp.path().join(name), b"").unwrap();
    }
    // more output than a pipe holds, and nobody reads it
    let mut child =
        minifind(tmp.path(), &[]).stdout(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none(), "must be stalled");
    signal(&child, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(100));
    signal(&child, libc::SIGTERM);
    assert_eq!(wait(&mut child).code(), Some(143));
}

#[test]
fn throttled_walk_does_not_burn_cpu() {
    let tmp = TempDir::new().unwrap();
    for i in 0..40 {
        std::fs::create_dir(tmp.path().join(format!("d{i}"))).unwrap();
    }
    let start = Instant::now();
    #[allow(clippy::zombie_processes)] // reaped by wait4 below
    let child = minifind(tmp.path(), &["-s", "20", "-x", "8"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let pid = libc::pid_t::try_from(child.id()).unwrap();
    let mut status = 0;
    // SAFETY: an all-zero rusage is valid, and wait4 only writes to the two
    // live out-pointers. This reaps the child, which is not used afterwards.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        assert_eq!(libc::wait4(pid, &raw mut status, 0, &raw mut usage), pid);
        usage
    };
    let wall = start.elapsed().as_secs_f64();
    assert!(ExitStatus::from_raw(status).success());
    #[allow(clippy::cast_precision_loss, clippy::cast_lossless)]
    let cpu = [usage.ru_utime, usage.ru_stime]
        .iter()
        .map(|t| t.tv_sec as f64 + t.tv_usec as f64 / 1e6)
        .sum::<f64>();
    assert!(cpu < wall * 0.4, "{cpu:.2}s of CPU in {wall:.2}s");
}

#[test]
fn iname_family_ignores_case_for_its_own_pattern_only() {
    let tmp = TempDir::new().unwrap();
    for name in ["KEEP.TXT", "keep.log", "drop.txt"] {
        std::fs::write(tmp.path().join(name), b"").unwrap();
    }
    let run = |args: &[&str]| {
        names(&output(tmp.path(), &[&["-type", "f"], args].concat()))
    };
    assert_eq!(
        run(&["-iname", "*.txt", "-E", "keep.*"]),
        ["KEEP.TXT", "drop.txt"]
    );
    assert_eq!(run(&["-iname", "*.txt", "-name", "KEEP.LOG"]).len(), 2);
    assert_eq!(run(&["-iname", "*.txt", "-path", "*KEEP*"]), ["KEEP.TXT"]);
    assert_eq!(run(&["-ipath", "*/keep.*", "-name", "*.TXT"]), ["KEEP.TXT"]);
    assert_eq!(run(&["-iregex", "a^|keep", "-regex", "DROP"]).len(), 2);
    // -i still applies to everything
    assert_eq!(run(&["-i", "-name", "*.txt", "-E", "keep.*"]), ["drop.txt"]);
}

#[test]
fn ilname_ignores_case_for_its_own_pattern_only() {
    let tmp = TempDir::new().unwrap();
    for (to, link) in [("LIB.SO", "l"), ("lib.so", "L2")] {
        std::os::unix::fs::symlink(to, tmp.path().join(link)).unwrap();
    }
    let run = |args: &[&str]| names(&output(tmp.path(), args));
    assert_eq!(run(&["-ilname", "*.so"]), ["L2", "l"]);
    assert_eq!(run(&["-ilname", "*.so", "-name", "L"]).len(), 0);
}

#[test]
fn symlinked_start_path_is_resolved() {
    let tmp = TempDir::new().unwrap();
    std::fs::create_dir(tmp.path().join("real")).unwrap();
    std::fs::write(tmp.path().join("real/f"), b"").unwrap();
    std::os::unix::fs::symlink("real", tmp.path().join("link")).unwrap();
    let out = minifind(Path::new("link"), &["-type", "f"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    let want = tmp.path().canonicalize().unwrap().join("real/f");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{}\n", want.display())
    );
}

// macOS filesystems refuse such names
#[cfg(target_os = "linux")]
#[test]
fn non_utf8_start_path_is_accepted() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(std::ffi::OsStr::from_bytes(b"bad\xff"));
    std::fs::create_dir(&dir).unwrap();
    let out = output(&dir, &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, [dir.as_os_str().as_bytes(), b"\n"].concat());
}
