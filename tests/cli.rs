//! The real program with a home folder of its own: the service, the history and `run`.

use std::{
    fs,
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cuebell"));
        command.args(args).env("CUEBELL_HOME", self.path()).current_dir(self.path());
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
    fn watch(&self, args: &[&str]) -> String {
        let text = self.ok(&[&["watch"], args].concat());
        text.split_whitespace().next().unwrap().to_owned()
    }
    fn history(&self) -> Value {
        serde_json::from_str(&self.ok(&["history", "--json"])).unwrap()
    }
    /// Asks until the history has this many events.
    fn events(&self, count: usize) -> Vec<Value> {
        let begin = Instant::now();
        loop {
            let events = self.history()["events"].as_array().unwrap().clone();
            if events.len() >= count {
                return events;
            }
            assert!(begin.elapsed() < Duration::from_secs(40), "only {events:?}");
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.command(&["stop"]).output();
    }
}

fn pretend() -> String {
    let dir = Path::new(env!("CARGO_BIN_EXE_cuebell")).parent().unwrap().join("examples");
    dir.join(format!("pretend{}", std::env::consts::EXE_SUFFIX)).to_str().unwrap().to_owned()
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned() + &String::from_utf8_lossy(&output.stderr)
}

#[test]
fn wait_and_its_exit_codes() {
    let home = Home::new();
    fs::write(home.path().join("a.log"), "ready\nerror: x\n").unwrap();
    let code = |args: &[&str]| home.run(args).status.code();
    assert_eq!(code(&["wait", "--log", "a.log", "--match", "ready"]), Some(0));
    assert_eq!(code(&["wait", "--log", "a.log", "--match", "nothing", "--fail", "error"]), Some(1));
    assert_eq!(code(&["wait", "--log", "a.log", "--match", "nothing", "--timeout", "200ms"]), Some(124));
    assert_eq!(code(&["wait"]), Some(2));
    assert_eq!(code(&["wait", "--log", "a.log"]), Some(2));
    assert_eq!(code(&["wait", "--nonsense"]), Some(2));
    assert!(!home.path().join("events.jsonl").exists(), "a simple wait needs no service");
}

#[test]
fn a_watch_goes_on_alone_and_is_remembered() {
    let home = Home::new();
    let id = home.watch(&["--name", "build", "--log", "b.log", "--match", "done"]);
    assert_eq!(home.history()["waiting"][0]["id"], id.as_str());
    let waiting = thread::spawn({
        let mut command = home.command(&["wait", "--log", "b.log", "--match", "done"]);
        move || command.output().unwrap()
    });
    fs::write(home.path().join("b.log"), "done in 3 s\n").unwrap();
    let events = home.events(1);
    assert_eq!((events[0]["id"].as_str(), events[0]["name"].as_str()), (Some(id.as_str()), Some("build")));
    assert!(waiting.join().unwrap().status.success());

    // The numbers go on after a restart, and nothing is reported twice
    home.ok(&["stop"]);
    let second = home.watch(&["--log", "b.log", "--match", "done"]);
    assert_ne!(id, second);
    let events = home.events(2);
    assert_eq!((events[0]["seq"].as_u64(), events[1]["seq"].as_u64()), (Some(1), Some(2)));
    let new: Value = serde_json::from_str(&home.ok(&["history", "--json", "--since", "1"])).unwrap();
    assert_eq!(new["events"].as_array().unwrap().len(), 1);
}

#[test]
fn cancel_and_unknown_ids() {
    let home = Home::new();
    let id = home.watch(&["--log", "c.log", "--match", "x"]);
    home.ok(&["cancel", &id]);
    assert_eq!(home.history()["waiting"].as_array().unwrap().len(), 0);
    assert_eq!(home.run(&["cancel", &id]).status.code(), Some(2));
    fs::write(home.path().join("c.log"), "x\n").unwrap();
    thread::sleep(Duration::from_millis(400));
    assert_eq!(home.history()["events"].as_array().unwrap().len(), 0, "a cancelled watch must not ring");
}

/// Silence is not success: a watch that is lost in a crash has to say so.
#[test]
fn a_crash_is_reported() {
    let home = Home::new();
    let id = home.watch(&["--name", "deploy", "--log", "d.log", "--match", "x"]);
    let service = service_pid(&home);
    kill(service);
    let begin = Instant::now();
    while running(service) {
        assert!(begin.elapsed() < Duration::from_secs(40));
        thread::sleep(Duration::from_millis(50));
    }
    let events = home.events(1);
    assert_eq!(events[0]["kind"], "watch.lost");
    assert_eq!(events[0]["id"], id.as_str());
    assert_eq!((events[0]["ok"].as_bool(), events[0]["name"].as_str()), (Some(false), Some("deploy")));
}

#[test]
fn a_damaged_history_does_not_stop_the_service() {
    let home = Home::new();
    let line =
        r#"{"seq":7,"id":"a","kind":"port.open","ok":true,"text":"x","time":"2026-01-01T00:00:00.000Z"}"#;
    fs::write(home.path().join("events.jsonl"), format!("{line}\nrubbish\n{}", &line[..40])).unwrap();
    fs::write(home.path().join("armed.json"), "[{").unwrap();
    fs::write(home.path().join("e.log"), "x\n").unwrap();
    home.watch(&["--log", "e.log", "--match", "x"]);
    let events = home.events(2);
    assert_eq!((events[0]["seq"].as_u64(), events[1]["seq"].as_u64()), (Some(7), Some(8)));
    home.ok(&["stop"]);
    assert_eq!(home.events(2).len(), 2, "both are still there after a restart");
}

/// The reason has to reach the agent at once and not after a time limit.
#[test]
fn a_service_that_cannot_start_says_why() {
    let home = Home::new();
    // The service cannot write its list of watches when there is a folder in the way
    fs::create_dir(home.path().join("armed.json")).unwrap();
    let begin = std::time::Instant::now();
    let output = home.run(&["watch", "--log", "a.log", "--match", "x"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(!output.stderr.is_empty() && begin.elapsed() < Duration::from_secs(40), "{output:?}");
}

/// Many agents at once, and no service yet: exactly one service starts, and nobody is lost.
#[test]
fn everybody_at_once() {
    let home = Home::new();
    let port = free_port().to_string();
    let all: Vec<_> = (0..12)
        .map(|_| {
            let mut command = home.command(&["watch", "--port", &port]);
            thread::spawn(move || command.output().unwrap())
        })
        .collect();
    for one in all {
        let output = one.join().unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    assert_eq!(home.history()["waiting"].as_array().unwrap().len(), 12);
    let _listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    assert_eq!(home.events(12).len(), 12);
}

#[test]
fn run_returns_when_the_server_is_ready_and_leaves_it_running() {
    let home = Home::new();
    let port = free_port();
    let pretend = pretend();
    let args = ["listen", &port.to_string(), "print", "ready now", "sleep", "40000"];
    // `output` reads until the pipe is closed. If the server had our pipe, that would be after forty seconds
    let output =
        home.run(&[&["run", "--ready", "ready", "--log", "s.log", "--", &pretend], &args[..]].concat());
    assert!(output.status.success() && text(&output).contains("ready after"), "{output:?}");
    assert!(TcpStream::connect(("127.0.0.1", port)).is_ok(), "the server is gone");
    let server = text(&output).split("process ").nth(1).unwrap().split(',').next().unwrap().parse().unwrap();

    let output = home.run(&["run", "--port", &port.to_string(), "--", &pretend, "print", "x"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output).contains("in use already"), "{output:?}");
    kill(server);
}

#[test]
fn run_removes_only_its_old_logs() {
    let home = Home::new();
    let logs = home.path().join("logs");
    fs::create_dir(&logs).unwrap();
    let age = |name: &str, days: u64| {
        let file = fs::File::create(logs.join(name)).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 24 * 3600)).unwrap();
    };
    age("old.log", 31);
    age("new.log", 29);
    age("old.txt", 31);
    home.ok(&["run", "--", &pretend(), "exit", "0"]);
    let left = |name: &str| logs.join(name).exists();
    assert!(!left("old.log") && left("new.log") && left("old.txt"));
    assert_eq!(fs::read_dir(&logs).unwrap().count(), 3, "the new run has a log of its own");
}

#[test]
fn run_tells_why_it_failed() {
    let home = Home::new();
    let pretend = pretend();
    let output =
        home.run(&["run", "--ready", "ready", "--", &pretend, "print", "cannot find module x", "exit", "7"]);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert!(text(&output).contains("before it was ready") && text(&output).contains("cannot find module x"));

    let output = home.run(&["run", "--ready", "ready", "--", &pretend, "print", "bye"]);
    assert_eq!(output.status.code(), Some(1), "ended without being ready: {output:?}");
    assert_eq!(home.run(&["run", "--", &pretend, "exit", "0"]).status.code(), Some(0));
    assert_eq!(home.run(&["run", "--", &pretend, "exit", "5"]).status.code(), Some(5));
    assert_eq!(home.run(&["run", "--", "cuebell-no-such-program"]).status.code(), Some(2));
    let output = home.run(&["run", "--timeout", "300ms", "--ready", "x", "--", &pretend, "sleep", "1500"]);
    assert_eq!(output.status.code(), Some(124));
}

/// `npm`, `npx` and `pnpm` are .cmd files on Windows.
#[cfg(windows)]
#[test]
fn run_finds_cmd_files_like_a_shell() {
    let home = Home::new();
    let bin = home.path().join("some bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("mytool.cmd"), "@echo got %1\r\n@exit /b 4\r\n").unwrap();
    // npm also puts a file without an ending there, for Git Bash
    fs::write(bin.join("mytool"), "#!/bin/sh\n").unwrap();
    let output = home
        .command(&["run", "--ready", "never", "--", "mytool", "a & b"])
        .env("PATH", &bin)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(text(&output).contains(r#"got "a & b""#), "{output:?}");
}

fn service_pid(home: &Home) -> u32 {
    home.ok(&["status"]).split("process ").nth(1).unwrap().trim().parse().unwrap()
}

#[cfg(windows)]
fn kill(pid: u32) {
    assert!(
        Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output().unwrap().status.success()
    );
}
#[cfg(windows)]
fn running(pid: u32) -> bool {
    let list = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}")]).output().unwrap();
    text(&list).contains(&pid.to_string())
}
#[cfg(unix)]
fn kill(pid: u32) {
    assert!(Command::new("kill").args(["-9", &pid.to_string()]).status().unwrap().success());
}
#[cfg(unix)]
fn running(pid: u32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).output().unwrap().status.success()
}
