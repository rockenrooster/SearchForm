//! What SearchForm costs while nobody uses it: the engine on this PC's drives for a while, and the CPU time it took.
//!
//!   cargo run --release --example idle -- <copy of index.db> tray|open|used [seconds]
//!
//! `tray`: the window is closed. `open`: it is behind others, sorted by date modified, and refreshes by itself 3 s after a
//! change. `used`: someone searches that often. Two builds only compare when they run side by side: what else the PC does
//! makes the difference. `SEARCHFORM_DATA` says where the log goes; the index isn't saved at the end.

use std::time::{Duration, Instant};

use searchform::engine::{Engine, Options, Query};
use searchform::index::sort::SortKey;

/// The CPU time of this process so far.
fn cpu() -> Duration {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let [mut made, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the pseudo-handle of this process and out-parameters.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut made, &mut ended, &mut kernel, &mut user) };
    let of = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) * 100;
    Duration::from_nanos(of(kernel) + of(user))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.get(1).map_or("tray", String::as_str);
    let secs = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(60);
    let eng = Engine::start(Options::default(), args.first().expect("a copy of index.db").into(), Box::new(|| {}));
    let t = Instant::now();
    while !eng.status().loaded || !eng.status().indexing.is_empty() || t.elapsed() < Duration::from_secs(12) {
        std::thread::sleep(Duration::from_millis(200));
    }
    let q = Query { text: String::new(), filter: String::new(), mods: Default::default(), sort: SortKey::Mtime, desc: true, refresh: mode == "open" };
    let changes = || eng.index.read().unwrap().changes;
    let (spent, t, before) = (cpu(), Instant::now(), changes());
    let (mut searches, mut shown, mut took) = (0, 0, Duration::ZERO);
    while t.elapsed() < Duration::from_secs(secs) {
        if mode != "tray" && changes() != shown {
            let r = eng.search(&q);
            (searches, shown, took) = (searches + 1, r.changes, took + r.took);
        }
        std::thread::sleep(Duration::from_secs(3).min(Duration::from_secs(secs).saturating_sub(t.elapsed())));
    }
    let (spent, t) = (cpu() - spent, t.elapsed());
    println!(
        "{mode}: {:.0} ms of CPU in {t:.0?} ({:.2}% of a core); {} changes; {searches} searches, {:.1?} each",
        spent.as_secs_f64() * 1e3,
        spent.as_secs_f64() / t.as_secs_f64() * 100.0,
        changes() - before,
        took.checked_div(searches).unwrap_or_default()
    );
    std::process::exit(0); // (without saving)
}
