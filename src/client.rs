//! Talks to the service, and starts it when it does not run.

use std::{
    fs::{File, TryLockError},
    path::PathBuf,
    process::{Child, Command},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::{
    home, launch,
    service::{Reply, Request},
    watch::last_lines,
};

/// A computer under full load needs many seconds to start even a small program.
const START_LIMIT: Duration = Duration::from_secs(60);

/// Sends a request. Starts the service first if needed.
pub async fn ask(request: &Request) -> Result<Reply> {
    let begin = Instant::now();
    let mut start: Option<Start> = None;
    while begin.elapsed() < START_LIMIT {
        if let Some(stream) = connect().await? {
            if let Some(start) = &mut start {
                start.lock = None;
            }
            // No answer means that the service was just ending. It did not keep the request, so ask the next one
            if let Some(reply) = talk(stream, request).await? {
                return Ok(reply);
            }
        } else if let Some(running) = &mut start {
            // A new service gives up while the old one is still leaving, then it takes another one
            if running.is_over()? {
                start = None;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        } else {
            start = Start::begin()?;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("the background service did not start. Try \"cuebell service\" to see why")
}

/// The service while it starts. The lock keeps twenty waiting agents from starting twenty services.
struct Start {
    child: Child,
    log: PathBuf,
    lock: Option<File>,
}

impl Start {
    /// `None` when somebody else is starting it already.
    fn begin() -> Result<Option<Self>> {
        let dir = home::dir()?;
        let lock = File::create(dir.join("start.lock")).context("cannot write to the folder of cuebell")?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => return Err(e).context("cannot lock start.lock"),
        }
        let log = dir.join("service.log");
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("service").current_dir(dir);
        let child = launch::detached(&mut command, &log).context("cannot start the background service")?;
        Ok(Some(Self { child, log, lock: Some(lock) }))
    }

    fn is_over(&mut self) -> Result<bool> {
        match self.child.try_wait()? {
            None => Ok(false),
            Some(status) if status.success() => Ok(true),
            Some(status) => {
                let why = last_lines(&self.log, 3, 500).join("\n");
                bail!("the background service did not start ({status})\n{why}")
            }
        }
    }
}

/// Unix keeps an ended child until its parent asks for it, and an MCP server lives long.
#[cfg(unix)]
impl Drop for Start {
    fn drop(&mut self) {
        let id = self.child.id() as libc::pid_t;
        // SAFETY: it is our own child, and nobody else waits for it.
        std::thread::spawn(move || unsafe { libc::waitpid(id, std::ptr::null_mut(), 0) });
    }
}

/// Ends the service, and returns when it is gone. False when it was not running.
pub async fn stop() -> Result<bool> {
    let Some(stream) = connect().await? else { return Ok(false) };
    talk(stream, &Request::Stop).await?;
    for _ in 0..200 {
        if connect().await?.is_none() {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    bail!("the background service does not stop")
}

/// Sends a request only if the service runs already.
pub async fn ask_running(request: &Request) -> Result<Option<Reply>> {
    match connect().await? {
        Some(stream) => talk(stream, request).await,
        None => Ok(None),
    }
}

/// `None` when the service ended without an answer.
async fn talk(stream: impl AsyncRead + AsyncWrite, request: &Request) -> Result<Option<Reply>> {
    let (read, mut write) = tokio::io::split(stream);
    let request = serde_json::to_string(request)? + "\n";
    let mut line = String::new();
    let sent = async {
        write.write_all(request.as_bytes()).await?;
        write.flush().await?;
        BufReader::new(read).read_line(&mut line).await
    };
    if sent.await.is_err() || !line.ends_with('\n') {
        return Ok(None);
    }
    match serde_json::from_str(&line)
        .context("the background service has another version, run \"cuebell stop\"")?
    {
        Reply::Error { message } => bail!(message),
        reply => Ok(Some(reply)),
    }
}

#[cfg(windows)]
async fn connect() -> Result<Option<tokio::net::windows::named_pipe::NamedPipeClient>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};
    let address = home::address()?;
    // Busy means that the service is there and greets somebody else right now
    for _ in 0..2000 {
        match ClientOptions::new().open(&address) {
            Ok(pipe) => return Ok(Some(pipe)),
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => return Ok(None),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => return Err(e).context("cannot reach the background service"),
        }
    }
    bail!("the background service is busy")
}

#[cfg(unix)]
async fn connect() -> Result<Option<tokio::net::UnixStream>> {
    Ok(tokio::net::UnixStream::connect(home::address()?).await.ok())
}
