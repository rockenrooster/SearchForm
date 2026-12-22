//! SearchForm: instant file name search for Windows, an Everything-style index written in Rust. StableBit
//! DrivePool pools are read through their member disks and kept current through those disks' change journals.

#![windows_subsystem = "windows"]
#![allow(clippy::collapsible_if)]

mod config;
mod ipc;
mod priority;
mod service;
mod ui;
mod update;

use searchform::win::{self, wide};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateMutexW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId, PostMessageW};

/// The release version (VERSION, x.y.z.w).
pub const VERSION: &str = env!("APP_VERSION");

const ERROR_ALREADY_EXISTS: u32 = 183;

fn running_window() -> Option<windows_sys::Win32::Foundation::HWND> {
    let class = wide(&ui::main_class());
    // SAFETY: NUL-terminated class name.
    let h = unsafe { FindWindowW(class.as_ptr(), std::ptr::null()) };
    (!h.is_null()).then_some(h)
}

/// `--quit`: asks the running SearchForm to exit and waits (up to a minute: it saves the index) until it has.
fn quit_running() -> i32 {
    let Some(h) = running_window() else { return 0 };
    let mut pid = 0u32;
    // SAFETY: plain calls; the process handle is closed below.
    unsafe {
        GetWindowThreadProcessId(h, &mut pid);
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        PostMessageW(h, ui::WM_QUIT_APP, 0, 0);
        if !process.is_null() {
            let r = WaitForSingleObject(process, 60_000);
            CloseHandle(process);
            return if r == WAIT_OBJECT_0 { 0 } else { 1 };
        }
    }
    0
}

/// `--self-check`: the update signature check works and the trusted key parses (the build runs it).
fn self_check() -> i32 {
    let key_ok = update::crypto::pem_to_der(update::PUBLIC_KEY_PEM).and_then(|der| update::crypto::parse_public_key_der(&der)).is_some();
    let ok = update::crypto::self_test() && update::Version::parse(VERSION).is_some() && key_ok;
    if ok { 0 } else { 1 }
}

/// `--diag [file]`: what SearchForm sees (volumes, pools, the saved index) to a text file.
fn diag(out: Option<&str>) -> i32 {
    use searchform::fs::volumes;
    let mut s = format!("SearchForm {VERSION}\n\nVolumes:\n");
    let vols = volumes::volumes();
    for v in &vols {
        s.push_str(&format!(
            "  {} {:?} fs={} label={:?} type={} pool={} parts={:?} size={}\n",
            v.guid, v.mounts, v.fs, v.label, v.drive_type, v.pool, v.pool_parts, v.total
        ));
    }
    s.push_str("\nPools:\n");
    for p in volumes::pools(&vols) {
        s.push_str(&format!("  {} ({})\n", p.letter, p.volume));
        for m in &p.members {
            s.push_str(&format!("    {} {} ({})\n", m.volume, m.part, m.label));
        }
    }
    s.push_str("\nPlan:\n");
    for p in searchform::engine::plan(&config::Settings::load().index) {
        s.push_str(&format!("  {} sources={:?}\n", p.path, p.sources));
    }
    let db = win::cache_dir().join("index.db");
    match searchform::index::store::load(&db) {
        Ok(idx) => {
            s.push_str(&format!("\nSaved index: {} entries, {} live\n", idx.len(), idx.live));
            for r in &idx.roots {
                s.push_str(&format!("  {} pool={} sources={:?}\n", r.path, r.pool, r.sources));
            }
        }
        Err(e) => s.push_str(&format!("\nSaved index: {e}\n")),
    }
    let path = out.map(std::path::PathBuf::from).unwrap_or_else(|| win::data_dir().join("diag.txt"));
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if std::fs::write(&path, s).is_ok() { 0 } else { 1 }
}

fn main() {
    win::install_panic_log();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let has = |a: &str| args.iter().any(|x| x.eq_ignore_ascii_case(a));
    let value = |a: &str| args.iter().position(|x| x.eq_ignore_ascii_case(a)).and_then(|i| args.get(i + 1)).cloned();
    if has("--quit") {
        std::process::exit(quit_running());
    }
    if has("--service") {
        std::process::exit(service::run());
    }
    if has("--install-service") {
        std::process::exit(service::install());
    }
    if has("--uninstall-service") {
        std::process::exit(service::uninstall());
    }
    if has("--self-check") {
        std::process::exit(self_check());
    }
    if has("--diag") {
        std::process::exit(diag(value("--diag").as_deref()));
    }
    // `--in <folder>` (Explorer's menu): everything in that folder. (`"D:\"` arrives with its quote.)
    let inside = value("--in").map(|f| format!("\"{}\\\" ", f.trim_end_matches(['"', '\\'])));
    let search = value("--search").or_else(|| value("-s")).or(inside);
    // One SearchForm per user session: a second start brings the first one's window up (with its search).
    let name = wide(&format!("Local\\SearchForm.Instance{}", win::instance()));
    // SAFETY: a named mutex owned for the life of the process.
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if let Some(h) = running_window() {
            if has("--autostart") || has("--updated") {
                return;
            }
            match search {
                Some(q) => ui::send_search(h, &q),
                None => unsafe {
                    PostMessageW(h, ui::WM_SHOW, 0, 0);
                },
            }
            return;
        }
        // Without a window, it is exiting (saving the index): start when it is gone.
        let r = unsafe { WaitForSingleObject(mutex, 60_000) };
        if r != WAIT_OBJECT_0 && r != WAIT_ABANDONED {
            return;
        }
    }
    win::log(&format!("start {VERSION} {}", args.join(" ")));
    let hidden = has("--autostart") || has("--updated");
    let code = ui::run(ui::Start { hidden, search, updated: has("--updated") });
    std::process::exit(code);
}
