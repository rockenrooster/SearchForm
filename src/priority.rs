//! SearchForm runs in the background most of the time, so it runs at the lowest CPU, I/O and memory priority
//! (the DevFolder rule for background apps; Cloudform's and SwitchForm's `priority.rs`). While its window is on
//! screen it is a foreground app and runs at normal priority, so searching stays instant under load.
//!
//! Programs it starts inherit the priority, so anything the user sees (an opened file, Explorer) is started
//! through [`normal_for`].

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_MODE_BACKGROUND_BEGIN,
    PROCESS_MODE_BACKGROUND_END, SetPriorityClass,
};

static LOWERED: AtomicBool = AtomicBool::new(false);
static SWITCH: Mutex<()> = Mutex::new(());

fn set(low: bool) {
    // SAFETY: the pseudo-handle of this process; a failed call leaves the priority as it was.
    unsafe {
        let me = GetCurrentProcess();
        if low {
            SetPriorityClass(me, PROCESS_MODE_BACKGROUND_BEGIN);
            SetPriorityClass(me, IDLE_PRIORITY_CLASS);
        } else {
            SetPriorityClass(me, PROCESS_MODE_BACKGROUND_END);
            SetPriorityClass(me, NORMAL_PRIORITY_CLASS);
        }
    }
}

/// Lowest priority (in the tray).
pub fn lower() {
    let _g = SWITCH.lock().unwrap_or_else(|p| p.into_inner());
    if !LOWERED.swap(true, Ordering::Relaxed) {
        set(true);
    }
}

/// Normal priority (the window is on screen).
pub fn raise() {
    let _g = SWITCH.lock().unwrap_or_else(|p| p.into_inner());
    if LOWERED.swap(false, Ordering::Relaxed) {
        set(false);
    }
}

/// Runs `start` (which starts a program the user sees) at normal priority, so that program doesn't inherit ours.
pub fn normal_for<T>(start: impl FnOnce() -> T) -> T {
    let _g = SWITCH.lock().unwrap_or_else(|p| p.into_inner());
    if !LOWERED.load(Ordering::Relaxed) {
        return start();
    }
    set(false);
    let r = start();
    set(true);
    r
}
