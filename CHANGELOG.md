# Changelog

Each release's notes; the release workflow copies a version's section onto its GitHub release.

## 0.1.0.1

- In the tray SearchForm uses Windows' background mode, like the other background apps here (idle CPU, very low I/O
  and memory priority), without the 32 MB limit on memory in use that background mode adds, so the index stays in
  memory and searches stay fast.

## 0.1.0.0

- First release: an Everything-style index of every file and folder on the fixed drives, searched as you type, with
  Everything's search syntax (wildcards, `|` `!` `< >`, quotes, `ext:` `size:` `dm:` `dc:` `attrib:` `parent:`
  `path:` `case:` `ww:` `wfn:` `regex:` `file:` `folder:` `len:` `depth:` `empty:` `root:` `dupe:` `sizedupe:`,
  the file-kind macros); folders have their total size, and cloud folders (OneDrive) are indexed like any other.
- StableBit DrivePool pools found automatically, read through their member disks and kept current through the
  members' change journals; duplicated files show once.
- Kept current from the drives' USN change journals without administrator rights, also across restarts; drives
  without a journal are watched for changes.
- The optional fast indexing service reads drives' MFT (seconds instead of minutes for a first index).
- Menu bar like Everything's (File, Edit, View, Search, Bookmarks, Tools, Help), Explorer's context menu, drag and
  drop, copy, Recycle Bin, Properties, export to `.efu`/CSV/text, bookmarks and recent searches, tray icon, hotkey.
- Columns: Name, Path, Size, Extension, Date Modified, Date Created, Attributes (View > Columns or right-click the
  header; drag to reorder); sort by any of them.
- Answers Everything's IPC (`es.exe -instance SearchForm`, launchers).
- Signed updates from GitHub releases.
