//! The background service. It keeps watches alive when the agent that asked for them is gone, and
//! remembers what happened, so that the next one can ask.

use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::watch,
    task::JoinHandle,
};

use crate::{
    cue::Cue,
    event::{Event, now},
    home,
    watch::Watch,
};

/// Without watches and visitors for this long, the service ends. It starts again when it is needed.
const IDLE: Duration = Duration::from_secs(30 * 60);
const REMEMBERED: usize = 1000;
const MAX_WATCHES: usize = 200;
const MAX_REQUEST: u64 = 256 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
pub enum Request {
    Hello,
    Watch {
        cue: Box<Cue>,
    },
    /// Answers when the watch rings
    Wait {
        id: String,
    },
    Cancel {
        id: String,
    },
    History {
        since: u64,
        limit: usize,
    },
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "is", rename_all = "lowercase")]
pub enum Reply {
    Hello { version: String, pid: u32 },
    Armed(Armed),
    Rang(Record),
    History { events: Vec<Record>, armed: Vec<Armed>, last: u64 },
    Done,
    Error { message: String },
}

/// A watch that has not rung yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Armed {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub waits_for: String,
    pub since: String,
}

/// An event with its place in the history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub seq: u64,
    pub id: String,
    #[serde(flatten)]
    pub event: Event,
}

struct Running {
    armed: Armed,
    task: JoinHandle<()>,
    rang: watch::Receiver<Option<Record>>,
}

struct Service {
    dir: PathBuf,
    state: Mutex<State>,
    stop: watch::Sender<bool>,
}

struct State {
    running: BTreeMap<String, Running>,
    history: VecDeque<Record>,
    last: u64,
    last_id: u64,
    visitors: usize,
    used: Instant,
}

/// Runs until somebody stops it or nobody needs it. Returns at once when a service runs already.
pub async fn run() -> Result<()> {
    let dir = home::dir()?;
    let Some(mut listener) = Listener::new().await? else { return Ok(()) };
    let (stop, mut stopped) = watch::channel(false);
    let service = Arc::new(Service { state: Mutex::new(State::load(&dir)), dir, stop });
    service.report_lost()?;

    let mut tick = tokio::time::interval(Duration::from_secs(30));
    loop {
        tokio::select! {
            stream = listener.accept() => {
                let service = service.clone();
                match stream {
                    Ok(stream) => { tokio::spawn(service.visit(stream)); }
                    Err(error) => {
                        eprintln!("cuebell: {error:#}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            _ = tick.tick() => {
                let state = service.state();
                if state.running.is_empty() && state.visitors == 0 && state.used.elapsed() > IDLE {
                    return Ok(());
                }
            }
            _ = stopped.changed() => {
                // From now on nobody can reach this service, and a new one may start
                drop(listener);
                service.end_all("the service was stopped")?;
                // Leave the answers a moment to get out
                tokio::time::sleep(Duration::from_millis(200)).await;
                return Ok(());
            }
        }
    }
}

impl State {
    fn load(dir: &std::path::Path) -> Self {
        let path = dir.join("events.jsonl");
        let text = fs::read_to_string(&path).unwrap_or_default();
        // A line that was cut off by a crash is skipped
        let mut history: VecDeque<Record> =
            text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let last = history.back().map_or(0, |r| r.seq);
        if history.len() > REMEMBERED || !(text.is_empty() || text.ends_with('\n')) {
            history.drain(..history.len().saturating_sub(REMEMBERED));
            let kept: String =
                history.iter().filter_map(|r| Some(serde_json::to_string(r).ok()? + "\n")).collect();
            let new = dir.join("events.new");
            if fs::write(&new, kept).is_ok() {
                let _ = fs::rename(new, path);
            }
        }
        Self { running: BTreeMap::new(), history, last, last_id: 0, visitors: 0, used: Instant::now() }
    }

    fn list(&self) -> Vec<Armed> {
        self.running.values().map(|r| r.armed.clone()).collect()
    }
}

impl Service {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn visit(self: Arc<Self>, stream: impl AsyncRead + AsyncWrite + Unpin) {
        self.state().visitors += 1;
        let result = self.serve(stream).await;
        let mut state = self.state();
        state.visitors -= 1;
        state.used = Instant::now();
        if let Err(error) = result {
            eprintln!("cuebell: {error:#}");
        }
    }

    /// One request and one answer per connection.
    async fn serve(self: &Arc<Self>, stream: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
        let (read, mut write) = tokio::io::split(stream);
        let mut read = BufReader::new(read);
        let mut line = String::new();
        (&mut read).take(MAX_REQUEST).read_line(&mut line).await?;
        if line.is_empty() {
            return Ok(());
        }
        let answer = async {
            let request =
                serde_json::from_str(&line).context("the service does not understand this request")?;
            self.answer(request).await
        };
        let mut byte = [0];
        let reply = tokio::select! {
            reply = answer => reply.unwrap_or_else(|e| Reply::Error { message: format!("{e:#}") }),
            // The visitor went away while it was waiting
            _ = read.read(&mut byte) => return Ok(()),
        };
        write.write_all((serde_json::to_string(&reply)? + "\n").as_bytes()).await?;
        write.flush().await?;
        // A Windows pipe throws away unread data when it is closed, so let the visitor close it
        let _ = tokio::time::timeout(Duration::from_secs(5), read.read(&mut byte)).await;
        Ok(())
    }

    async fn answer(self: &Arc<Self>, request: Request) -> Result<Reply> {
        Ok(match request {
            Request::Hello => {
                Reply::Hello { version: env!("CARGO_PKG_VERSION").into(), pid: std::process::id() }
            }
            Request::Watch { cue } => Reply::Armed(self.arm(cue.prepare()?)?),
            Request::Wait { id } => {
                let rang = self.state().running.get(&id).map(|r| r.rang.clone());
                match rang {
                    Some(mut rang) => match rang.wait_for(Option::is_some).await {
                        Ok(record) => Reply::Rang(record.clone().context("the watch is gone")?),
                        Err(_) => bail!("the watch {id} was cancelled"),
                    },
                    None => {
                        let state = self.state();
                        let record = state.history.iter().rev().find(|r| r.id == id);
                        Reply::Rang(record.cloned().with_context(|| format!(
                            "there is no watch {id}. Ids come from the watch tool. If your own program gave you this id \
                             when it moved a wait to the background, then that wait is still running: do not start it \
                             again, its result comes to you by itself"
                        ))?)
                    }
                }
            }
            Request::Cancel { id } => {
                let mut state = self.state();
                let running =
                    state.running.remove(&id).with_context(|| format!("no watch {id} is waiting"))?;
                running.task.abort();
                self.save_armed(&state)?;
                Reply::Done
            }
            Request::History { since, limit } => {
                let state = self.state();
                let new: Vec<_> = state.history.iter().filter(|r| r.seq > since).cloned().collect();
                let events = new[new.len().saturating_sub(limit)..].to_vec();
                Reply::History { events, armed: state.list(), last: state.last }
            }
            Request::Stop => {
                self.stop.send_replace(true);
                Reply::Done
            }
        })
    }

    fn arm(self: &Arc<Self>, cue: Cue) -> Result<Armed> {
        let mut state = self.state();
        if state.running.len() >= MAX_WATCHES {
            bail!("{MAX_WATCHES} watches are waiting already, cancel some first");
        }
        let id = state.new_id();
        let armed = Armed { id: id.clone(), name: cue.name.clone(), waits_for: cue.describe(), since: now() };
        let mut watch = Watch::start(&cue)?;
        let (tell, rang) = watch::channel(None);
        let service = self.clone();
        let task = tokio::spawn(async move {
            let event = watch
                .next()
                .await
                .unwrap_or_else(|| Event::new("watch.lost", false, "the watch stopped by itself"));
            let mut state = service.state();
            // Cancelled in the same moment
            if state.running.remove(&id).is_none() {
                return;
            }
            let record = service.remember(&mut state, id, event);
            if let Err(error) = service.save_armed(&state) {
                eprintln!("cuebell: {error:#}");
            }
            tell.send_replace(Some(record));
        });
        state.running.insert(armed.id.clone(), Running { armed: armed.clone(), task, rang });
        self.save_armed(&state)?;
        Ok(armed)
    }

    fn remember(&self, state: &mut State, id: String, event: Event) -> Record {
        state.last += 1;
        let record = Record { seq: state.last, id, event };
        state.history.push_back(record.clone());
        if state.history.len() > REMEMBERED {
            state.history.pop_front();
        }
        let write = || -> Result<()> {
            let mut file =
                OpenOptions::new().create(true).append(true).open(self.dir.join("events.jsonl"))?;
            Ok(file.write_all((serde_json::to_string(&record)? + "\n").as_bytes())?)
        };
        if let Err(error) = write() {
            eprintln!("cuebell: cannot save the event: {error:#}");
        }
        record
    }

    /// The list of waiting watches is on disk too, so that a crash does not make them vanish in silence.
    fn save_armed(&self, state: &State) -> Result<()> {
        let new = self.dir.join("armed.new");
        fs::write(&new, serde_json::to_string(&state.list())?)?;
        fs::rename(new, self.dir.join("armed.json")).context("cannot save the list of watches")
    }

    fn report_lost(&self) -> Result<()> {
        let text = fs::read_to_string(self.dir.join("armed.json")).unwrap_or_default();
        let lost: Vec<Armed> = serde_json::from_str(&text).unwrap_or_default();
        let mut state = self.state();
        for armed in lost {
            let mut event = Event::new(
                "watch.lost",
                false,
                format!(
                    "the service ended while it was waiting for: {}. Start this watch again",
                    armed.waits_for
                ),
            );
            event.name = armed.name;
            self.remember(&mut state, armed.id, event);
        }
        self.save_armed(&state)
    }

    fn end_all(&self, why: &str) -> Result<()> {
        let mut state = self.state();
        for (id, running) in std::mem::take(&mut state.running) {
            running.task.abort();
            let mut event = Event::new(
                "watch.lost",
                false,
                format!("{why} while waiting for: {}", running.armed.waits_for),
            );
            event.name = running.armed.name;
            self.remember(&mut state, id, event);
        }
        self.save_armed(&state)
    }
}

impl State {
    /// Short, and different from every earlier one, also after a restart.
    fn new_id(&mut self) -> String {
        let millis = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        self.last_id = millis.max(self.last_id + 1);
        let mut rest = self.last_id;
        let mut id = Vec::new();
        while rest > 0 {
            id.push(char::from_digit((rest % 36) as u32, 36).unwrap_or('0'));
            rest /= 36;
        }
        id.iter().rev().collect()
    }
}

#[cfg(windows)]
use pipe::Listener;

#[cfg(windows)]
mod pipe {
    use std::{ffi::c_void, ptr::null_mut};

    use anyhow::{Result, bail};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, LocalFree},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    use crate::home;

    pub struct Listener {
        next: NamedPipeServer,
    }

    impl Listener {
        /// `None` when another service has the address already.
        pub async fn new() -> Result<Option<Self>> {
            match create(true) {
                Ok(next) => Ok(Some(Self { next })),
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => Ok(None),
                Err(e) => bail!("cannot open the service address: {e}"),
            }
        }

        pub async fn accept(&mut self) -> Result<NamedPipeServer> {
            self.next.connect().await?;
            Ok(std::mem::replace(&mut self.next, create(false)?))
        }
    }

    /// Only this user may connect. The Windows default would let every user on the computer read.
    fn create(first: bool) -> std::io::Result<NamedPipeServer> {
        let address = home::address().map_err(std::io::Error::other)?;
        let rules: Vec<u16> = format!("D:P(A;;GA;;;{})\0", user()?).encode_utf16().collect();
        // SAFETY: the descriptor is checked before use and freed after the pipe exists.
        unsafe {
            let mut descriptor = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                rules.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let mut attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let pipe = ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(address, (&raw mut attributes).cast::<c_void>());
            LocalFree(descriptor);
            pipe
        }
    }

    /// The id of the user in text form, `S-1-5-21-…`.
    fn user() -> std::io::Result<String> {
        // SAFETY: every result is checked, the buffer is aligned and as long as said.
        unsafe {
            let mut token = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut buffer = [0_u64; 32];
            let mut length = 0;
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                &mut length,
            );
            CloseHandle(token);
            let mut text = null_mut();
            if ok == 0
                || ConvertSidToStringSidW((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let length = (0..).take_while(|i| *text.add(*i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            Ok(sid)
        }
    }
}

#[cfg(unix)]
struct Listener(tokio::net::UnixListener);

#[cfg(unix)]
impl Listener {
    async fn new() -> Result<Option<Self>> {
        let address = home::address()?;
        if tokio::net::UnixStream::connect(&address).await.is_ok() {
            return Ok(None);
        }
        let _ = fs::remove_file(&address);
        Ok(Some(Self(tokio::net::UnixListener::bind(&address).context("cannot open the service address")?)))
    }

    async fn accept(&mut self) -> Result<tokio::net::UnixStream> {
        Ok(self.0.accept().await?.0)
    }
}
