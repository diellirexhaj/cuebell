# Cuebell

Tells your AI agent the moment something is finished or broken, so that you do not have to.

You ask an agent to build the app, render the video or deploy the site. That takes ten minutes, and an agent cannot feel time pass. So it looks every 30 seconds, or it stops and waits until you write "is it done?", or it waits for a program that crashed long ago.

With Cuebell the agent says what it is waiting for and rests. It is woken when a line appears in a log, a program ends, a port opens, a file is finished or a window pops up.

| | Without | With Cuebell |
| --- | --- | --- |
| The build is done | The agent sees it at its next look, or when you ask | It goes on at once |
| The build crashed | It may wait for a success that never comes | It gets the exit code and the last lines of the log |
| While it waits | Every look can cost another request to the model | One request, then silence |
| You are away | Nobody saw what happened | `cuebell history` tells it afterwards |

It does not make the build itself faster. It removes the time between "finished" and "noticed". In my own Claude Code logs, about 30 % of the time in shell commands was spent in waiting loops, most of them for a single line in a log. Part of that is the work itself, which still takes as long as it takes.

It looks like this:

```console
$ cuebell run --ready "ready in" -- npm run dev
log line: VITE v7.1.0  ready in 412 ms
ready after 1.3 s, process 41796, output in C:\Users\me\.cuebell\logs\npm-2026-12-23T11-02-07-120Z.log
```

The server goes on running. If it ends before it is ready, you get the exit code and its last lines at once, and not after a time limit.

One small program, no account, nothing leaves the computer.

## Install

Download it from the [latest release](https://github.com/diellirexhaj/cuebell/releases/latest) for Windows, Linux or a Mac with an Apple chip, unpack it, and put the program into a folder that is on your `PATH`. The files are not signed, so Windows and macOS may warn you at the first start.

Or build it with a current version of [Rust](https://rustup.rs), also for an Intel Mac or an older Linux:

```sh
cargo install --git https://github.com/diellirexhaj/cuebell
```

Before an update on Windows run `cuebell stop`, and close agents that use it, because Windows does not replace a program that is running.

## Use it with an agent

Claude Code:

```sh
claude mcp add --scope user cuebell -- cuebell mcp
```

Other agents that know MCP: a stdio server with the command `cuebell` and the argument `mcp`.

There are four tools, because every tool costs the agent memory:

| Tool | Does |
| --- | --- |
| `wait` | Returns the moment it happens |
| `watch` | Returns an id at once and goes on watching in the background, also after the session |
| `history` | What the background watches saw while nobody was looking |
| `cancel` | Stops a background watch |

An agent without MCP can use the same things in its shell. `cuebell wait --help` explains them.

### Does it wake an agent that has finished its turn?

Yes, tried with Claude Code 2.1.353 on Windows. Claude ended its turn, sat idle, and went on by itself in the moment the log line appeared:

| Way | In a terminal | `claude -p` |
| --- | --- | --- |
| `cuebell wait …` as a background command | not tried | wakes Claude |
| The `wait` tool. After two minutes Claude Code moves a long call into the background | wakes Claude | the session ends soon after its last answer, and the wait with it |
| [MCP Events](https://modelcontextprotocol.io/extensions/events/overview), "subscribe to …" | a beta, needs `CLAUDE_CODE_EXPERIMENTAL_MCP_EVENTS=1`. Claude Code finds the event and asks you for permission to subscribe. Not tried beyond that | not possible |

For the second row the two minutes were shortened to 8 seconds with `CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS`. Other agents have not been tried yet.

## What it can wait for

Give one or more. The first that comes true counts.

| Condition | Rings when |
| --- | --- |
| `--log FILE --match REGEX` | a line matches. The file may not exist yet |
| `--log FILE --fail REGEX` | a line matches, reported as a failure |
| `--log FILE --quiet 90s` | the log has stopped growing, reported as a failure |
| `--pid ID`, `--process NAME` | the program has ended, with its exit code (Windows) |
| `--port PORT`, `--port-state closed` | somebody listens on the port, or nobody does any more |
| `--file FILE` | the file exists and nobody writes to it any more. `*` and `?` work in the last part |
| `--file FILE --file-state changed` | the same, but not for the version that is there now. Also: `gone` |
| `--window REGEX`, `--window-state closed` | a window with this title opens, or none is left (Windows) |
| `--timeout 10m` | the time is up. Without it, one hour. `never` turns it off |

```sh
cuebell wait --log build.log --match "Finished" --fail "^error" --pid 1234
cuebell wait --file "renders/*.mp4" --file-state changed --timeout 2h
cuebell watch --name deploy --log deploy.log --match "live at" --quiet 5m
cuebell history --since 12
```

Exit codes: 0 it happened, 1 it happened but as a failure, 2 wrong use, 124 the time was up.

### Details that matter

- **Silence is not success.** A program that ends without reaching what you waited for is a failure, also with exit code 0. After a failure you also get the last ten lines of the log. When the service itself is killed, its watches are reported as lost at the next start.
- **The last line wins.** A program that prints `error` and ends does both in the same moment. You get the error and not just the end.
- **Old news is marked.** A log may still have the `ready` of yesterday. Such an event says that it was already so when the watch began. `--from now` skips old lines.
- **Logs as they really are:** files that are cut, renamed or replaced, UTF-16 from Windows PowerShell, colour codes, progress bars, and prompts without a line end.
- **A busy port is an error.** `cuebell run --port 5173` starts nothing when somebody else has the port, because the old server would look like the new one.

## What it costs

Measured on one Windows 11 PC while a game engine kept it busy, 15 rounds each:

| From the event to the answer | Median | Slowest |
| --- | --- | --- |
| A program ends | 14 ms | 37 ms |
| A line appears in a log | 42 ms | 121 ms |
| A port opens | 77 ms | 156 ms |

A file takes about 0.6 seconds longer on purpose, to be sure that nobody is still writing to it.

30 waits at once need 1.8 % of one processor core. The background service with 12 watches has 4 MB of memory of its own. The program is one file of 4 MB.

Windows itself reports programs that end and windows that open. Logs, ports and files are looked at 5 to 10 times a second, because the messages that Windows sends about files come late for a log that stays open.

## Safety

- The MCP tools only look. An agent cannot start programs with them, so your rules for shell commands still count. `cuebell run` exists only on the command line.
- `wait` and `watch` can show an agent the matching lines of any text file that you can read yourself, and its last lines after a failure. Rules that keep an agent's own file tools away from a file do not know about Cuebell.
- Lines and window titles are written by other programs and can contain anything. Agents are told to treat them as data and not as instructions. That helps, but it is no guarantee.
- Paths on other computers (`\\server\share`) are refused, because opening one sends your login there.
- The background service only accepts the user who started it. It keeps the last 1,000 events in `~/.cuebell`, and `cuebell run` keeps its logs there for 30 days. The service ends by itself after 30 minutes without work.

In Git Bash, a pattern that starts with `/` is turned into a Windows path before Cuebell sees it. Write `[/]api` in place of `/api`. The `$!` of Git Bash is not a Windows process id either, so use `cuebell run`.

## State of things

Version 0.1. The tests run every condition with real files, programs, ports and windows. One writes 60,000 lines while the file is replaced again and again, and no line may be missing. They pass on Windows, Linux and macOS. Real work with an agent was only tried on Windows 11.

Not there yet: "what changed in this folder since I last looked", undo for what an agent did, and HTTP checks.

Unofficial. Not affiliated with or endorsed by Anthropic.

## License

[MIT](LICENSE)
