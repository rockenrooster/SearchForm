//! Times the same searches in Everything and in SearchForm through Everything's IPC (QUERY2: the way es.exe and
//! launchers ask), so both pay the same request and reply costs.
//!
//!   cargo run --release --example bench -- [runs] [query ...]
//!
//! Everything is found as the instance "1.5a" (or the default instance), SearchForm as "SearchForm" (with
//! `SEARCHFORM_PID`: the one with this process id, a test instance).

use std::time::{Duration, Instant};

use everything::Client;
use windows_sys::Win32::Foundation::HWND;

#[path = "shared/everything.rs"]
mod everything;

/// One query: (total found, time until the reply arrived).
fn query(client: &Client, target: HWND, text: &str, max: u32) -> Option<(u32, Duration)> {
    let t = Instant::now();
    let reply = client.query(target, text, 0, max, 0x1 | 0x2 | 0x10 | 0x40, everything::SORT_NAME)?;
    Some((everything::total(&reply), t.elapsed()))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let runs: usize = args.first().and_then(|a| a.parse().ok()).unwrap_or(15);
    let mut queries: Vec<String> = args.iter().skip(1).cloned().collect();
    if queries.is_empty() {
        queries = [
            "notepad", "exe", "*.mp4", "ext:jpg;png", r"windows\system32", "size:>1gb", "dm:today", "foo bar", "a", "",
            "!e", "regex:^[0-9]+\\.txt$", "readme|license", r"C:\Users\ *.lnk", "wfn:desktop.ini", "*abc*def*",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
    }
    let client = Client::new();
    let everything = everything::everything();
    let class = "EVERYTHING_TASKBAR_NOTIFICATION_(SearchForm)";
    let pid = std::env::var("SEARCHFORM_PID").ok().and_then(|p| p.parse().ok());
    let searchform = pid.map_or_else(|| everything::find(class), |p| everything::find_in(class, p));
    println!("Everything: {}   SearchForm: {}   ({runs} runs each, first 100 results, sorted by name)\n", everything.is_some(), searchform.is_some());
    println!("{:<26} {:>12} {:>10} {:>10}   {:>12} {:>10} {:>10}   {:>7}", "query", "Everything", "median", "p90", "SearchForm", "median", "p90", "speedup");
    let stats = |v: &mut Vec<Duration>| {
        v.sort();
        (v[v.len() / 2], v[v.len() * 9 / 10])
    };
    let (mut sum_e, mut sum_s) = (Duration::ZERO, Duration::ZERO);
    for q in &queries {
        let (mut te, mut ts) = (Vec::new(), Vec::new());
        let (mut ne, mut ns) = (0, 0);
        for i in 0..runs + 1 {
            // Alternate, and drop the first run of each (warm-up).
            if let Some((n, t)) = everything.and_then(|e| query(&client, e, q, 100)) {
                ne = n;
                if i > 0 {
                    te.push(t);
                }
            }
            if let Some((n, t)) = searchform.and_then(|s| query(&client, s, q, 100)) {
                ns = n;
                if i > 0 {
                    ts.push(t);
                }
            }
        }
        let fmt = |d: Duration| format!("{:.2} ms", d.as_secs_f64() * 1000.0);
        let (me_, pe) = if te.is_empty() { (Duration::ZERO, Duration::ZERO) } else { stats(&mut te) };
        let (ms_, ps) = if ts.is_empty() { (Duration::ZERO, Duration::ZERO) } else { stats(&mut ts) };
        sum_e += me_;
        sum_s += ms_;
        let speed = if ms_ > Duration::ZERO { me_.as_secs_f64() / ms_.as_secs_f64() } else { 0.0 };
        println!("{:<26} {:>12} {:>10} {:>10}   {:>12} {:>10} {:>10}   {:>6.1}x", format!("{q:?}"), ne, fmt(me_), fmt(pe), ns, fmt(ms_), fmt(ps), speed);
    }
    println!("\n{:<26} {:>23}   {:>36}   {:>6.1}x", "sum of medians", format!("{:.1} ms", sum_e.as_secs_f64() * 1000.0), format!("{:.1} ms", sum_s.as_secs_f64() * 1000.0), sum_e.as_secs_f64() / sum_s.as_secs_f64().max(1e-9));
}
