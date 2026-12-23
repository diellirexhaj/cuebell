use std::{path::PathBuf, process::ExitCode, time::Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use cuebell::{
    client,
    cue::{Cue, Span},
    event::Event,
    home, launch, mcp,
    service::{self, Reply, Request},
    watch,
};

/// Wakes your AI agent the moment something happens on the computer.
///
/// Exit codes: 0 it happened, 1 it happened but as a failure, 2 wrong use, 124 the time was up.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Wait here until one of the conditions comes true
    Wait {
        #[command(flatten)]
        cue: Cue,
        /// Print the event as JSON
        #[arg(long)]
        json: bool,
    },
    /// Start a program, wait until it is ready or ends, and leave it running
    Run(Run),
    /// Watch in the background and return at once
    Watch {
        #[command(flatten)]
        cue: Cue,
    },
    /// Show what the background watches saw, and which are waiting
    History {
        /// Only events after this number
        #[arg(long, default_value_t = 0)]
        since: u64,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Stop a background watch
    Cancel { id: String },
    /// Say whether the background service is running
    Status,
    /// Stop the background service
    Stop,
    /// Run the background service here. It starts by itself when it is needed
    Service,
    /// Talk to an AI agent over MCP
    Mcp,
}

#[derive(Args)]
struct Run {
    /// It is ready when a line of its output matches this regular expression
    #[arg(long, value_name = "REGEX")]
    ready: Option<String>,
    /// It is ready when a program listens on this local TCP port
    #[arg(long)]
    port: Option<u16>,
    /// It failed when a line of its output matches this regular expression
    #[arg(long, value_name = "REGEX")]
    fail: Option<String>,
    /// It failed when it prints nothing for this long, for example 90s
    #[arg(long, value_name = "TIME")]
    quiet: Option<Span>,
    /// Where its output goes [default: a new file in ~/.cuebell/logs]
    #[arg(long, value_name = "FILE")]
    log: Option<PathBuf>,
    /// Stop waiting after this long. The program goes on [default: 1h]
    #[arg(long, value_name = "TIME")]
    timeout: Option<Span>,
    /// The program and its arguments, after --
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build();
    let result = match runtime {
        Ok(runtime) => {
            let result = runtime.block_on(run(cli.command));
            // Reading standard input blocks a thread that would keep us alive
            runtime.shutdown_background();
            result
        }
        Err(error) => Err(error.into()),
    };
    result.unwrap_or_else(|error| {
        eprintln!("cuebell: {error:#}");
        ExitCode::from(2)
    })
}

async fn run(command: Command) -> Result<ExitCode> {
    match command {
        Command::Wait { cue, json } => {
            let cue = cue.prepare()?;
            for note in cue.warnings() {
                eprintln!("cuebell: {note}");
            }
            let event = watch::first(&cue).await?;
            print(&event, json)?;
            Ok(code(&event))
        }
        Command::Run(run) => start(run).await,
        Command::Watch { cue } => {
            let cue = cue.prepare()?;
            for note in cue.warnings() {
                eprintln!("cuebell: {note}");
            }
            let Reply::Armed(armed) = client::ask(&Request::Watch { cue: Box::new(cue) }).await? else {
                bail!("no answer")
            };
            println!("{}  waiting until {}", armed.id, armed.waits_for);
            Ok(ExitCode::SUCCESS)
        }
        Command::History { since, limit, json } => {
            let Reply::History { events, armed, last } =
                client::ask(&Request::History { since, limit }).await?
            else {
                bail!("no answer")
            };
            if json {
                println!("{}", serde_json::json!({"events": events, "waiting": armed, "last": last}));
            } else {
                println!("{}", mcp::overview(&events, &armed, last));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Cancel { id } => {
            client::ask(&Request::Cancel { id }).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Status => {
            match client::ask_running(&Request::Hello).await? {
                Some(Reply::Hello { version, pid }) => {
                    println!("version {version} is running, process {pid}")
                }
                _ => println!("it is not running. It starts by itself when it is needed"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Stop => {
            println!("{}", if client::stop().await? { "stopped" } else { "it was not running" });
            Ok(ExitCode::SUCCESS)
        }
        Command::Service => service::run().await.map(|()| ExitCode::SUCCESS),
        Command::Mcp => mcp::run().await.map(|()| ExitCode::SUCCESS),
    }
}

fn print(event: &Event, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(event)?);
    } else {
        println!("{}", event.full());
    }
    Ok(())
}

fn code(event: &Event) -> ExitCode {
    match event.kind.as_str() {
        "timeout" => ExitCode::from(124),
        _ if event.ok => ExitCode::SUCCESS,
        _ => ExitCode::from(1),
    }
}

async fn start(run: Run) -> Result<ExitCode> {
    let program = launch::find(&run.command[0])?;
    let log = match run.log {
        Some(log) => log,
        None => {
            let dir = home::dir()?.join("logs");
            std::fs::create_dir_all(&dir)?;
            remove_old(&dir);
            let name = program.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let time = cuebell::event::now().replace([':', '.'], "-");
            dir.join(format!("{name}-{time}.log"))
        }
    };
    let ready = run.ready.is_some() || run.port.is_some();
    let watches_log = run.ready.is_some() || run.fail.is_some() || run.quiet.is_some();
    let mut cue = Cue {
        log: watches_log.then(|| log.clone()),
        matches: run.ready,
        fail: run.fail,
        quiet: run.quiet,
        port: run.port,
        pid: Some(u32::MAX), // known after the start, but everything else has to be right before it
        timeout: run.timeout,
        ..Cue::default()
    }
    .prepare()?;
    if let Some(port) = cue.port
        && let Some(owner) = watch::listener(port).await
    {
        bail!("port {port} is in use already, by process {owner}. Nothing was started");
    }

    let begin = Instant::now();
    let mut command = std::process::Command::new(&program);
    command.args(&run.command[1..]);
    // Held until the end, so that the id cannot go to another process
    let mut child = launch::detached(&mut command, &log)?;
    cue.pid = Some(child.id());
    let event =
        if cfg!(windows) { watch::first(&cue).await? } else { first_or_exit(cue, &mut child).await? };

    let log = std::path::absolute(&log)?;
    let seconds = begin.elapsed().as_secs_f64();
    if event.kind != "process.ended" {
        println!("{}", event.full());
        let state = if event.ok { "ready" } else { "still running" };
        println!("{state} after {seconds:.1} s, process {}, output in {}", child.id(), log.display());
        return Ok(code(&event));
    }
    let exit = event.detail.get("exit_code").and_then(serde_json::Value::as_i64);
    let what = exit.map_or("ended".into(), |c| format!("ended with exit code {c}"));
    let early = if ready { " before it was ready" } else { "" };
    println!("{what}{early} after {seconds:.1} s, output in {}", log.display());
    if ready || exit != Some(0) {
        println!("last lines:\n{}", watch::last_lines(&log, 20, 500).join("\n"));
    }
    Ok(match exit {
        Some(0) if !ready => ExitCode::SUCCESS,
        Some(code) => ExitCode::from(u8::try_from(code).ok().filter(|c| *c != 0).unwrap_or(1)),
        None => ExitCode::from(u8::from(ready)),
    })
}

/// The logs in our own folder go after 30 days without a new line.
fn remove_old(dir: &std::path::Path) {
    let month = std::time::Duration::from_secs(30 * 24 * 3600);
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
        if entry.path().extension().is_some_and(|e| e == "log") && age.is_some_and(|a| a > month) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Unix tells the exit code only to the parent, and that is us.
async fn first_or_exit(mut cue: Cue, child: &mut std::process::Child) -> Result<Event> {
    cue.pid = None;
    let mut watch = watch::Watch::start(&cue)?;
    let exit = async {
        loop {
            match child.try_wait() {
                Ok(None) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                Ok(Some(status)) => break status.code(),
                Err(_) => break None,
            }
        }
    };
    tokio::pin!(exit);
    let code = tokio::select! {
        event = watch.next() => return event.context("the watch stopped by itself"),
        code = &mut exit => code,
    };
    if let Ok(Some(event)) = tokio::time::timeout(std::time::Duration::from_millis(600), watch.next()).await {
        return Ok(event);
    }
    let event = Event::new("process.ended", code == Some(0), "the program ended");
    Ok(match code {
        Some(code) => event.with("exit_code", code),
        None => event,
    })
}
