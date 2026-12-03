//! Switching a running host to a newly installed binary.
//!
//! `install.sh` replaces the binary on disk and sends the running host
//! SIGUSR1. The host doesn't stop for it: the main loop calls [`reexec`]
//! the next time no tablet session is active (no virtual monitor, not
//! reconnecting), which may be at once or when the current session ends.
//! `exec` keeps the PID and the command line; the tray, discovery and the
//! single-instance lock are set up again by the new binary (all their
//! descriptors are close-on-exec). Whether the session had been ended on
//! purpose from the tray is carried over in [`START_IDLE_ENV`].

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Set by the new process image when the old one was idle (ended from the
/// tray), so it waits for "Start session" instead of connecting.
pub const START_IDLE_ENV: &str = "INKWIRE_START_IDLE";

static REQUESTED: AtomicBool = AtomicBool::new(false);
static EXE: OnceLock<PathBuf> = OnceLock::new();

extern "C" fn on_sigusr1(_: libc::c_int) {
    // Only an atomic store: async-signal-safe.
    REQUESTED.store(true, Ordering::SeqCst);
}

/// Remember our executable's path (before an install can replace it) and
/// start listening for SIGUSR1. Call early in `main`.
pub fn init() {
    exe_path();
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_sigusr1 as *const () as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
    }
}

/// A new binary was installed and we should switch to it when idle.
pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// Our executable's path as of startup, without the " (deleted)" the kernel
/// adds once the file has been replaced.
pub fn exe_path() -> &'static PathBuf {
    EXE.get_or_init(|| {
        let p = std::env::current_exe()
            .ok()
            .or_else(|| std::env::args_os().next().map(PathBuf::from))
            .unwrap_or_else(|| "inkwire-host".into());
        strip_deleted(p)
    })
}

fn strip_deleted(p: PathBuf) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => PathBuf::from(s),
        None => p,
    }
}

/// Read and clear [`START_IDLE_ENV`] (so it isn't passed on to adb etc.).
/// Call before any other thread starts.
pub fn take_start_idle() -> bool {
    let v = std::env::var_os(START_IDLE_ENV);
    if v.is_some() {
        unsafe { std::env::remove_var(START_IDLE_ENV) };
    }
    v.is_some_and(|v| v == "1")
}

/// Replace this process with the binary now at [`exe_path`], with the same
/// arguments. Returns only if that failed (the old binary keeps running).
pub fn reexec(idle: bool) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    REQUESTED.store(false, Ordering::SeqCst);
    let mut args = std::env::args_os();
    let arg0 = args
        .next()
        .unwrap_or_else(|| OsString::from("inkwire-host"));
    std::process::Command::new(exe_path())
        .arg0(arg0)
        .args(args)
        .env(START_IDLE_ENV, if idle { "1" } else { "0" })
        .exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_deleted_suffix() {
        assert_eq!(
            strip_deleted("/home/u/.local/bin/inkwire-host (deleted)".into()),
            PathBuf::from("/home/u/.local/bin/inkwire-host")
        );
        assert_eq!(
            strip_deleted("/usr/bin/inkwire-host".into()),
            PathBuf::from("/usr/bin/inkwire-host")
        );
    }
}
