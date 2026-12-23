//! A program for the tests. It does what its arguments say, one after the other:
//! `print TEXT`, `part TEXT` (no line end), `sleep MS`, `listen PORT`, `write FILE TEXT`, `exit CODE`,
//! and on Windows `window TITLE`, `title TITLE`, `close`.

use std::{io::Write, net::TcpListener, thread::sleep, time::Duration};

fn main() {
    let mut args = std::env::args().skip(1);
    let mut ports = Vec::new();
    while let Some(action) = args.next() {
        let mut next = || args.next().expect("an argument is missing");
        match action.as_str() {
            "print" => println!("{}", next()),
            "part" => {
                print!("{}", next());
                std::io::stdout().flush().unwrap();
            }
            "sleep" => sleep(Duration::from_millis(next().parse().unwrap())),
            "listen" => ports.push(TcpListener::bind(("127.0.0.1", next().parse().unwrap())).unwrap()),
            "write" => std::fs::write(next(), next()).unwrap(),
            "exit" => std::process::exit(next().parse().unwrap()),
            #[cfg(windows)]
            "window" => window::open(&next()),
            #[cfg(windows)]
            "title" => window::rename(&next()),
            #[cfg(windows)]
            "close" => window::close(),
            other => panic!("unknown action {other}"),
        }
    }
}

/// One normal window, far outside of the screen. It never takes the keyboard.
#[cfg(windows)]
mod window {
    use std::{cell::Cell, ptr::null_mut};

    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetWindowTextW, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
    };

    thread_local!(static WINDOW: Cell<usize> = const { Cell::new(0) });

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub fn open(title: &str) {
        let (class, title) = (wide("CuebellPretend"), wide(title));
        unsafe {
            let mut kind: WNDCLASSW = std::mem::zeroed();
            kind.lpfnWndProc = Some(DefWindowProcW);
            kind.lpszClassName = class.as_ptr();
            RegisterClassW(&kind);
            let window = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                -30000,
                -30000,
                10,
                10,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            );
            assert!(!window.is_null());
            WINDOW.set(window as usize);
        }
    }

    pub fn rename(title: &str) {
        unsafe { SetWindowTextW(WINDOW.get() as _, wide(title).as_ptr()) };
    }

    pub fn close() {
        unsafe { DestroyWindow(WINDOW.get() as _) };
    }
}
