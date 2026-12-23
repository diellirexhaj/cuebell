//! Talks to `cuebell mcp` like an agent does.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

struct Agent {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    home: tempfile::TempDir,
}

impl Agent {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_cuebell"))
            .arg("mcp")
            .env("CUEBELL_HOME", home.path())
            .current_dir(home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, output) = channel();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                // Every line has to be a message, anything else breaks an agent
                let message: Value =
                    serde_json::from_str(&line).unwrap_or_else(|_| panic!("not JSON: {line}"));
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        let input = child.stdin.take();
        Self { child, input, output, home }
    }
    fn raw(&mut self, line: &str) {
        writeln!(self.input.as_mut().unwrap(), "{line}").unwrap();
    }
    fn send(&mut self, id: Value, method: &str, params: Value) {
        self.raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string());
    }
    fn next(&self) -> Value {
        self.output.recv_timeout(Duration::from_secs(60)).expect("no answer")
    }
    fn silent(&self, millis: u64) {
        let message = self.output.recv_timeout(Duration::from_millis(millis));
        assert!(message.is_err(), "unexpected: {message:?}");
    }
    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.send(json!("q"), method, params);
        let answer = self.next();
        assert_eq!(answer["id"], "q", "{answer}");
        answer
    }
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.ask("tools/call", json!({"name": name, "arguments": arguments}))["result"].clone()
    }
    fn write(&self, name: &str, text: &str) {
        fs::write(self.home.path().join(name), text).unwrap();
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.input.take();
        let _ = Command::new(env!("CARGO_BIN_EXE_cuebell"))
            .arg("stop")
            .env("CUEBELL_HOME", self.home.path())
            .output();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn both_ways_to_say_hello() {
    let mut agent = Agent::new();
    for (asked, given) in [("2025-06-18", "2025-06-18"), ("1999-01-01", "2025-11-25")] {
        let answer = agent.ask("initialize", json!({"protocolVersion": asked, "capabilities": {}}));
        assert_eq!(answer["result"]["protocolVersion"], given);
        assert_eq!(answer["result"]["serverInfo"]["name"], "cuebell");
    }
    agent.raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    assert_eq!(agent.ask("ping", json!({}))["result"], json!({}));

    let meta = |v: &str| json!({"_meta": {"io.modelcontextprotocol/protocolVersion": v}});
    let answer = agent.ask("server/discover", meta("2026-07-28"));
    assert_eq!(answer["result"]["supportedVersions"], json!(["2026-07-28"]));
    assert!(answer["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/events"].is_object());
    agent.send(json!("s"), "subscriptions/listen", json!({"notifications": {"toolsListChanged": true}}));
    let confirmed = agent.next();
    assert_eq!(confirmed["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(confirmed["params"]["notifications"], json!({}));
    let answer = agent.ask("server/discover", meta("2031-01-01"));
    assert_eq!(answer["error"]["code"], -32022);
    assert_eq!(answer["error"]["data"]["supported"][0], "2026-07-28");
}

#[test]
fn nonsense_does_not_stop_it() {
    let mut agent = Agent::new();
    agent.raw("this is not json");
    assert_eq!(agent.next()["error"]["code"], -32700);
    agent.raw("");
    agent.raw("[]");
    agent.raw("42");
    assert_eq!(agent.ask("no/such/method", json!({}))["error"]["code"], -32601);
    assert_eq!(agent.ask("tools/call", json!({"name": "rm"}))["error"]["code"], -32602);
    for bad in [
        json!({}),
        json!({"log": "a.log"}),
        json!({"port": 99999}),
        json!({"prot": 1}),
        json!([1]),
        json!({"id": "x", "port": 1}),
    ] {
        let result = agent.tool("wait", bad.clone());
        assert_eq!(result["isError"], true, "{bad}: {result}");
    }
}

#[test]
fn every_schema_field_is_understood() {
    let mut agent = Agent::new();
    let tools = agent.ask("tools/list", json!({}))["result"]["tools"].clone();
    let names: Vec<_> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["wait", "watch", "history", "cancel"]);
    let mut fields: Vec<_> =
        tools[1]["inputSchema"]["properties"].as_object().unwrap().keys().cloned().collect();
    fields.sort();
    let full = json!({"name": "n", "log": "l", "match": "m", "fail": "f", "quiet": "1s", "from": "now", "pid": 1,
        "process": "p", "port": 1, "port_state": "closed", "file": "f", "file_state": "gone", "window": "w",
        "window_state": "closed", "timeout": 3});
    let mut known: Vec<_> = full.as_object().unwrap().keys().cloned().collect();
    known.sort();
    assert_eq!(fields, known);
    serde_json::from_value::<cuebell::cue::Cue>(full).unwrap();
    let size = tools.to_string().len();
    assert!(size < 7000, "the tool list costs every agent memory: {size} characters");
}

#[test]
fn wait_watch_history() {
    let mut agent = Agent::new();
    let armed = agent.tool("watch", json!({"name": "build", "log": "b.log", "match": "done"}));
    assert_eq!(armed["isError"], false, "{armed}");
    assert!(armed["content"][0]["text"].as_str().unwrap().contains("does not exist yet"));
    let id = armed["structuredContent"]["id"].as_str().unwrap().to_owned();

    // Two waits at the same time, and other questions are answered in between
    agent.send(json!(1), "tools/call", json!({"name": "wait", "arguments": {"id": id}}));
    agent.send(
        json!(2),
        "tools/call",
        json!({"name": "wait", "arguments": {"log": "b.log", "match": "done"}}),
    );
    let history = agent.tool("history", json!({}));
    assert_eq!(history["structuredContent"]["waiting"][0]["id"], id.as_str());
    let begin = Instant::now();
    agent.write("b.log", "done in 3 s\n");
    let mut answers = [agent.next(), agent.next()];
    assert!(begin.elapsed() < Duration::from_secs(40), "{:?}", begin.elapsed());
    answers.sort_by_key(|a| a["id"].as_u64());
    for answer in &answers {
        assert_eq!(answer["result"]["structuredContent"]["kind"], "log.matched", "{answer}");
        assert!(answer["result"]["content"][0]["text"].as_str().unwrap().contains("done in 3 s"));
    }
    let history = agent.tool("history", json!({}));
    assert_eq!(history["structuredContent"]["events"][0]["id"], id.as_str());
    let last = history["structuredContent"]["last"].clone();
    let history = agent.tool("history", json!({"since": last}));
    assert_eq!(history["structuredContent"]["events"], json!([]));
    assert_eq!(agent.tool("cancel", json!({"id": id}))["isError"], true);
}

#[test]
fn a_cancelled_wait_is_silent() {
    let mut agent = Agent::new();
    agent.send(json!(5), "tools/call", json!({"name": "wait", "arguments": {"log": "x.log", "match": "x"}}));
    thread::sleep(Duration::from_millis(200));
    agent.raw(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":5}}"#);
    thread::sleep(Duration::from_millis(200));
    agent.write("x.log", "x\n");
    agent.silent(700);
}

#[test]
fn events() {
    let mut agent = Agent::new();
    let list = agent.ask("events/list", json!({}))["result"]["events"].clone();
    assert_eq!((list[0]["name"].as_str(), &list[0]["delivery"]), (Some("cue"), &json!(["push"])));
    assert_eq!(agent.ask("events/stream", json!({"name": "other"}))["error"]["code"], -32023);
    assert_eq!(agent.ask("events/stream", json!({"name": "cue", "arguments": {}}))["error"]["code"], -32602);
    assert_eq!(agent.ask("events/poll", json!({"name": "cue"}))["error"]["code"], -32026);

    let sub = |m: &Value| m["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"].clone();
    agent.send(
        json!(9),
        "events/stream",
        json!({"name": "cue", "arguments": {"log": "e.log", "match": "hit"}}),
    );
    let active = agent.next();
    assert_eq!((active["method"].as_str(), sub(&active)), (Some("notifications/events/active"), json!(9)));
    agent.write("e.log", "hit 1\nmiss\nhit 2\n");
    let mut ids = Vec::new();
    for line in ["hit 1", "hit 2"] {
        let event = agent.next();
        assert_eq!((event["method"].as_str(), sub(&event)), (Some("notifications/events/event"), json!(9)));
        assert_eq!(event["params"]["name"], "cue");
        assert_eq!(event["params"]["data"]["detail"]["line"], line);
        ids.push(event["params"]["eventId"].as_str().unwrap().to_owned());
    }
    assert_ne!(ids[0], ids[1]);
    agent.raw(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":9}}"#);
    thread::sleep(Duration::from_millis(200));
    agent.write("e.log", "hit 3, a longer line than everything before\n");
    agent.silent(700);

    // A process ends only once, so the stream ends by itself
    let mut child =
        Command::new(env!("CARGO_BIN_EXE_cuebell")).arg("--version").stdout(Stdio::null()).spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    drop(child);
    agent.send(json!("p"), "events/stream", json!({"name": "cue", "arguments": {"pid": pid}}));
    assert_eq!(agent.next()["method"], "notifications/events/active");
    assert_eq!(agent.next()["params"]["data"]["kind"], "process.ended");
    let end = agent.next();
    assert_eq!((&end["id"], &end["result"]["resultType"]), (&json!("p"), &json!("complete")));
}

/// Claude Code gives a long call an id of its own, and Claude then asks here for it.
#[test]
fn the_id_of_somebody_else() {
    let mut agent = Agent::new();
    let answer = agent.tool("wait", json!({"id": "k6ipmeu3h"}));
    assert_eq!(answer["isError"], true);
    assert!(answer["content"][0]["text"].as_str().unwrap().contains("do not start it again"), "{answer}");
}

#[test]
fn it_ends_with_the_agent() {
    let mut agent = Agent::new();
    agent.send(json!(1), "tools/call", json!({"name": "wait", "arguments": {"port": 1}}));
    thread::sleep(Duration::from_millis(200));
    agent.input.take();
    let begin = Instant::now();
    while agent.child.try_wait().unwrap().is_none() {
        assert!(begin.elapsed() < Duration::from_secs(40), "it is still running");
        thread::sleep(Duration::from_millis(50));
    }
}
