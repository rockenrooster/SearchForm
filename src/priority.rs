//! SearchForm runs in the background most of the time, so it runs at the lowest CPU, I/O and memory priority
//! (the DevFolder rule for background apps; Cloudform's and SwitchForm's `priority.rs`). While its window is on
//! screen it is a foreground app and runs at normal priority, so searching stays instant under load.
//!
//! Programs it starts inherit the priority, so anything the user sees (an opened file, Explorer) is started
//! through [`normal_for`].

use std::sync::{Mutex, MutexGuard};

use windows_sys::Win32::System::Memory::{
    GetProcessWorkingSetSizeEx, QUOTA_LIMITS_HARDWS_MAX_DISABLE, QUOTA_LIMITS_HARDWS_MIN_DISABLE, SetProcessWorkingSetSizeEx,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS, PROCESS_MODE_BACKGROUND_BEGIN, PROCESS_MODE_BACKGROUND_END,
    SetPriorityClass,
};

/// (in the tray: low priority is wanted; programs being started at normal priority; low now)
static STATE: Mutex<(bool, u32, bool)> = Mutex::new((false, 0, false));

fn set(low: bool) {
    // SAFETY: the pseudo-handle of this process and out-parameters; a failed call leaves things as they were.
    unsafe {
        let me = GetCurrentProcess();
        if low {
            let (mut min, mut max, mut flags) = (0usize, 0usize, 0u32);
            let limits = GetProcessWorkingSetSizeEx(me, &mut min, &mut max, &mut flags) != 0;
            SetPriorityClass(me, PROCESS_MODE_BACKGROUND_BEGIN);
            SetPriorityClass(me, IDLE_PRIORITY_CLASS);
            // Background mode also makes 32 MB a hard maximum for the working set, so every search paged the ~1 GB
            // index back in (measured in the tray: 100-250 ms and ~3 CPU-seconds a search, against 10-30 ms). The
            // soft limits it replaced go back; its very low I/O and memory priority stay.
            if limits {
                SetProcessWorkingSetSizeEx(me, min, max, QUOTA_LIMITS_HARDWS_MIN_DISABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE);
            }
        } else {
            SetPriorityClass(me, PROCESS_MODE_BACKGROUND_END);
            SetPriorityClass(me, NORMAL_PRIORITY_CLASS);
        }
    }
}

/// Changes what is wanted, then the priority if that changes it.
fn change(f: impl FnOnce(&mut (bool, u32, bool))) {
    let mut s: MutexGuard<_> = STATE.lock().unwrap_or_else(|p| p.into_inner());
    f(&mut s);
    let low = s.0 && s.1 == 0;
    if low != s.2 {
        set(low);
        s.2 = low;
    }
}

/// Lowest priority (in the tray).
pub fn lower() {
    change(|s| s.0 = true);
}

/// Normal priority (the window is on screen).
pub fn raise() {
    change(|s| s.0 = false);
}

/// Runs `start` (which starts a program the user sees) at normal priority, so that program doesn't inherit ours. No
/// lock is held meanwhile: it can show a dialog (Explorer asking before it deletes), and what the user does then,
/// such as bringing the window up with the hotkey, changes the priority too.
pub fn normal_for<T>(start: impl FnOnce() -> T) -> T {
    struct Started;
    impl Drop for Started {
        fn drop(&mut self) {
            change(|s| s.1 -= 1);
        }
    }
    change(|s| s.1 += 1);
    let _started = Started;
    start()
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Memory::{GetProcessWorkingSetSizeEx, QUOTA_LIMITS_HARDWS_MAX_ENABLE};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    #[test]
    fn background_mode_leaves_no_hard_working_set_cap() {
        super::set(true);
        let (mut min, mut max, mut flags) = (0usize, 0usize, 0u32);
        // SAFETY: the pseudo-handle of this process and out-parameters.
        unsafe { GetProcessWorkingSetSizeEx(GetCurrentProcess(), &mut min, &mut max, &mut flags) };
        super::set(false);
        assert_eq!(flags & QUOTA_LIMITS_HARDWS_MAX_ENABLE, 0, "hard working-set maximum of {} KB", max >> 10);
    }
}
