//! Starts programs that go on without us.

use std::{
    fs::File,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

use anyhow::{Context, Result, bail};

/// Starts a program without a window. Everything it prints goes to `log`.
pub fn detached(command: &mut Command, log: &Path) -> Result<Child> {
    let out = File::create(log).with_context(|| format!("cannot write {}", log.display()))?;
    command.stdin(Stdio::null()).stderr(out.try_clone()?).stdout(out);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        command.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        keep_our_output();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Not in our group, so that Ctrl+C here does not end it
        command.process_group(0);
    }
    command.spawn().with_context(|| format!("cannot start {}", command.get_program().to_string_lossy()))
}

/// A new process on Windows inherits our output pipe as well. Whoever reads our output would then wait
/// until that process ends, too, which is exactly the waiting this program is against.
#[cfg(windows)]
fn keep_our_output() {
    use windows_sys::Win32::{
        Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: a missing handle only makes the call fail.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Finds a program like a shell does. On Windows `npm` means `npm.cmd`, which `Command` does not look for.
pub fn find(program: &str) -> Result<PathBuf> {
    let given = Path::new(program);
    let endings: Vec<String> = if cfg!(windows) {
        let list = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        list.split(';').map(str::to_lowercase).collect()
    } else {
        Vec::new()
    };
    let known = given
        .extension()
        .is_some_and(|e| endings.contains(&format!(".{}", e.to_string_lossy().to_lowercase())));
    let in_folder = |base: PathBuf| -> Option<PathBuf> {
        if (known || !cfg!(windows)) && base.is_file() {
            return Some(base);
        }
        endings.iter().map(|e| PathBuf::from(format!("{}{e}", base.display()))).find(|p| p.is_file())
    };
    let found = if given.components().count() > 1 {
        in_folder(std::path::absolute(given)?)
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&path).find_map(|dir| in_folder(dir.join(given)))
    };
    match found {
        Some(path) => Ok(path),
        None => bail!("cannot find the program {program}"),
    }
}
