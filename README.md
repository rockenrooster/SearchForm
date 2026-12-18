<p align="center">
  <img src="docs/images/icon.png" width="96" alt="SearchForm">
</p>

<h1 align="center">SearchForm</h1>

<p align="center">
  <b>Every file on every drive, found as you type.</b><br>
  An Everything-style file name search for Windows, written in Rust, that also understands StableBit DrivePool pools.
</p>

<p align="center">
  <a href="https://github.com/rockenrooster/SearchForm/releases/latest"><img alt="Download the latest release" src="https://img.shields.io/github/v/release/rockenrooster/SearchForm?label=download&color=2563eb"></a>
  <img alt="Windows 10 and 11" src="https://img.shields.io/badge/Windows-10%20%7C%2011-3b9bf5">
  <a href="LICENSE"><img alt="License" src="https://img.shields.io/github/license/rockenrooster/SearchForm?color=14b8a6"></a>
</p>

SearchForm keeps an index of the name, folder, size and dates of every file and folder on your drives, and searches it
as you type: ten million files take a few milliseconds. It speaks the search syntax of voidtools'
[Everything](https://www.voidtools.com/) (wildcards, `|` `!` `< >`, `ext:`, `size:`, `dm:`, `path:`, `regex:`...), keeps
the index current from the drives' change journals, and answers Everything's IPC, so `es.exe` and launchers built for
Everything can search it too.

What it adds:

- **StableBit DrivePool pools, done properly.** A pool is found by itself, read through its member disks (about 30
  times faster than through the pool) and kept current through the members' change journals, which the pool itself
  doesn't have. A file DrivePool keeps on two disks shows once, under the pool's drive letter.
- **Faster searches.** One SIMD scan over all names at once, on every core, instead of a call per name; presorted
  results; later terms of an AND checked only against what the first term found. On the PC it was built on (10.9
  million files, Ryzen 9 5950X), the same 16 searches through the same IPC took **330 ms in SearchForm and 784 ms in
  Everything 1.5a** (2.4 times faster, faster in 15 of the 16; table below).
- **No administrator rights needed.** Without them, the first index lists folders (minutes on a big system drive,
  once); after that the index is saved and the change journals, which any user may read, keep it current, also while
  SearchForm wasn't running. The optional fast indexing service reads each drive's MFT instead (seconds).

## Get started

1. Download **`SearchForm-Setup.exe`** from the [latest release](https://github.com/rockenrooster/SearchForm/releases/latest)
   and run it. It installs for your user only. Leave *Install the fast indexing service* ticked for the fast first
   index (Windows asks for administrator approval once).
2. SearchForm opens and indexes your fixed drives and pools; the status line shows the progress. Type to search.
3. It stays in the tray when closed, keeping the index current. Set a hotkey in *Tools > Options* to bring it up.

> Windows may say "Windows protected your PC" the first time, because the files are not signed with a paid
> certificate. Click **More info**, then **Run anyway**.

Needs Windows 10 (version 1809) or later, 64-bit.

## Searching

| Search | Finds |
|---|---|
| `report 2024` | names with both `report` and `2024` |
| `jpg\|png` | either; `\|` binds tighter than a space: `photo jpg\|png` is photo AND (jpg OR png) |
| `!tmp`, `NOT tmp` | names without `tmp` |
| `<a\|b> c` | groups |
| `"my file"` | a phrase with a space |
| `*.mp3`, `IMG_????.jpg` | wildcards; a term with a wildcard matches the whole name |
| `c:\users\ *.lnk` | a term with `\` matches the full path: shortcuts anywhere under `C:\Users` |
| `ext:jpg;png` | by extension |
| `size:>1gb`, `size:1mb..10mb`, `size:huge` | by size, folders by their total size (`empty`, `tiny`, `small`, `medium`, `large`, `huge`, `gigantic`) |
| `dm:today`, `dm:lastweek`, `dm:2024-05`, `dm:last3days`, `dc:>2024-01-01` | by date modified / created |
| `attrib:H`, `attrib:!R` | by attributes (R H S D A C E ...) |
| `parent:c:\windows` | directly in that folder |
| `startwith:read`, `endwith:.log`, `wfn:desktop.ini` | name starts with, ends with, is |
| `len:>100`, `depth:2`, `empty:`, `root:` | name length, folder depth, empty folders, drives |
| `dupe:`, `sizedupe:` | entries whose name (or size) another result shares: `ext:mp3 dupe:` finds duplicated songs |
| `file:`, `folder:` | files only, folders only |
| `audio:`, `video:`, `pic:`, `doc:`, `zip:`, `exe:` | kinds of files (also the filter button) |
| `case:`, `path:`, `ww:`, `regex:` | match case, full path, whole words, regular expression for one term (also `case:<a\|b>`) |

The toggles next to the search box (and *Search* menu) set Match case (Ctrl+I), Whole word (Ctrl+B), Match path
(Ctrl+U) and Regex (Ctrl+R) for the whole search.

| Key | |
|---|---|
| Enter / double-click | Open |
| Ctrl+Enter | Open the folder, with the file selected |
| Ctrl+C / Ctrl+Shift+C | Copy the files / copy their full paths |
| Delete | Move to the Recycle Bin (Windows asks first) |
| Alt+Enter | Properties |
| Right-click | Explorer's context menu, with SearchForm's own items on top |
| Drag | Drag the files out (to Explorer, an editor, a chat...) |
| Ctrl+S | Export the results (Everything File List `.efu`, CSV, or full paths) |
| Ctrl+D | Bookmark the search; *Bookmarks* lists them |
| Esc | Clear the search; again to hide the window |

## StableBit DrivePool

A DrivePool pool looks like an NTFS drive, but it has no change journal, its file IDs change on rename, and listing
its folders goes through DrivePool's driver. Its files really live on the member disks, in a hidden
`PoolPart.<guid>` folder at each member's root. SearchForm:

1. finds the pools (the pool drive's disk is a `COVECUBE CoveFsDisk`) and their members (the disks with `PoolPart.*`
   folders whose contents the pool shows), with no setup;
2. reads every member at the same time, through its MFT when the service is installed, and joins them: folders
   present on several disks become one, a file DrivePool duplicates shows once (the newest copy), DrivePool's own
   `.covefs` folder doesn't show;
3. follows each member's change journal and lists changed folders again through the pool, so what you see is always
   the pool's view, under its drive letter.

On the PC this was built on, the 6.8-million-file pool `D:` is read in 24 seconds through its members and 137-160
seconds through the pool, without the service.

## Speed

The same searches, sent to both programs the same way (Everything's IPC, QUERY2, first 100 results sorted by name),
5 runs each after a warm-up, median, on 10.9 million files (C: plus two DrivePool pools), Ryzen 9 5950X, 64 GB, with
the PC in normal use. Everything 1.5a has its service installed; SearchForm was listing folders (no service), so it
sees a few hundred thousand fewer files (folders a standard user can't open).

| Search | Everything 1.5a | SearchForm | |
|---|---:|---:|---:|
| `notepad` | 33.7 ms | 13.7 ms | 2.5x |
| `exe` | 36.3 ms | 18.9 ms | 1.9x |
| `*.mp4` | 32.3 ms | 14.4 ms | 2.2x |
| `ext:jpg;png` | 31.7 ms | 22.5 ms | 1.4x |
| `windows\system32` | 59.9 ms | 30.1 ms | 2.0x |
| `size:>1gb` | 32.5 ms | 9.1 ms | 3.6x |
| `dm:today` | 39.6 ms | 13.2 ms | 3.0x |
| `foo bar` | 32.8 ms | 13.7 ms | 2.4x |
| `a` (6.4 million results) | 79.1 ms | 37.9 ms | 2.1x |
| *(empty: everything)* | 0.7 ms | 28.5 ms | 0.02x |
| `!e` | 62.4 ms | 30.6 ms | 2.0x |
| `regex:^[0-9]+\.txt$` | 193.0 ms | 14.2 ms | 13.6x |
| `readme\|license` | 43.1 ms | 33.9 ms | 1.3x |
| `C:\Users\ *.lnk` | 35.8 ms | 15.5 ms | 2.3x |
| `wfn:desktop.ini` | 34.0 ms | 14.2 ms | 2.4x |
| `*abc*def*` | 37.2 ms | 20.0 ms | 1.9x |
| **All 16** | **784 ms** | **330 ms** | **2.4x** |

The one search Everything wins is the empty one while files keep changing: Everything keeps its sorted list current
on every change, SearchForm sorts the changes into it per search (and folds them in every two seconds while you
search, which keeps a background SearchForm almost idle). With no files changing it is the sorted list itself
(0.7 ms). Run it yourself with both programs open: `cargo run --release --example bench`.

## Files and uninstalling

- The installer puts SearchForm in `%LOCALAPPDATA%\Programs\SearchForm`; the service (if chosen) in
  `%ProgramFiles%\SearchForm`. Uninstall from Windows' *Apps* settings (it removes the service and the index; your
  settings stay).
- `%APPDATA%\SearchForm\settings.ini`: options, history and bookmarks, plain text. `searchform.log` beside it.
- `%LOCALAPPDATA%\SearchForm\index.db`: the saved index with each drive's journal position, so a start is one read
  (about 2 seconds for 10 million files) plus whatever changed meanwhile.

<details>
<summary><b>How it stays out of the way</b></summary>

- In the tray it runs at idle CPU priority with background I/O and memory priority (programs it opens start at normal
  priority); while its window is on screen, at normal priority, so searching stays instant under load.
- The index is about 90 bytes per file and folder in memory (10.9 million: about 1 GB, Everything 1.5a uses about the
  same for the same drives).
- One thread changes the index; searches run in parallel on every core and never wait for a scan.
- Changes are read from the drives' USN change journals (the unprivileged read any user may do) and the changed
  folders listed again, in batches; drives without a journal (FAT, exFAT, network shares, folders you add) are
  watched with `ReadDirectoryChangesW`. A journal that was reset or overrun means that drive is read again.
- Single instance; starting it again shows the window. Explorer restarts bring the tray icon back.

</details>

<details>
<summary><b>The fast indexing service</b></summary>

Reading a drive's master file table needs a handle to the volume, which only administrators get. Like Everything,
SearchForm can install a small service (the same exe, copied to `%ProgramFiles%\SearchForm`, where only
administrators can change it, since it runs as LocalSystem). It reads one whole volume's MFT when SearchForm asks,
over a local pipe that only interactive users can open, and nothing else. Install or remove it in *Tools > Options*.
It runs at the lowest priority and does nothing between requests.

Without it SearchForm lists folders: slower the first time, and folders a standard user can't open (other users'
profiles, `WindowsApps`) aren't indexed.

</details>

<details>
<summary><b>Command line</b></summary>

| | |
|---|---|
| `--search <text>` / `-s <text>` | Open with this search |
| `--autostart` | Start in the tray (the start-up entry uses it) |
| `--quit` | Ask the running SearchForm to exit (and wait) |
| `--diag [file]` | Write what SearchForm sees (volumes, pools, plan, saved index) to a text file |
| `--install-service`, `--uninstall-service` | The fast indexing service (run elevated) |
| `--self-check` | Exit 0 if the update signature check works (the build runs it) |

`SEARCHFORM_DATA=<folder>` keeps settings, log and index in that folder (test instances).
`SEARCHFORM_FAKE_UPDATE=9.9.9.9` pretends an update was found. `es.exe -instance SearchForm` searches SearchForm.

</details>

<details>
<summary><b>Build from source</b></summary>

Requirements: Windows 10 or 11 x64, Rust (the version in `rust-toolchain.toml`), Visual Studio Build Tools with the
Windows SDK, PowerShell 7, and Inno Setup 6 for the installer.

```powershell
cargo test; cargo clippy -- -D warnings
.\build.ps1 -NoIncrement        # artifacts\: SearchForm.exe, SearchForm-Setup.exe, the signed manifest
.\release.ps1                   # next version: tests, builds, commits, tags v<version>, pushes (notes: CHANGELOG.md)
scripts\make-icon.ps1 -Preview  # redraw assets\SearchForm.ico
cargo run --release --example probe -- engine <scratch.db> "query"   # index this PC and time searches
cargo run --release --example bench                                  # SearchForm vs Everything, through IPC
```

The MFT reader is tested on a real NTFS image: `scripts/make-ntfs-image.sh` makes one in WSL (ntfs-3g), then
`SEARCHFORM_NTFS_IMAGE=<img> SEARCHFORM_NTFS_EXPECT=<img>.expect cargo test mft`.

</details>
