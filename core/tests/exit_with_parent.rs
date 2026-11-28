//! `--exit-with-parent`: closing the daemon's stdin makes it exit.
#![cfg(unix)]
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn daemon_stderr(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| "<unreadable>".into())
}

#[test]
fn daemon_exits_when_stdin_closes() {
    // Hermetic: the daemon's data/cache dirs live in a tempdir, not the runner's HOME.
    let home = tempfile::tempdir().unwrap();
    let err_path = home.path().join("stderr.log");
    let err_file = std::fs::File::create(&err_path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_reelvault-core"))
        .args(["--port", "0", "--no-catalog", "--exit-with-parent"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(err_file))
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .spawn()
        .expect("spawn daemon");
    let stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("REELVAULT_LISTENING_ON=") {
        line.clear();
        if out.read_line(&mut line).unwrap() == 0 {
            panic!(
                "daemon exited before listening; stderr:\n{}",
                daemon_stderr(&err_path)
            );
        }
    }
    assert!(child.try_wait().unwrap().is_none(), "daemon should be running");
    drop(stdin);
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            panic!(
                "daemon still running 5s after stdin closed; stderr:\n{}",
                daemon_stderr(&err_path)
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
