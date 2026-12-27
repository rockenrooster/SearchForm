//! The SearchForm service: reads volumes' MFTs for SearchForm when it runs without administrator rights (as
//! Everything's service does), so a first index takes seconds instead of minutes and also sees the folders a
//! standard user can't list. It lists those again one by one when something in them changes.
//!
//! - `SearchForm.exe --install-service` (elevated): copies the exe to `%ProgramFiles%\SearchForm` (a folder only
//!   administrators can change, since the service runs as LocalSystem), registers and starts the service.
//! - `SearchForm.exe --uninstall-service` (elevated): stops and removes it.
//! - `SearchFormService.exe --service`: the service itself (started by Windows). It answers on a local pipe that
//!   only interactive users and the system may open, and tells nothing but names, sizes, dates and attributes: of a
//!   whole volume, asked for by its `\\?\Volume{guid}\` or drive-letter name, or of one folder on it. It runs at the
//!   lowest CPU and I/O priority.

use std::os::windows::io::FromRawHandle;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, GENERIC_READ, GetLastError, INVALID_HANDLE_VALUE, LocalFree};
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::Services::*;

use searchform::fs::mft;
use searchform::win::{self, wide};

pub const NAME: &str = "SearchFormService";
const DISPLAY: &str = "SearchForm fast indexing";
const DESCRIPTION: &str = "Reads NTFS master file tables for SearchForm, so its index builds in seconds without administrator rights.";

static STOP: AtomicBool = AtomicBool::new(false);
/// Requests answered now (pipe handle, since when). At most MOST at once (a drive's answer can take a gigabyte),
/// and one that doesn't read its answer for SLOW is cut off to make room.
static CLIENTS: Mutex<Vec<(usize, Instant)>> = Mutex::new(Vec::new());
const MOST: usize = 8;
const SLOW: Duration = Duration::from_secs(600);
static STATUS: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

fn set_state(state: SERVICE_STATUS_CURRENT_STATE) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 },
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_RUNNING { 0 } else { 3000 },
    };
    // SAFETY: the handle from RegisterServiceCtrlHandlerExW.
    unsafe { SetServiceStatus(STATUS.load(Ordering::Relaxed), &status) };
}

unsafe extern "system" fn handler(control: u32, _: u32, _: *mut core::ffi::c_void, _: *mut core::ffi::c_void) -> u32 {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        set_state(SERVICE_STOP_PENDING);
        STOP.store(true, Ordering::Relaxed);
        wake(mft::PIPE);
    }
    0 // NO_ERROR
}

/// Wakes the pipe loop, which waits for a client, with a connection that asks nothing (and lets whoever holds the
/// pipe see no more than who this is).
fn wake(pipe: &str) {
    let p = wide(pipe);
    // SAFETY: a throwaway connection, closed here.
    unsafe {
        let h = CreateFileW(p.as_ptr(), GENERIC_READ, 0, std::ptr::null(), OPEN_EXISTING, SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, std::ptr::null_mut());
        if h != INVALID_HANDLE_VALUE {
            CloseHandle(h);
        }
    }
}

/// Is there room for one more request? If not, the slowest goes when it has been at it for too long.
fn room() -> bool {
    let mut clients = CLIENTS.lock().unwrap_or_else(|p| p.into_inner());
    if clients.len() < MOST {
        return true;
    }
    let slow = clients.iter().enumerate().filter(|(_, c)| c.1.elapsed() > SLOW).min_by_key(|(_, c)| c.1).map(|(i, _)| i);
    if let Some(i) = slow {
        // SAFETY: its thread takes itself off this list, under this lock, before it closes the handle.
        unsafe { DisconnectNamedPipe(clients[i].0 as _) };
        clients.remove(i);
        return true;
    }
    false
}

unsafe extern "system" fn service_main(_: u32, _: *mut windows_sys::core::PWSTR) {
    let name = wide(NAME);
    // SAFETY: registering our handler for this service.
    let h = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(handler), std::ptr::null()) };
    STATUS.store(h, Ordering::Relaxed);
    set_state(SERVICE_RUNNING);
    crate::priority::lower();
    win::log("service started");
    serve_pipe(mft::PIPE);
    win::log("service stopped");
    set_state(SERVICE_STOPPED);
}

/// The pipe loop: one thread per client; each request is one volume, or one folder on it.
fn serve_pipe(pipe: &str) {
    // SYSTEM, administrators and the pipe's owner: everything; interactive users: connect, ask and read the answer, but not add
    // instances of the pipe (GRGW would: the right to write includes it) that could answer in the service's place.
    let sddl = wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x12019b;;;IU)");
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: a NUL-terminated SDDL string; the descriptor is freed at the end.
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) } == 0 {
        win::log("service: no security descriptor; not serving");
        return;
    }
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
    let name = wide(pipe);
    // SAFETY: a new pipe instance with our security attributes.
    let create = |first: u32| unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | first,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            1 << 20,
            1 << 20,
            0,
            &sa,
        )
    };
    // The first instance must be the first of its name: a pipe someone else made before isn't the service's.
    let mut first = FILE_FLAG_FIRST_PIPE_INSTANCE;
    let mut next = INVALID_HANDLE_VALUE;
    while !STOP.load(Ordering::Relaxed) {
        if next == INVALID_HANDLE_VALUE {
            next = create(first);
            if next == INVALID_HANDLE_VALUE {
                win::log(&format!("service: the pipe failed ({})", unsafe { GetLastError() }));
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            first = 0;
        }
        let h = next;
        // SAFETY: waiting for a client on our pipe.
        let connected = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
        // The next one before this client is served: were there none, others would find no pipe, not a busy one.
        next = create(0);
        if STOP.load(Ordering::Relaxed) || !connected {
            unsafe { CloseHandle(h) };
            continue;
        }
        let until = Instant::now() + Duration::from_secs(10);
        while !room() {
            if STOP.load(Ordering::Relaxed) || Instant::now() > until {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let raw = h as usize;
        {
            let mut clients = CLIENTS.lock().unwrap_or_else(|p| p.into_inner());
            if clients.len() >= MOST {
                win::log("service: too many requests at once; one turned away");
                drop(clients);
                // SAFETY: not handed to a thread yet. (The app lists folders instead.)
                unsafe { DisconnectNamedPipe(h) };
                unsafe { CloseHandle(h) };
                continue;
            }
            clients.push((raw, Instant::now()));
        }
        std::thread::spawn(move || {
            // Very low I/O priority for the volume read.
            win::background_thread();
            let h = raw as windows_sys::Win32::Foundation::HANDLE;
            // SAFETY: the File owns the pipe handle and closes it.
            let mut f = unsafe { std::fs::File::from_raw_handle(h as _) };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| mft::serve(&mut f)));
            match r {
                Ok(Err(e)) => win::log(&format!("service: a request failed: {e}")),
                Err(_) => win::log("service: a request panicked"),
                _ => {}
            }
            CLIENTS.lock().unwrap_or_else(|p| p.into_inner()).retain(|c| c.0 != raw);
            unsafe {
                FlushFileBuffers(h);
                DisconnectNamedPipe(h);
            }
        });
    }
    if next != INVALID_HANDLE_VALUE {
        unsafe { CloseHandle(next) };
    }
    // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe { LocalFree(sd as _) };
}

/// `--service`: hands the thread to the service control manager.
pub fn run() -> i32 {
    let name = wide(NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_ptr() as *mut u16, lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: std::ptr::null_mut(), lpServiceProc: None },
    ];
    // SAFETY: a null-terminated table; blocks until the service stops.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return 1;
    }
    0
}

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: opened by OpenSCManagerW/OpenServiceW/CreateServiceW.
            unsafe { CloseServiceHandle(self.0) };
        }
    }
}

fn open_service(access: u32) -> Option<(Handle, Handle)> {
    // SAFETY: plain SCM calls; handles closed by Handle.
    unsafe {
        let scm = Handle(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT));
        if scm.0.is_null() {
            return None;
        }
        let svc = Handle(OpenServiceW(scm.0, wide(NAME).as_ptr(), access));
        (!svc.0.is_null()).then_some((scm, svc))
    }
}

/// Installed and running (any user may ask).
pub fn running() -> bool {
    let Some((_scm, svc)) = open_service(SERVICE_QUERY_STATUS) else { return false };
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: a valid service handle.
    unsafe { QueryServiceStatus(svc.0, &mut st) != 0 && st.dwCurrentState == SERVICE_RUNNING }
}

pub fn installed() -> bool {
    open_service(SERVICE_QUERY_STATUS).is_some()
}

/// The version in which what the service does last changed. **Whoever changes this file, or what the service calls, sets it
/// to the next version**: `mft.rs` (reading an MFT, `serve` and the wire format), `scan::list_on_volume` with
/// `scan::entries`, `journal::path_on_volume`. An installed service from before that is then out of date. Nothing else may
/// make it so: replacing it takes an administrator's approval each time.
const CHANGED_IN: [u16; 4] = [0, 1, 0, 3];

/// Installed by a version of SearchForm whose service did less (its exe is a copy of SearchForm's then; updating
/// SearchForm, which needs no administrator, can't replace it).
pub fn outdated() -> bool {
    installed() && file_version(&program_dir().join("SearchFormService.exe")).is_some_and(|v| v < CHANGED_IN)
}

/// The version in a program's resources, if it has one.
fn file_version(exe: &std::path::Path) -> Option<[u16; 4]> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW};
    let (path, all) = (wide(&exe.to_string_lossy()), wide("\\"));
    // SAFETY: a NUL-terminated path.
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), std::ptr::null_mut()) };
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    let (mut info, mut len) = (std::ptr::null_mut(), 0u32);
    // SAFETY: a buffer of that size; what is found is inside it.
    unsafe {
        if size == 0 || GetFileVersionInfoW(path.as_ptr(), 0, size, buf.as_mut_ptr().cast()) == 0 || VerQueryValueW(buf.as_ptr().cast(), all.as_ptr(), &mut info, &mut len) == 0 {
            return None;
        }
        if info.is_null() || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>() {
            return None;
        }
        let i = (info as *const VS_FIXEDFILEINFO).read_unaligned();
        Some([(i.dwFileVersionMS >> 16) as u16, i.dwFileVersionMS as u16, (i.dwFileVersionLS >> 16) as u16, i.dwFileVersionLS as u16])
    }
}

fn stop_and_wait(svc: SC_HANDLE) {
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: a valid service handle.
    unsafe {
        ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
        for _ in 0..100 {
            if QueryServiceStatus(svc, &mut st) == 0 || st.dwCurrentState == SERVICE_STOPPED {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

fn program_dir() -> std::path::PathBuf {
    std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Program Files"))
        .join("SearchForm")
}

/// `--install-service` (run elevated). Exit code 0 on success.
pub fn install() -> i32 {
    let dir = program_dir();
    let target = dir.join("SearchFormService.exe");
    // SAFETY: plain SCM calls; handles closed by Handle.
    unsafe {
        let scm = Handle(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS));
        if scm.0.is_null() {
            win::log("install-service: no access to the service manager (not elevated?)");
            return 5;
        }
        let existing = Handle(OpenServiceW(scm.0, wide(NAME).as_ptr(), SERVICE_ALL_ACCESS));
        if !existing.0.is_null() {
            stop_and_wait(existing.0);
        }
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::copy(win::exe_path(), &target).map(|_| ())) {
            win::log(&format!("install-service: copying to {} failed: {e}", target.display()));
            return 2;
        }
        let cmd = wide(&format!("\"{}\" --service", target.display()));
        let svc = if existing.0.is_null() {
            Handle(CreateServiceW(
                scm.0,
                wide(NAME).as_ptr(),
                wide(DISPLAY).as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                cmd.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            ))
        } else {
            ChangeServiceConfigW(
                existing.0,
                SERVICE_NO_CHANGE,
                SERVICE_AUTO_START,
                SERVICE_NO_CHANGE,
                cmd.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                wide(DISPLAY).as_ptr(),
            );
            existing
        };
        if svc.0.is_null() {
            win::log(&format!("install-service: creating the service failed ({})", GetLastError()));
            return 3;
        }
        let mut desc = wide(DESCRIPTION);
        let d = SERVICE_DESCRIPTIONW { lpDescription: desc.as_mut_ptr() };
        ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, (&d as *const SERVICE_DESCRIPTIONW).cast());
        if StartServiceW(svc.0, 0, std::ptr::null()) == 0 && GetLastError() != 1056 {
            // 1056: already running
            win::log(&format!("install-service: starting the service failed ({})", GetLastError()));
            return 4;
        }
    }
    win::log("install-service: installed and started");
    0
}

/// `--uninstall-service` (run elevated).
pub fn uninstall() -> i32 {
    // SAFETY: plain SCM calls; handles closed by Handle.
    unsafe {
        let scm = Handle(OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS));
        if scm.0.is_null() {
            return 5;
        }
        let svc = Handle(OpenServiceW(scm.0, wide(NAME).as_ptr(), SERVICE_ALL_ACCESS));
        if !svc.0.is_null() {
            stop_and_wait(svc.0);
            DeleteService(svc.0);
        }
    }
    let dir = program_dir();
    let _ = std::fs::remove_file(dir.join("SearchFormService.exe"));
    let _ = std::fs::remove_dir(&dir);
    win::log("uninstall-service: removed");
    0
}

/// Runs this exe elevated with `args` (Windows asks the user) and waits: Some(exit code), or None if the user
/// said no or it couldn't start.
pub fn run_elevated(args: &str) -> Option<u32> {
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    let (verb, file, params) = (wide("runas"), wide(&win::exe_path().to_string_lossy()), wide(args));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = 0; // SW_HIDE
    // SAFETY: a filled-in SHELLEXECUTEINFOW; the process handle is closed below.
    unsafe {
        if ShellExecuteExW(&mut info) == 0 || info.hProcess.is_null() {
            return None;
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        Some(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The version of an exe, which says whether an installed service is out of date.
    #[test]
    fn the_version_of_an_exe() {
        let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        assert!(file_version(&system.join("kernel32.dll")).is_some_and(|v| v[0] >= 10));
        assert_eq!(file_version(&system.join("no such.dll")), None);
        assert_eq!(file_version(&system.join("drivers").join("etc").join("hosts")), None, "without one");
        // Part by part, not as text; the one it changed in isn't out of date.
        let old = |v: [u16; 4]| v < CHANGED_IN;
        assert!(old([0, 1, 0, 2]) && old([0, 0, 9, 9]) && !old(CHANGED_IN) && !old([0, 1, 0, 10]) && !old([1, 0, 0, 0]));
    }

    /// The service's pipe loop, run in this (unprivileged) test process: requests are framed and answered, a name
    /// that isn't a volume is refused, and a volume that can't be opened comes back as an error, not a hang.
    #[test]
    fn pipe_answers_requests() {
        // A pipe of its own: an installed service listens on the real one.
        let pipe = format!(r"\\.\pipe\SearchForm.MFT.test{}", std::process::id());
        STOP.store(false, Ordering::Relaxed);
        let server = {
            let pipe = pipe.clone();
            std::thread::spawn(move || serve_pipe(&pipe))
        };
        // A well-formed name of no volume: fails to open even for an administrator, so this never reads a drive.
        let nowhere = r"\\?\Volume{00000000-0000-0000-0000-000000000000}\";
        let mut answer = None;
        for _ in 0..100 {
            match mft::read_via_pipe(&pipe, nowhere) {
                Err(e) if e.raw_os_error() == Some(2) => std::thread::sleep(std::time::Duration::from_millis(20)), // not listening yet
                other => {
                    answer = Some(other);
                    break;
                }
            }
        }
        // Several clients at once, as pool members are asked for: none may be turned away as busy.
        let together: Vec<_> = (0..16)
            .map(|_| {
                let pipe = pipe.clone();
                std::thread::spawn(move || mft::read_via_pipe(&pipe, nowhere))
            })
            .collect();
        for t in together {
            let Err(e) = t.join().unwrap() else { panic!("read a volume that doesn't exist") };
            assert!(e.to_string().contains("SearchForm service"), "{e}");
        }
        let refused = mft::read_via_pipe(&pipe, r"C:\Windows");
        // One folder on a volume: the same as listing it, but through no junction.
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap().join(format!("sf-service-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("in").join("caf\u{e9}")).unwrap();
        std::fs::write(dir.join("in").join("a.txt"), b"12345").unwrap();
        let linked = std::process::Command::new("cmd").args(["/c", "mklink", "/j"]).args([dir.join("link"), dir.join("in")]).output().unwrap().status.success();
        let path = dir.to_string_lossy().trim_start_matches(r"\\?\").to_string();
        let ask = |folder: &str| mft::read_via_pipe(&pipe, &format!("{}|{folder}", &path[..2]));
        let listed = |folder: &str| -> Vec<(String, u64)> {
            let mut v: Vec<_> = ask(folder).unwrap().entries_named().map(|(n, e)| (String::from_utf8_lossy(n).into_owned(), e.meta.size)).collect();
            v.sort();
            v
        };
        let folder = listed(&format!(r"{}\in", &path[2..]));
        let top = listed(&path[2..]).into_iter().map(|x| x.0).collect::<Vec<_>>();
        let through_link = ask(&format!(r"{}\link", &path[2..])).map(|_| ());
        let missing = ask(&format!(r"{}\none", &path[2..])).map(|_| ());
        let odd = ["#xyz", "#0", r"\..\..", "|", "\u{0}"].map(|f| ask(f).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        STOP.store(true, Ordering::Relaxed);
        wake(&pipe); // so the loop sees STOP
        server.join().unwrap();
        let Err(err) = answer.expect("the pipe answered") else { panic!("read a volume that doesn't exist") };
        assert!(err.to_string().contains("SearchForm service"), "{err}");
        let Err(err) = refused else { panic!("read a folder as a volume") };
        assert!(err.to_string().contains("not a volume"), "{err}");
        assert_eq!(folder, [("a.txt".to_string(), 5), ("caf\u{e9}".to_string(), 0)]);
        assert_eq!(top, if linked { vec!["in", "link"] } else { vec!["in"] });
        assert!(through_link.is_err(), "a junction is followed");
        assert!(missing.is_err());
        assert_eq!(odd, [true; 5]);
    }
}
