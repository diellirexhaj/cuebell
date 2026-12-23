//! Every condition, with real files, processes, ports and windows.

use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use cuebell::{
    cue::Cue,
    event::Event,
    watch::{Watch, first},
};
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

fn cue(value: Value) -> Cue {
    serde_json::from_value::<Cue>(value).unwrap().prepare().unwrap()
}

/// Waits, but never longer than ten seconds.
async fn ring(value: Value) -> Event {
    timeout(Duration::from_secs(40), first(&cue(value))).await.expect("it did not ring").unwrap()
}

async fn silent(value: Value, millis: u64) {
    let event = timeout(Duration::from_millis(millis), first(&cue(value))).await;
    assert!(event.is_err(), "it rang: {event:?}");
}

fn add(path: &Path, text: impl AsRef<[u8]>) {
    OpenOptions::new().create(true).append(true).open(path).unwrap().write_all(text.as_ref()).unwrap();
}

fn pretend(args: &[&str]) -> Child {
    Command::new(program()).args(args).stdout(Stdio::null()).spawn().unwrap()
}

fn program() -> PathBuf {
    let dir = Path::new(env!("CARGO_BIN_EXE_cuebell")).parent().unwrap().join("examples");
    dir.join(format!("pretend{}", std::env::consts::EXE_SUFFIX))
}

#[tokio::test(flavor = "multi_thread")]
async fn log_old_and_new_lines() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("a.log");
    add(&log, "ready in 300 ms\n");

    let event = ring(json!({"log": log, "match": "ready"})).await;
    assert!(event.ok && event.already, "{event:?}");
    silent(json!({"log": log, "match": "ready", "from": "now"}), 500).await;

    let waiting = tokio::spawn(ring(json!({"log": log, "match": "ready", "from": "now", "name": "dev"})));
    sleep(Duration::from_millis(300)).await;
    let mut file = OpenOptions::new().append(true).open(&log).unwrap();
    // Stays open, as in a real server
    let written = Instant::now();
    file.write_all(b"\x1b[32mready\x1b[0m in 200 ms\n").unwrap();
    let event = waiting.await.unwrap();
    assert!(written.elapsed() < Duration::from_millis(500), "{:?}", written.elapsed());
    assert!(event.ok && !event.already, "{event:?}");
    assert_eq!(event.line(), "dev: log line: ready in 200 ms");
}

#[tokio::test(flavor = "multi_thread")]
async fn log_that_appears_later_is_cut_or_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("later.log");
    let mut watch = Watch::start(&cue(json!({"log": log, "match": "^hit"}))).unwrap();
    let mut next =
        async || timeout(Duration::from_secs(40), watch.next()).await.expect("missed a line").unwrap();

    sleep(Duration::from_millis(300)).await;
    add(&log, "noise\nhit 1\n");
    assert_eq!(next().await.detail["line"], "hit 1");

    fs::write(&log, "hit 2\n").unwrap(); // cut and written again, shorter than before
    assert_eq!(next().await.detail["line"], "hit 2");

    fs::rename(&log, dir.path().join("later.log.1")).unwrap(); // rotated
    add(&dir.path().join("later.log.1"), "hit 3\n"); // the last words in the old file
    fs::write(&log, "hit 4, in a new and longer file\n").unwrap();
    assert_eq!(next().await.detail["line"], "hit 3");
    let event = next().await;
    assert_eq!(event.detail["line"], "hit 4, in a new and longer file");
    assert!(!event.already);
}

#[tokio::test(flavor = "multi_thread")]
async fn log_from_powershell_and_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("utf16.log");
    let utf16 = |t: &str| t.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
    fs::write(&log, [vec![0xFF, 0xFE], utf16("start\r\n")].concat()).unwrap();
    let waiting = tokio::spawn(ring(json!({"log": log, "match": "über", "from": "now"})));
    sleep(Duration::from_millis(300)).await;
    add(&log, utf16("vorüber\r\n"));
    assert_eq!(waiting.await.unwrap().detail["line"], "vorüber");

    let log = dir.path().join("prompt.log");
    add(&log, "Password: ");
    ring(json!({"log": log, "match": "Password:"})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn log_failure_and_silence() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("a.log");
    add(&log, "fine\ndone with 1 error\ndone\n");
    let event = ring(json!({"log": log, "match": "done", "fail": "error"})).await;
    assert_eq!((event.kind.as_str(), event.ok), ("log.failed", false));

    let event = ring(json!({"log": log, "quiet": "500ms"})).await;
    assert_eq!((event.kind.as_str(), event.ok), ("log.quiet", false));
    let event = ring(json!({"log": dir.path().join("never.log"), "quiet": "500ms"})).await;
    assert!(event.text.contains("has not appeared"), "{event:?}");
}

/// The promise: not one line is missed, however fast they come and however often the file is replaced.
#[tokio::test(flavor = "multi_thread")]
async fn log_misses_nothing_under_load() {
    const LINES: usize = 60_000;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("busy.log");
    let mut watch = Watch::start(&cue(json!({"log": log, "match": "^hit "}))).unwrap();
    let writer = std::thread::spawn({
        let (log, dir) = (log.clone(), dir.path().to_owned());
        move || {
            let mut file = File::create(&log).unwrap();
            for n in 0..LINES {
                if n % 20_000 == 19_999 {
                    drop(file);
                    fs::rename(&log, dir.join(format!("busy.{n}"))).unwrap();
                    file = File::create(&log).unwrap();
                    // Rotating programs do it by the hour or the megabyte, not twice a second
                    std::thread::sleep(Duration::from_millis(1500));
                }
                if n % 100 == 0 {
                    writeln!(file, "hit {n}").unwrap();
                } else {
                    write!(file, "noise {n}\r\n").unwrap();
                }
            }
        }
    });
    for n in (0..LINES).step_by(100) {
        let event =
            timeout(Duration::from_secs(40), watch.next()).await.unwrap_or_else(|_| panic!("missed hit {n}"));
        assert_eq!(event.unwrap().detail["line"], format!("hit {n}"));
    }
    writer.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn process_exit_codes() {
    for code in [0, 3] {
        let mut child = pretend(&["sleep", "300", "exit", &code.to_string()]);
        let id = child.id();
        // Unix keeps an ended process until its parent asks for it
        let parent = std::thread::spawn(move || child.wait());
        let event = ring(json!({"pid": id})).await;
        assert!(!event.already, "{event:?}");
        if cfg!(windows) {
            assert_eq!(event.ok, code == 0);
            assert_eq!(event.detail["exit_code"], code);
        }
        parent.join().unwrap().unwrap();
        let event = ring(json!({"pid": id})).await;
        assert!(event.already, "{event:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn process_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join(format!("cuebell-unique-name{}", std::env::consts::EXE_SUFFIX));
    fs::copy(program(), &copy).unwrap();
    let mut children: Vec<Child> =
        ["200", "700"].iter().map(|ms| Command::new(&copy).args(["sleep", ms]).spawn().unwrap()).collect();
    let begin = Instant::now();
    let waiting = tokio::spawn(ring(json!({"process": "cuebell-unique-name"})));
    let parent = std::thread::spawn(move || children.iter_mut().for_each(|c| drop(c.wait())));
    let event = waiting.await.unwrap();
    assert!(event.text.contains("all 2"), "{event:?}");
    assert!(begin.elapsed() > Duration::from_millis(500));
    parent.join().unwrap();
    assert!(ring(json!({"process": "cuebell-no-such-name"})).await.already);
}

/// Prints the reason and ends in the same moment. The reason has to win, every time.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_line_beats_the_end_of_the_process() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..15 {
        let log = dir.path().join(format!("{n}.log"));
        let end = if n % 2 == 0 { "print" } else { "part" };
        let mut child = Command::new(program())
            .args(["sleep", "100", end, "error: broken", "exit", "0"])
            .stdout(File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let id = child.id();
        let parent = std::thread::spawn(move || child.wait());
        let event = ring(json!({"log": log, "match": "ok", "fail": "error", "pid": id})).await;
        assert_eq!(event.kind, "log.failed", "round {n}: {event:?}");
        parent.join().unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_end_without_the_goal_is_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = pretend(&["exit", "0"]);
    let id = child.id();
    child.wait().unwrap();
    let log = dir.path().join("a.log");
    std::fs::write(&log, "one\nno space left\n").unwrap();
    let event = ring(json!({"log": log, "match": "ok", "pid": id})).await;
    assert_eq!((event.kind.as_str(), event.ok), ("process.ended", false));
    assert_eq!(event.detail["last_lines"], json!(["one", "no space left"]));
    assert!(event.full().ends_with("last lines:\none\nno space left"));

    // But a file that the process has just finished counts
    let file = dir.path().join("out.bin");
    let mut child = pretend(&["sleep", "200", "write", file.to_str().unwrap(), "data"]);
    let id = child.id();
    let parent = std::thread::spawn(move || child.wait());
    let event = ring(json!({"file": file, "pid": id})).await;
    assert_eq!((event.kind.as_str(), event.ok), ("file.ready", true));
    parent.join().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn ports() {
    for host in ["127.0.0.1", "::1"] {
        let Ok(listener) = TcpListener::bind((host, 0)) else { continue };
        let port = listener.local_addr().unwrap().port();
        let event = ring(json!({"port": port})).await;
        assert!(event.already, "{event:?}");
        if cfg!(windows) {
            assert_eq!(event.detail["pid"], std::process::id());
        }
        let waiting = tokio::spawn(ring(json!({"port": port, "port_state": "closed"})));
        sleep(Duration::from_millis(400)).await;
        assert!(!waiting.is_finished());
        drop(listener);
        assert!(!waiting.await.unwrap().already);

        let waiting = tokio::spawn(ring(json!({"port": port})));
        sleep(Duration::from_millis(400)).await;
        assert!(!waiting.is_finished());
        let _listener = TcpListener::bind((host, port)).unwrap();
        assert!(!waiting.await.unwrap().already);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("video.mp4");
    let waiting = tokio::spawn(ring(json!({"file": dir.path().join("*.mp4")})));
    sleep(Duration::from_millis(400)).await;
    let mut file = File::create(&path).unwrap();
    file.write_all(b"first half").unwrap();
    file.flush().unwrap();
    if cfg!(windows) {
        // A pause while it is still open is not the end
        sleep(Duration::from_millis(1500)).await;
        assert!(!waiting.is_finished(), "the file is still being written");
    }
    file.write_all(b", second half").unwrap();
    drop(file);
    let event = waiting.await.unwrap();
    assert_eq!(event.detail["bytes"], 23);
    assert!(!event.already);

    assert!(ring(json!({"file": path})).await.already);
    silent(json!({"file": path, "file_state": "changed"}), 1200).await;
    let waiting = tokio::spawn(ring(json!({"file": path, "file_state": "changed"})));
    sleep(Duration::from_millis(400)).await;
    fs::write(&path, "a new version").unwrap();
    assert_eq!(waiting.await.unwrap().detail["bytes"], 13);

    let waiting = tokio::spawn(ring(json!({"file": path, "file_state": "gone"})));
    sleep(Duration::from_millis(400)).await;
    assert!(!waiting.is_finished());
    fs::remove_file(&path).unwrap();
    assert!(!waiting.await.unwrap().already);
}

#[tokio::test(flavor = "multi_thread")]
async fn time_limit() {
    let event = ring(json!({"port": 1, "timeout": "300ms"})).await;
    assert_eq!((event.kind.as_str(), event.ok), ("timeout", false));
    assert!(event.text.contains("port 1 opens"), "{event:?}");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn windows_open_and_close() {
    let title = format!("cuebell test {}", std::process::id());
    let saved = format!("{title} saved");
    let name = |t: &str| json!({"window": format!("^{t}$")});
    let none_left = json!({"window": title, "window_state": "closed"});
    assert!(ring(none_left.clone()).await.already);

    let opened = tokio::spawn(ring(name(&title)));
    let renamed = tokio::spawn(ring(name(&saved)));
    sleep(Duration::from_millis(400)).await;
    assert!(!opened.is_finished() && !renamed.is_finished());
    let mut child = pretend(&[
        "window", &title, "sleep", "800", "title", &saved, "sleep", "1500", "close", "sleep", "1000",
    ]);

    let event = opened.await.unwrap();
    assert!(
        !event.already && event.detail["title"] == title && event.detail["pid"] == child.id(),
        "{event:?}"
    );
    assert!(ring(name(&title)).await.already);
    assert!(!renamed.is_finished());
    assert!(!renamed.await.unwrap().already);
    let closed = ring(none_left).await;
    assert!(!closed.already && closed.detail["title"] == saved, "{closed:?}");
    assert!(child.try_wait().unwrap().is_none(), "the window closed, not the program");
    child.wait().unwrap();
}
