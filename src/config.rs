//! Settings: `%APPDATA%\SearchForm\settings.ini`, plain `key = value` lines so the file can be read and fixed
//! by hand. Written to a temporary file that then replaces the old one, so a crash can't corrupt it.

use std::fs;
use std::path::PathBuf;

use searchform::engine::Options;
use searchform::index::sort::SortKey;
use searchform::win;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Closing the window keeps SearchForm in the tray (the index stays current and the hotkey works).
    pub run_in_background: bool,
    /// Global hotkey that shows the window: (MOD_* flags, virtual key); (0, 0) = none.
    pub hotkey: (u32, u32),
    pub check_updates: bool,
    /// The newest version already announced (each is announced once).
    pub announced_update: String,
    /// Answer Everything's IPC (es.exe, launchers) as the instance "SearchForm".
    pub everything_ipc: bool,
    pub match_case: bool,
    pub match_path: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub sort: SortKey,
    pub sort_desc: bool,
    /// Column widths at 100% scaling: name, path, size, date modified.
    pub widths: [i32; 4],
    /// x, y, width, height (physical pixels), maximized.
    pub window: Option<(i32, i32, i32, i32, bool)>,
    pub filter: usize,
    pub index: Options,
    /// Recent searches, newest first.
    pub history: Vec<String>,
    /// Saved searches: (name, search).
    pub bookmarks: Vec<(String, String)>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            run_in_background: true,
            hotkey: (0, 0),
            check_updates: true,
            announced_update: String::new(),
            everything_ipc: true,
            match_case: false,
            match_path: false,
            whole_word: false,
            regex: false,
            sort: SortKey::Name,
            sort_desc: false,
            widths: [260, 420, 90, 140],
            window: None,
            filter: 0,
            index: Options::default(),
            history: Vec::new(),
            bookmarks: Vec::new(),
        }
    }
}

fn path() -> PathBuf {
    win::data_dir().join("settings.ini")
}

fn list(v: &str) -> Vec<String> {
    v.split(';').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

fn flag(v: &str) -> bool {
    matches!(v.trim(), "1" | "true" | "yes" | "on")
}

impl Settings {
    pub fn load() -> Settings {
        Settings::parse(&fs::read_to_string(path()).unwrap_or_default())
    }

    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with(['#', ';', '[']) {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            match k {
                "run_in_background" => s.run_in_background = flag(v),
                "hotkey" => {
                    let mut p = v.split(',').map(|x| x.trim().parse::<u32>().unwrap_or(0));
                    s.hotkey = (p.next().unwrap_or(0), p.next().unwrap_or(0));
                }
                "check_updates" => s.check_updates = flag(v),
                "announced_update" => s.announced_update = v.into(),
                "everything_ipc" => s.everything_ipc = flag(v),
                "match_case" => s.match_case = flag(v),
                "match_path" => s.match_path = flag(v),
                "whole_word" => s.whole_word = flag(v),
                "regex" => s.regex = flag(v),
                "sort" => s.sort = SortKey::parse(v).unwrap_or(SortKey::Name),
                "sort_desc" => s.sort_desc = flag(v),
                "widths" => {
                    for (slot, w) in s.widths.iter_mut().zip(v.split(',')) {
                        if let Ok(w) = w.trim().parse::<i32>() {
                            *slot = w.clamp(30, 3000);
                        }
                    }
                }
                "window" => {
                    let p: Vec<i32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    if p.len() == 5 && p[2] > 200 && p[3] > 150 {
                        s.window = Some((p[0], p[1], p[2], p[3], p[4] != 0));
                    }
                }
                "filter" => s.filter = v.parse().unwrap_or(0),
                "skip" => s.index.skip = list(v),
                "folders" => s.index.folders = list(v),
                "exclude" => s.index.exclude = list(v),
                "removable" => s.index.removable = flag(v),
                "history" => s.history = v.split('\u{1f}').filter(|x| !x.is_empty()).map(String::from).take(50).collect(),
                "bookmark" => {
                    if let Some((name, search)) = v.split_once('\u{1f}') {
                        s.bookmarks.push((name.to_string(), search.to_string()));
                    }
                }
                _ => {}
            }
        }
        s
    }

    pub fn render(&self) -> String {
        let b = |x: bool| if x { "1" } else { "0" };
        let mut out = String::from("# SearchForm settings (plain text: key = value)\n");
        let mut put = |k: &str, v: String| out.push_str(&format!("{k} = {v}\n"));
        put("run_in_background", b(self.run_in_background).into());
        put("hotkey", format!("{},{}", self.hotkey.0, self.hotkey.1));
        put("check_updates", b(self.check_updates).into());
        put("announced_update", self.announced_update.clone());
        put("everything_ipc", b(self.everything_ipc).into());
        put("match_case", b(self.match_case).into());
        put("match_path", b(self.match_path).into());
        put("whole_word", b(self.whole_word).into());
        put("regex", b(self.regex).into());
        put("sort", self.sort.label().into());
        put("sort_desc", b(self.sort_desc).into());
        put("widths", self.widths.iter().map(|w| w.to_string()).collect::<Vec<_>>().join(","));
        if let Some((x, y, w, h, m)) = self.window {
            put("window", format!("{x},{y},{w},{h},{}", m as i32));
        }
        put("filter", self.filter.to_string());
        put("skip", self.index.skip.join(";"));
        put("folders", self.index.folders.join(";"));
        put("exclude", self.index.exclude.join(";"));
        put("removable", b(self.index.removable).into());
        put("history", self.history.join("\u{1f}"));
        for (name, search) in &self.bookmarks {
            put("bookmark", format!("{name}\u{1f}{search}"));
        }
        out
    }

    pub fn save(&self) {
        let p = path();
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        let tmp = p.with_extension("ini.tmp");
        if fs::write(&tmp, self.render()).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut s = Settings {
            hotkey: (3, 0x20),
            sort: SortKey::Mtime,
            sort_desc: true,
            widths: [100, 200, 80, 120],
            window: Some((10, 20, 900, 600, false)),
            history: vec!["foo bar".into(), "ext:jpg".into()],
            bookmarks: vec![("Pictures".into(), "pic: size:>1mb".into()), ("x".into(), "a|b".into())],
            ..Default::default()
        };
        s.index.skip = vec!["E:".into()];
        s.index.exclude = vec![r"C:\Windows\WinSxS".into(), r"D:\tmp".into()];
        assert_eq!(Settings::parse(&s.render()), s);
        assert_eq!(Settings::parse("garbage\nsort = nonsense\nwidths = x"), Settings::default());
    }
}
