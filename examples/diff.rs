//! What a running Everything has in its index that the running SearchForm doesn't, and the other way round: the same
//! search in both, through their IPC. Both miss changes of the last seconds; anything else is worth a look.
//!
//!   cargo run --release --example diff -- "c:\ dm:today" [names per group] [folder]
//!
//! The entries only one has are counted by the first names of their paths (5); with a folder, all of them are written
//! there, to `only-Everything.txt` and `only-SearchForm.txt`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[path = "shared/everything.rs"]
mod everything;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let search = args.first().expect("a search");
    let names = args.get(1).and_then(|n| n.parse().ok()).unwrap_or(5);
    let client = everything::Client::new();
    let ask = |window| -> BTreeSet<String> {
        let reply = client.query(window, search, 0, u32::MAX, everything::REQUEST_FULL_PATH, everything::SORT_NAME).expect("an answer");
        everything::full_paths(&reply).into_iter().collect()
    };
    let theirs = ask(everything::everything().expect("Everything must be running"));
    let ours = ask(everything::find("EVERYTHING_TASKBAR_NOTIFICATION_(SearchForm)").expect("SearchForm must be running"));
    println!("Everything {} SearchForm {}", theirs.len(), ours.len());
    for (who, only) in [("Everything", theirs.difference(&ours)), ("SearchForm", ours.difference(&theirs))] {
        let only: Vec<&String> = only.collect();
        println!("== only {who}: {}", only.len());
        if let Some(folder) = args.get(2) {
            std::fs::write(Path::new(folder).join(format!("only-{who}.txt")), only.iter().map(|p| format!("{p}\n")).collect::<String>()).unwrap();
        }
        let mut groups: BTreeMap<String, (usize, &String)> = BTreeMap::new();
        for p in &only {
            groups.entry(p.split('\\').take(names).collect::<Vec<_>>().join("\\")).or_insert((0, p)).0 += 1;
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by_key(|g| std::cmp::Reverse(g.1.0));
        for (folder, (n, one)) in groups.iter().take(25) {
            println!("{n:>8} {folder}   e.g. {one}");
        }
    }
}
