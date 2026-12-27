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

- **StableBit DrivePool pools, done properly.** A pool is found by itself, read through its member disks (10 times
  faster than listing the pool itself) and kept current through the members' change journals, which the pool itself
  doesn't have. A file DrivePool keeps on two disks shows once, under the pool's drive letter.
- **Faster searches.** Each different name is stored once (only one in four is) and all of them are searched in one
  SIMD scan, on every core, instead of a call per name; presorted results; later terms of an AND checked only against
  what the first term found, and a folder's path walked down from its drive. On the PC it was built on (11.2
  million files and folders, Ryzen 9 5950X), the same 16 searches through the same IPC took **197 ms in SearchForm
  and 585 ms in Everything 1.5a** (3 times faster, faster in 15 of the 16; table below).
- **No administrator rights needed.** Without them, the first index lists folders (minutes on a big system drive,
  once); after that the index is saved and the change journals, which any user may read, keep it current, also while
  SearchForm wasn't running. The optional fast indexing service reads each drive's MFT instead (seconds: 11.2
  million entries in 14 seconds on the PC it was built on).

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
| `!tmp` | names without `tmp` |
| `<a\|b> c` | groups |
| `"my file"` | a phrase with a space |
| `uber` | `uber`, `Über`, `über`: in either case, with or without accents |
| `*.mp3`, `IMG_????.jpg` | wildcards; a term with a wildcard matches the whole name |
| `c:\users\ *.lnk` | a term with `\` matches the full path: shortcuts anywhere under `C:\Users` |
| `c:\work\*.txt`, `src*\**.rs` | in paths, `*` stays within one folder's name and `**` spans folders |
| `ext:jpg;png` | by extension (`ext:` alone: none) |
| `size:>1gb`, `size:1mb..10mb`, `size:huge` | by size, folders by their total size (`empty`, `tiny`, `small`, `medium`, `large`, `huge`, `gigantic`) |
| `dm:today`, `dm:last3days`, `dm:prevweek`, `dm:2024-05`, `dc:>2024-01-01` | by date modified / created (`last` counts back from now, `prev` `this` `next` are calendar days, weeks, months, years) |
| `attrib:H`, `attrib:!R` | by attributes (R H S D A C E ...) |
| `parent:c:\windows`, `ancestor:c:\windows` | directly in that folder; in it or any folder below |
| `parentname:src`, `ancestorname:temp`, `location:\users\` | by the name of the folder it is in, of any folder above, by that folder's path |
| `startwith:read`, `endwith:.log`, `wfn:desktop.ini` | name starts with, ends with, is |
| `name:a`, `stem:a`, `prefix:cat`, `suffix:cat` | in the name only (also with *Match path* on), without its extension, at the start or the end of a word |
| `len:>100`, `path:len:>259`, `depth:2`, `empty:`, `root:` | name length, path length, folder depth, empty folders, drives |
| `child:*.mkv`, `childcount:>100` | folders by what is right in them (also `childfilecount:`, `childfoldercount:`) |
| `dupe:`, `sizedupe:`, `dupe:name;size` | entries whose name (size, both) another result shares: `ext:mp3 dupe:` finds duplicated songs. Also by `dm`, `dc`, `ext` and `attrib`; `unique:` finds those that share it with none |
| `file:`, `folder:` | files only, folders only |
| `audio:`, `video:`, `pic:`, `doc:`, `zip:`, `exe:` | kinds of files (also the filter button) |
| `case:`, `path:`, `ww:`, `diacritics:`, `regex:` | match case, full path, whole words, accents, regular expression for one term (also `case:<a\|b>`) |

Functions can be written with hyphens too, as in Everything: `date-modified:`, `child-count:`. The status line says so if
there is no function of a name.

The toggles next to the search box (and *Search* menu) set Match case (Ctrl+I), Whole word (Ctrl+B), Match path
(Ctrl+U) and Regex (Ctrl+R) for the whole search; *Search* also has Match diacritics (Ctrl+M).

| Key | |
|---|---|
| Enter / double-click | Open |
| Ctrl+Enter | Open the folder, with the file selected |
| Ctrl+C, Ctrl+X | Copy or cut the files, to paste them in Explorer |
| Ctrl+Shift+C | Copy their full paths |
| F2 | Rename |
| Delete / Shift+Delete | Move to the Recycle Bin (Windows asks first if its Recycle Bin is set to) / delete for good (it always asks) |
| Alt+Enter | Properties |
| Tab | From the search box to the list and back; F3, Ctrl+F or Alt+D: to the search box |
| Ctrl+H, Alt+Down | Recent searches |
| Ctrl+1 2 3 4 6 7 8 | Sort by name, path, size, extension, date modified, date created, attributes (again: the other way round) |
| Ctrl++ / Ctrl+- / Ctrl+0, Ctrl+wheel | Larger, smaller, normal text |
| Ctrl+T | Always on top |
| Right-click | Explorer's context menu, with SearchForm's own items on top |
| Drag | Drag the files out (to Explorer, an editor, a chat...) |
| Ctrl+S | Export the results (Everything File List `.efu`, CSV, or full paths) |
| Ctrl+D | Bookmark the search; *Bookmarks* lists them |
| Esc | Clear the search; again to hide the window |

A double-click in the *Path* column opens the file's folder; one on the line between two column titles makes the column fit.

*Tools > Options* has the folders never to index: paths, or just a name (`node_modules`, `.git`) for all folders called
so; a right-click on a folder in the results adds it there. It also puts "Search here with SearchForm" in Explorer's
right-click menu of folders and drives.

Files on a drive that isn't connected are still found, in a lighter grey. *Tools > Options* lists such drives: untick one
to take its files out of the index. (Mounted images and other NTFS drives without a change journal leave it when they go.)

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
   the pool's view, under its drive letter;
4. tells which of the disks a file is really on (right-click, *Which pool disk is it on?*).

On the PC this was built on, the 7.1-million-entry pool `D:` is read in 14 seconds through its members' MFTs (with
the service), in about 25 seconds by listing its members' folders (without it) and in 137-160 seconds by listing the
pool itself.

## Speed

The same searches, sent to both programs the same way (Everything's IPC, QUERY2, first 100 results sorted by name),
5 runs each after a warm-up, median, on 11.2 million files and folders (C: plus two DrivePool pools), Ryzen 9 5950X,
64 GB, with the PC in normal use. Both read the drives' MFT through their services and ran in the tray (SearchForm at
idle priority). Everything counts about 140,000 more entries, all of them folders on the pools: it lists some pool
folders more than once (apparently once per member disk holding part of them), while SearchForm counts the pools as
Explorer shows them (checked by listing the pools).

| Search | Everything 1.5a | SearchForm | |
|---|---:|---:|---:|
| `notepad` | 23.3 ms | 9.2 ms | 2.5x |
| `exe` | 24.6 ms | 12.3 ms | 2.0x |
| `*.mp4` | 22.6 ms | 9.4 ms | 2.4x |
| `ext:jpg;png` | 22.5 ms | 16.7 ms | 1.3x |
| `windows\system32` | 40.9 ms | 21.1 ms | 1.9x |
| `size:>1gb` | 22.8 ms | 5.1 ms | 4.5x |
| `dm:today` | 26.0 ms | 8.3 ms | 3.1x |
| `foo bar` | 24.0 ms | 9.2 ms | 2.6x |
| `a` (6.5 million results) | 39.5 ms | 18.6 ms | 2.1x |
| *(empty: everything)* | 0.3 ms | 1.1 ms | 0.3x |
| `!e` | 34.7 ms | 16.7 ms | 2.1x |
| `regex:^[0-9]+\.txt$` | 190.5 ms | 9.3 ms | 20.4x |
| `readme\|license` | 34.1 ms | 21.7 ms | 1.6x |
| `C:\Users\ *.lnk` | 25.1 ms | 11.0 ms | 2.3x |
| `wfn:desktop.ini` | 23.2 ms | 9.4 ms | 2.5x |
| `*abc*def*` | 31.4 ms | 17.6 ms | 1.8x |
| **All 16** | **585 ms** | **197 ms** | **3.0x** |

The one search Everything wins is the empty one (everything there is): Everything hands over its sorted list as it
is, SearchForm keeps its own current every two seconds while you search and sorts in what changed since (1 ms when
little changed, up to about 30 ms while a drive keeps changing). Run it yourself with both programs open:
`cargo run --release --example bench`.

The table is from SearchForm 0.1.0.0. Since 0.1.0.4, which stores each different name once, most of these searches take
about half as long.

## Files and uninstalling

- The installer puts SearchForm in `%LOCALAPPDATA%\Programs\SearchForm`; the service (if chosen) in
  `%ProgramFiles%\SearchForm`. Uninstall from Windows' *Apps* settings (it removes the service and the index; your
  settings stay).
- `%APPDATA%\SearchForm\settings.ini`: options, history and bookmarks, plain text. `searchform.log` beside it.
- `%LOCALAPPDATA%\SearchForm\index.db`: the saved index with each drive's journal position, so a start is one read
  (about 32 bytes per file and folder: 370 MB for 11.7 million, loaded in about a second) plus whatever changed
  meanwhile. It is saved when SearchForm exits, when Windows shuts down and once a day (every two hours without the
  service, which can read the drives again in seconds).

<details>
<summary><b>How it stays out of the way</b></summary>

- In the tray it runs at idle CPU priority with background I/O and memory priority (programs it opens start at normal
  priority); while its window is on screen, at normal priority, so searching stays instant under load.
- The index is about 42 bytes per file and folder in memory (11.7 million: about 490 MB; Everything 1.5a used about
  1 GB for the same drives): each different name once, sizes and dates in 4 bytes, attributes in 1, each sort order
  in 3. What a folder holds follows it, so that takes next to nothing.
- One thread changes the index; searches run in parallel on every core and never wait for a scan.
- While nobody searches, changed folders are looked at every few seconds, each once. The window searches again when files
  change only as long as it can be seen: not minimized, behind others, on another desktop or behind the lock screen. On a
  busy PC with 10.7 million files and folders that costs 0.3 seconds of one core a minute in the tray, and 1 second with
  the window open behind others.
- Changes are read from the drives' USN change journals (the unprivileged read any user may do) and the changed
  folders listed again, in batches; drives without a journal (FAT, exFAT, ReFS, network shares, folders you add) are
  watched with `ReadDirectoryChangesW`. A journal that was reset or overrun means that drive is read again: at once the
  first time, then at most once a minute and a twentieth of the time.
- Single instance; starting it again shows the window. Explorer restarts bring the tray icon back.

</details>

<details>
<summary><b>The fast indexing service</b></summary>

Reading a drive's master file table needs a handle to the volume, which only administrators get. Like Everything,
SearchForm can install a small service (the same exe, copied to `%ProgramFiles%\SearchForm`, where only
administrators can change it, since it runs as LocalSystem). When SearchForm asks, over a local pipe that only
interactive users can open, it tells the names, sizes, dates and attributes of what is on a volume (from its MFT) or in
one folder you can't open yourself, so that changes there show too, and nothing else. Install or remove it in
*Tools > Options*. It runs at the lowest priority and does nothing between requests.

Without it SearchForm lists folders: slower the first time, and folders a standard user can't open (other users'
profiles, `WindowsApps`) aren't indexed.

</details>

<details>
<summary><b>Command line</b></summary>

| | |
|---|---|
| `--search <text>` / `-s <text>` | Open with this search |
| `--in <folder>` | Open with a search in this folder |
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
.\scripts\verify.ps1            # those, the build, and random changes to real folders, at the same time
.\build.ps1 -NoIncrement        # artifacts\: SearchForm.exe, SearchForm-Setup.exe, the signed manifest
.\release.ps1                   # next version: tests, builds, commits, tags v<version>, pushes (notes: CHANGELOG.md)
scripts\make-icon.ps1 -Preview  # redraw assets\SearchForm.ico
cargo run --release --example probe -- engine <scratch.db> "query"   # index this PC and time searches
cargo run --release --example bench                                  # SearchForm vs Everything, through IPC
```

The MFT reader is tested on a real NTFS image: `scripts/make-ntfs-image.sh` makes one in WSL (ntfs-3g), then
`SEARCHFORM_NTFS_IMAGE=<img> SEARCHFORM_NTFS_EXPECT=<img>.expect cargo test mft`.

</details>
