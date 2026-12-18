//! SearchForm runs in the background most of the time, so it runs at the lowest CPU, I/O and memory priority
//! (the DevFolder rule for background apps; Cloudform's and SwitchForm's `priority.rs`). While its window is on
//! screen it is a foreground app and runs at normal priority, so searching stays instant under load.
//!
//! Programs it starts inherit the priority, so anything the user sees (an opened file, Explorer) is started
//! through [`normal_for`].

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, IDLE_PRIORITY_CLASS, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL, MEMORY_PRIORITY_VERY_LOW,
    NORMAL_PRIORITY_CLASS, ProcessMemoryPriority, SetPriorityClass, SetProcessInformation,
};

static LOWERED: AtomicBool = AtomicBool::new(false);
static SWITCH: Mutex<()> = Mutex::new(());

fn set(low: bool) {
    // Not PROCESS_MODE_BACKGROUND_BEGIN (the DevFolder default): it also caps the working set at about 32 MB, so
    // every search paged the ~1 GB index back in (measured in the tray: 100-250 ms and ~3 CPU-seconds a search,
    // against 10-30 ms). The same priorities one by one, without the cap: idle CPU and very low memory priority
    // for the process, very low I/O priority on the threads that read disks (`win::background_thread`).
    let info = MEMORY_PRIORITY_INFORMATION { MemoryPriority: if low { MEMORY_PRIORITY_VERY_LOW } else { MEMORY_PRIORITY_NORMAL } };
    // SAFETY: the pseudo-handle of this process and a struct of the size given; a failed call changes nothing.
    unsafe {
        let me = GetCurrentProcess();
        SetPriorityClass(me, if low { IDLE_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS });
        SetProcessInformation(
            me,
            ProcessMemoryPriority,
            (&info as *const MEMORY_PRIORITY_INFORMATION).cast(),
            std::mem::size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        );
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
