//! The app's side of updates: when to look (a minute after start, then twice a day, if allowed), telling the
//! window, announcing a new version once, and installing it (download, verify, run the installer silently; it
//! starts SearchForm again with `--updated`).

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_ICONINFORMATION, MB_OK, PostMessageW, SetTimer};

use super::{INSTALLER_ARGUMENTS, UpdateCheckResult, UpdateService, Version};
use crate::ui::{self, WM_UPDATE, with_app};
use searchform::win;

pub const TIMER_UPDATE: usize = 50;

/// An update is being downloaded (or is about to be installed): a second click waits for the first.
static INSTALLING: AtomicBool = AtomicBool::new(false);
/// The installer to run when SearchForm has exited (see [`run_installer`]).
static INSTALLER: Mutex<Option<PathBuf>> = Mutex::new(None);

fn service() -> &'static UpdateService {
    static S: OnceLock<UpdateService> = OnceLock::new();
    S.get_or_init(|| UpdateService::new(Version::parse(crate::VERSION).unwrap_or_default()))
}

/// The first check a minute after start (SEARCHFORM_FAKE_UPDATE=9.9.9.9 pretends one was found).
pub fn schedule(hwnd: HWND) {
    if let Some(v) = std::env::var("SEARCHFORM_FAKE_UPDATE").ok().and_then(|v| Version::parse(&v)) {
        service().pretend_update(v);
        post(hwnd, 0, Box::new(service().last_result()));
    }
    // SAFETY: a timer on our window.
    unsafe { SetTimer(hwnd, TIMER_UPDATE, 60_000, None) };
}

pub fn on_timer(hwnd: HWND) {
    // SAFETY: as above; afterwards every 12 hours.
    unsafe { SetTimer(hwnd, TIMER_UPDATE, 12 * 3600 * 1000, None) };
    if with_app(|a| a.settings.check_updates).unwrap_or(false) {
        check_now(hwnd);
    }
}

pub fn check_now(hwnd: HWND) {
    check(hwnd, 0);
}

/// Help > Check for Updates: the same check, with an answer either way.
pub fn check_now_manual(hwnd: HWND) {
    check(hwnd, 2);
}

fn check(hwnd: HWND, kind: usize) {
    let h = hwnd as usize;
    std::thread::spawn(move || {
        let r = service().check().or_else(|| service().last_result());
        post(h as HWND, kind, Box::new(r));
    });
}

fn post<T>(hwnd: HWND, kind: usize, payload: Box<T>) {
    let raw = Box::into_raw(payload);
    // SAFETY: the window takes the box back in `on_result`; if the post fails, it is freed here.
    if unsafe { PostMessageW(hwnd, WM_UPDATE, kind, raw as isize) } == 0 {
        drop(unsafe { Box::from_raw(raw) });
    }
}

pub fn on_result(hwnd: HWND, kind: WPARAM, lparam: LPARAM) {
    if kind == 0 || kind == 2 {
        // SAFETY: posted by `post` with this type for kinds 0 and 2.
        let r = *unsafe { Box::from_raw(lparam as *mut Option<Arc<UpdateCheckResult>>) };
        let Some(r) = r else { return };
        let hwnd = ui::options::window().unwrap_or(hwnd);
        if kind == 2 {
            let text = if r.can_download {
                format!("SearchForm {} is available. Install it from the Help menu.", r.latest_version.map(|v| v.to_string()).unwrap_or_default())
            } else {
                r.message.clone()
            };
            ui::message_box(hwnd, &text, MB_OK | if r.failed { MB_ICONERROR } else { MB_ICONINFORMATION });
        }
        let announce = with_app(|a| {
            // A failed check (offline) says nothing about an update found before.
            if !(r.failed && a.update.as_ref().is_some_and(|u| u.can_download)) {
                a.update = Some((*r).clone());
            }
            let v = r.latest_version.map(|v| v.to_string()).unwrap_or_default();
            let new = r.can_download && a.settings.announced_update != v;
            if new {
                a.settings.announced_update = v.clone();
                a.settings.save();
            }
            new.then_some(v)
        })
        .flatten();
        if let Some(v) = announce {
            ui::tray::notify(hwnd, "SearchForm update", &format!("SearchForm {v} is available: Install it from the menu."));
        }
        // SAFETY: repaint the status line.
        unsafe { windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd, std::ptr::null(), 0) };
    } else {
        // SAFETY: posted by `install_from_ui` with this type for kind 1.
        let r = *unsafe { Box::from_raw(lparam as *mut Result<PathBuf, String>) };
        match r {
            // Run when SearchForm is gone: it saves the index first, and Setup gives up on a file in use after a
            // few seconds.
            Ok(setup) => {
                *INSTALLER.lock().unwrap_or_else(|p| p.into_inner()) = Some(setup);
                ui::quit(hwnd);
            }
            Err(e) => {
                INSTALLING.store(false, Ordering::Relaxed);
                ui::message_box(hwnd, &format!("The update couldn't be installed: {e}"), MB_OK | MB_ICONERROR);
            }
        }
    }
}

/// Starts the downloaded installer, as the last thing SearchForm does (Setup starts it again). If it won't start,
/// SearchForm starts again as it was, with a message.
pub fn run_installer() {
    let Some(setup) = INSTALLER.lock().unwrap_or_else(|p| p.into_inner()).take() else { return };
    let Err(e) = std::process::Command::new(&setup).raw_arg(INSTALLER_ARGUMENTS).spawn() else { return };
    win::log(&format!("the installer {} didn't start: {e}", setup.display()));
    ui::message_box(std::ptr::null_mut(), &format!("The update installer didn't start: {e}"), MB_OK | MB_ICONERROR);
    let _ = std::process::Command::new(win::exe_path()).spawn();
}

/// Downloads and checks the newer installer, then runs it. (A copy of SearchForm.exe run on its own, without Setup,
/// opens the download page instead: Setup would install a second SearchForm beside it.)
pub fn install_from_ui(hwnd: HWND) {
    if !win::exe_path().with_file_name("unins000.exe").exists() {
        ui::shell::open(hwnd, "https://github.com/rockenrooster/SearchForm/releases/latest");
        return;
    }
    if INSTALLING.swap(true, Ordering::Relaxed) {
        return;
    }
    ui::tray::notify(hwnd, "SearchForm update", "Downloading the update; SearchForm restarts when it is installed.");
    let h = hwnd as usize;
    std::thread::spawn(move || {
        let dir = win::data_dir().join("Updates");
        let r = service()
            .download_latest(&dir)
            .and_then(|p| service().verify_downloaded(&p).map(|()| p))
            .map_err(|e| e.message);
        post(h as HWND, 1, Box::new(r));
    });
}
