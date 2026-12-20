//! Ctrl+C and termination signal handling. The handler only sets a flag that the build loop
//! polls, so the loop can stop cleanly and still save its state.

use std::sync::atomic::{AtomicBool, Ordering};

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

#[cfg(windows)]
pub fn install() {
    unsafe extern "system" fn handler(_ctrl_type: u32) -> i32 {
        INTERRUPTED.store(true, Ordering::Relaxed);
        1
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    unsafe {
        SetConsoleCtrlHandler(Some(handler), 1);
    }
}

#[cfg(unix)]
pub fn install() {
    const SIGHUP: i32 = 1;
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;

    extern "C" fn handler(_signal: i32) {
        INTERRUPTED.store(true, Ordering::Relaxed);
    }

    unsafe extern "C" {
        fn signal(signum: i32, handler: extern "C" fn(i32)) -> usize;
    }

    for signum in [SIGHUP, SIGINT, SIGTERM] {
        unsafe {
            signal(signum, handler);
        }
    }
}
