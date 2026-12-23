//! Processes that end.

use tokio::sync::mpsc::Sender;

use crate::event::Event;

pub async fn ended(pid: u32, tx: Sender<Event>) {
    let event = match Process::open(pid) {
        Ok(process) => {
            let already = process.has_ended();
            let code = process.wait().await;
            ending(&format!("process {pid}"), code).already(already)
        }
        Err(Missing) => Event::new(
            "process.ended",
            true,
            format!("no process with the id {pid} is running, its exit code is unknown"),
        )
        .already(true),
    };
    let _ = tx.send(event.with("pid", pid)).await;
}

pub async fn all_ended(name: String, tx: Sender<Event>) {
    let found: Vec<(u32, Process)> =
        pids(&name).into_iter().filter_map(|pid| Process::open(pid).ok().map(|p| (pid, p))).collect();
    if found.is_empty() {
        let text = format!("no {name} process is running");
        let _ = tx.send(Event::new("process.ended", true, text).already(true).with("process", name)).await;
        return;
    }
    let (mut worst, mut list) = (Some(0), Vec::new());
    for (pid, process) in found {
        let code = process.wait().await;
        list.push(pid);
        if worst == Some(0) {
            worst = code;
        }
    }
    let what = match list.len() {
        1 => format!("{name} (process {})", list[0]),
        n => format!("all {n} {name} processes"),
    };
    let _ = tx.send(ending(&what, worst).with("process", name).with("pids", list)).await;
}

fn ending(what: &str, code: Option<i32>) -> Event {
    match code {
        Some(code) => Event::new("process.ended", code == 0, format!("{what} ended with exit code {code}"))
            .with("exit_code", code),
        None => Event::new("process.ended", true, format!("{what} ended, the exit code is unknown")),
    }
}

struct Missing;

#[cfg(windows)]
use windows::{Process, pids};

#[cfg(windows)]
mod windows {
    use std::{ffi::c_void, ptr::null_mut, sync::Mutex};

    use tokio::sync::oneshot;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                GetExitCodeProcess, GetProcessId, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEINWAITTHREAD,
                WT_EXECUTEONLYONCE, WaitForSingleObject,
            },
        },
    };

    use super::Missing;

    /// An open handle. As long as it exists, Windows does not give the id to another process.
    pub struct Process(HANDLE);

    // SAFETY: a process handle may be used from any thread.
    unsafe impl Send for Process {}
    unsafe impl Sync for Process {}

    impl Process {
        pub fn open(pid: u32) -> Result<Self, Missing> {
            // SAFETY: plain calls, the handle is checked and closed in `drop`.
            unsafe {
                let handle = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                if handle.is_null() {
                    return Err(Missing);
                }
                let process = Self(handle);
                // Windows ignores the lowest two bits of an id, so 1235 would open 1232
                if GetProcessId(handle) == pid { Ok(process) } else { Err(Missing) }
            }
        }

        pub fn has_ended(&self) -> bool {
            // SAFETY: the handle is open.
            unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
        }

        /// Sleeps until Windows says that the process ended. No polling.
        pub async fn wait(&self) -> Option<i32> {
            let (tx, rx) = oneshot::channel();
            let Some(_registered) = Registered::new(self, tx) else {
                while !self.has_ended() {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                return self.code();
            };
            let _ = rx.await;
            self.code()
        }

        fn code(&self) -> Option<i32> {
            let mut code = 0;
            // SAFETY: the handle is open and `code` outlives the call.
            unsafe { (GetExitCodeProcess(self.0, &mut code) != 0).then_some(code as i32) }
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: opened in `open`, closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }

    type Signal = Mutex<Option<oneshot::Sender<()>>>;

    struct Registered {
        wait: HANDLE,
        signal: *mut Signal,
    }

    // SAFETY: both fields are used only in `drop`, after Windows promised not to call back any more.
    unsafe impl Send for Registered {}
    unsafe impl Sync for Registered {}

    impl Registered {
        fn new(process: &Process, tx: oneshot::Sender<()>) -> Option<Self> {
            let mut this = Self { wait: null_mut(), signal: Box::into_raw(Box::new(Mutex::new(Some(tx)))) };
            // SAFETY: `signal` stays valid until `drop` has unregistered the callback.
            let ok = unsafe {
                RegisterWaitForSingleObject(
                    &mut this.wait,
                    process.0,
                    Some(ended),
                    this.signal.cast(),
                    INFINITE,
                    WT_EXECUTEONLYONCE | WT_EXECUTEINWAITTHREAD,
                )
            };
            (ok != 0).then_some(this)
        }
    }

    impl Drop for Registered {
        fn drop(&mut self) {
            // SAFETY: with INVALID_HANDLE_VALUE the call returns only after a running callback is done,
            // so nobody uses `signal` after it.
            unsafe {
                if !self.wait.is_null() {
                    UnregisterWaitEx(self.wait, INVALID_HANDLE_VALUE);
                }
                drop(Box::from_raw(self.signal));
            }
        }
    }

    unsafe extern "system" fn ended(signal: *mut c_void, _timed_out: u8) {
        // SAFETY: points to the `Signal` of a `Registered` that still exists.
        let signal = unsafe { &*signal.cast::<Signal>() };
        if let Some(tx) = signal.lock().ok().and_then(|mut s| s.take()) {
            let _ = tx.send(());
        }
    }

    /// `node` and `node.exe` are the same.
    pub fn pids(name: &str) -> Vec<u32> {
        let wanted = name.to_lowercase();
        let wanted = wanted.strip_suffix(".exe").unwrap_or(&wanted);
        let mut found = Vec::new();
        // SAFETY: the entry has its size set as the function asks, and the snapshot is closed at the end.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return found;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                let end = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase();
                if exe.strip_suffix(".exe").unwrap_or(&exe) == wanted
                    && entry.th32ProcessID != std::process::id()
                {
                    found.push(entry.th32ProcessID);
                }
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        found
    }
}

#[cfg(unix)]
use unix::{Process, pids};

#[cfg(unix)]
mod unix {
    use std::time::Duration;

    use super::Missing;

    /// Unix tells the exit code only to the parent, so it stays unknown here.
    pub struct Process {
        pid: i32,
        #[cfg(target_os = "linux")]
        fd: Option<std::os::fd::OwnedFd>,
    }

    impl Process {
        pub fn open(pid: u32) -> Result<Self, Missing> {
            let pid = i32::try_from(pid).map_err(|_| Missing)?;
            let process = Self {
                pid,
                #[cfg(target_os = "linux")]
                fd: {
                    use std::os::fd::{FromRawFd, OwnedFd};
                    // SAFETY: a new descriptor that nobody else owns, or -1.
                    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
                    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
                },
            };
            if process.has_ended() { Err(Missing) } else { Ok(process) }
        }

        pub fn has_ended(&self) -> bool {
            // SAFETY: signal 0 only asks whether the process exists.
            unsafe {
                libc::kill(self.pid, 0) != 0
                    && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            }
        }

        pub async fn wait(&self) -> Option<i32> {
            #[cfg(target_os = "linux")]
            if let Some(fd) = self.fd.as_ref().and_then(|fd| fd.try_clone().ok())
                // SAFETY: an OwnedFd stays open and the same until it is dropped, together with the AsyncFd
                && let Ok(fd) = unsafe {
                    tokio::io::unix::AsyncFd::register_with_interest(fd, tokio::io::Interest::READABLE)
                }
                && fd.readable().await.is_ok()
            {
                return None;
            }
            while !self.has_ended() {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            None
        }
    }

    #[cfg(target_os = "linux")]
    pub fn pids(name: &str) -> Vec<u32> {
        let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
        entries
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .filter(|pid| *pid != std::process::id() && is_named(*pid, name).unwrap_or(false))
            .collect()
    }

    /// `None` when the process is gone or not ours to look at.
    #[cfg(target_os = "linux")]
    fn is_named(pid: u32, name: &str) -> Option<bool> {
        let read = |what: &str| std::fs::read(format!("/proc/{pid}/{what}")).ok();
        // `1234 (name) S ...`, and the name can contain brackets as well
        let stat = read("stat")?;
        let start = stat.iter().position(|b| *b == b'(')? + 1;
        let end = stat.iter().rposition(|b| *b == b')')?;
        let short = stat.get(start..end)?;
        if matches!(stat.get(end + 2), Some(b'Z' | b'X')) {
            return Some(false); // ended, its parent only has not asked yet
        }
        if short == name.as_bytes() {
            return Some(true);
        }
        // Programs can rename themselves, Node.js does
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
        if exe.is_some_and(|e| e.file_name().is_some_and(|f| f == name)) {
            return Some(true);
        }
        // Linux cuts the name after 15 bytes. A script has its full name behind the one of its interpreter
        let is_name = |arg: &[u8]| arg.rsplit(|b| *b == b'/').next() == Some(name.as_bytes());
        Some(
            short.len() == 15
                && name.as_bytes().starts_with(short)
                && read("cmdline")?.split(|b| *b == 0).take(2).any(is_name),
        )
    }

    #[cfg(not(target_os = "linux"))]
    pub fn pids(name: &str) -> Vec<u32> {
        let Ok(out) = std::process::Command::new("ps").args(["-axo", "pid=,comm="]).output() else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().split_once(' '))
            .filter(|(_, path)| path.trim().rsplit('/').next() == Some(name))
            .filter_map(|(pid, _)| pid.parse().ok())
            .filter(|pid| *pid != std::process::id())
            .collect()
    }
}
