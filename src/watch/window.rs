//! Windows that open or close. Windows tells about every change, so nothing is polled.

use std::{cell::RefCell, collections::HashMap, ptr::null_mut, thread};

use regex::Regex;
use tokio::sync::{mpsc, oneshot};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM},
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    System::Threading::GetCurrentThreadId,
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{
            EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED, EnumWindows, GA_ROOT, GetAncestor, GetMessageW,
            GetWindowThreadProcessId, InternalGetWindowText, IsWindowVisible, MSG, OBJID_WINDOW, PM_NOREMOVE,
            PeekMessageW, PostThreadMessageW, WINEVENT_OUTOFCONTEXT, WM_QUIT,
        },
    },
};

use crate::{cue::WindowState, event::Event};

struct Seen {
    window: usize,
    /// `None` when it is gone or hidden
    title: Option<String>,
    pid: u32,
}

pub async fn state(title: Regex, wanted: WindowState, tx: mpsc::Sender<Event>) {
    let (sender, mut changes) = mpsc::unbounded_channel();
    let (ready_tx, ready) = oneshot::channel();
    thread::spawn(move || listen(sender, ready_tx));
    let Ok(Some(_hook)) = ready.await else {
        let text = "Windows did not allow watching windows";
        let _ = tx.send(Event::new("watch.lost", false, text)).await;
        return;
    };

    // The hook runs already, so a window that opens right now shows up in one of the two
    let mut open: HashMap<usize, String> = HashMap::new();
    for seen in all() {
        if let Some(name) = seen.title.filter(|t| title.is_match(t)) {
            if wanted == WindowState::Open && !send(&tx, opened(&name, seen.pid).already(true)).await {
                return;
            }
            open.insert(seen.window, name);
        }
    }
    if wanted == WindowState::Closed
        && open.is_empty()
        && !send(&tx, closed(&title, None).already(true)).await
    {
        return;
    }

    while let Some(seen) = changes.recv().await {
        match seen.title.filter(|t| title.is_match(t)) {
            Some(name) => {
                let new = !open.contains_key(&seen.window);
                if new && wanted == WindowState::Open && !send(&tx, opened(&name, seen.pid)).await {
                    return;
                }
                open.insert(seen.window, name);
            }
            None => {
                let last = open.remove(&seen.window);
                if last.is_some()
                    && open.is_empty()
                    && wanted == WindowState::Closed
                    && !send(&tx, closed(&title, last)).await
                {
                    return;
                }
            }
        }
    }
}

async fn send(tx: &mpsc::Sender<Event>, event: Event) -> bool {
    tx.send(event).await.is_ok()
}

fn opened(title: &str, pid: u32) -> Event {
    let title: String = title.chars().take(300).collect();
    Event::new("window.open", true, format!("window opened: {title}")).with("title", title).with("pid", pid)
}

fn closed(pattern: &Regex, last: Option<String>) -> Event {
    let text = match &last {
        Some(title) => format!("window closed: {title}"),
        None => format!("no window titled /{pattern}/ is open"),
    };
    Event::new("window.closed", true, text).with("title", last)
}

/// Ends the listening thread when the watch ends.
struct Hook(u32);

impl Drop for Hook {
    fn drop(&mut self) {
        // SAFETY: only posts a message. The thread made its message queue before it told its id.
        unsafe { PostThreadMessageW(self.0, WM_QUIT, 0, 0) };
    }
}

thread_local! {
    static CHANGES: RefCell<Option<mpsc::UnboundedSender<Seen>>> = const { RefCell::new(None) };
}

fn listen(sender: mpsc::UnboundedSender<Seen>, ready: oneshot::Sender<Option<Hook>>) {
    CHANGES.set(Some(sender));
    // SAFETY: the callback lives as long as the program, and runs on this thread inside GetMessageW.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
        let hook =
            |from, to| SetWinEventHook(from, to, null_mut(), Some(changed), 0, 0, WINEVENT_OUTOFCONTEXT);
        let hooks = [
            hook(EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            hook(EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_NAMECHANGE),
            hook(EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];
        let ok = hooks.iter().all(|h| !h.is_null());
        // When nobody waits for the answer any more, the hook inside it is dropped and ends the loop below
        let _ = ready.send(ok.then(|| Hook(GetCurrentThreadId())));
        while ok && GetMessageW(&mut message, null_mut(), 0, 0) > 0 {}
        for hook in hooks.into_iter().filter(|h| !h.is_null()) {
            UnhookWinEvent(hook);
        }
    }
}

const _: () = assert!(EVENT_OBJECT_DESTROY < EVENT_OBJECT_SHOW && EVENT_OBJECT_SHOW < EVENT_OBJECT_HIDE);

unsafe extern "system" fn changed(
    _: HWINEVENTHOOK,
    event: u32,
    window: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if object != OBJID_WINDOW || child != 0 || window.is_null() {
        return;
    }
    let seen = if event == EVENT_OBJECT_DESTROY {
        Seen { window: window as usize, title: None, pid: 0 }
    } else {
        // SAFETY: a window handle may be stale, the calls then just fail.
        if unsafe { GetAncestor(window, GA_ROOT) } != window {
            return;
        }
        look(window)
    };
    CHANGES.with_borrow(|c| c.as_ref().map(|c| c.send(seen)));
}

fn look(window: HWND) -> Seen {
    let mut buffer = [0_u16; 512];
    let (mut pid, mut cloaked) = (0, 0_u32);
    // SAFETY: all buffers are as long as said. InternalGetWindowText reads the copy that Windows keeps.
    // GetWindowTextW can ask the program itself, and would hang together with it.
    unsafe {
        GetWindowThreadProcessId(window, &mut pid);
        let visible = IsWindowVisible(window) != 0
            && (DwmGetWindowAttribute(window, DWMWA_CLOAKED as u32, (&raw mut cloaked).cast(), 4) != 0
                || cloaked == 0);
        let length = InternalGetWindowText(window, buffer.as_mut_ptr(), buffer.len() as i32).max(0) as usize;
        let title = (visible && length > 0).then(|| String::from_utf16_lossy(&buffer[..length]));
        Seen { window: window as usize, title, pid }
    }
}

fn all() -> Vec<Seen> {
    unsafe extern "system" fn add(window: HWND, list: LPARAM) -> windows_sys::core::BOOL {
        // SAFETY: `list` is the vector below, which outlives the call.
        unsafe { (*(list as *mut Vec<Seen>)).push(look(window)) };
        1
    }
    let mut list: Vec<Seen> = Vec::new();
    // SAFETY: EnumWindows calls back only while it runs.
    unsafe { EnumWindows(Some(add), (&raw mut list) as LPARAM) };
    list
}
