# Changelog

Each release's notes; the release workflow copies a version's section onto its GitHub release.

## 0.1.0.2

- The index takes a fifth less memory (200 MB less for 11.6 million files and folders) and a third less disk space
  (`index.db`: 520 MB instead of 800): sizes and dates in 4 bytes each, attributes in 1, the sort orders in 3 bytes
  per entry, and names in the file stored by what changes from the one before. The first start converts the index of
  an earlier version.
- Searching by size, date, attributes or extension is 1.2 to 3 times faster, and loading the index at a start 1.4
  times.
- The first file made or changed after a start no longer holds searches up for a moment, and neither does reading a
  whole drive again.

Indexing:
- A folder at the top of a drive with an accent or a letter of another alphabet at a certain place in its name (such
  as `Fotografías`) stopped all indexing at every start; such names could also break searching for a folder.
- Files changed while a drive is being read, in a read cut short by closing SearchForm, or on a network or exFAT
  folder while SearchForm wasn't running, could be missing for good. They show now.
- Emptying a folder of tens of thousands of files no longer freezes searching.
- A folder that another one took the name of shows that one's files; a file replaced while a drive is read shows once.
- Drives that come or go while SearchForm runs are noticed (a USB disk, a new disk in a pool), changes made to one on
  another PC are found when it is back, and SearchForm no longer keeps a USB disk from being ejected.
- DrivePool disks that keep a drive letter are no longer indexed twice; with two pools that have folders of the same
  names, each disk is counted to the pool its files are in.
- Options apply at once to what is indexed: an excluded folder goes, one no longer excluded comes back, a drive
  unticked while it is read stays out. A folder on a drive that is indexed anyway isn't indexed a second time.
- A network folder that is offline keeps its files in the index and is tried again; the status line says so.
- The memory of a drive's old copy is given back when the drive has been read again, not at the next start.
- NTFS disks with 4K sectors are read through their MFT too. ReFS drives are watched for changes.

Searching:
- `ww:` (whole words) with `wfn:`, `startwith:` and `endwith:`, and with text such as `(2019)`; `\z` and `\A` in
  `regex:`; `[^.]*`-like expressions no longer add a few wrong files; `/` in a `path:regex:`.
- Full paths of folders added in Options (`\\nas\media\movies`) are found, and `parent:` ignores case in every script.
- `dupe:` with a filter button compares only what the filter shows; `jpg||png` no longer lists everything; a page
  break pasted into the search no longer hangs.
- Tools that ask through Everything's interface get an empty answer, not an error, while a search isn't complete yet.

Window:
- Comes back whole after it was minimized; a click on the tray icon shows it (and no longer hides it again); one
  context menu instead of two; on a monitor that is gone, it opens on one that is there.
- Enter acts on what is typed, not on an earlier search's results; Alt+Enter in the search box shows Properties; a
  double-click never opens what moved under the pointer; selections of over 1,000 files are kept when the results
  change.
- Files open in their own folder, as from Explorer, and ask what to open them with if nothing is set. Delete never
  works on whole drives.
- Settings are saved when SearchForm is hidden and when Windows shuts down; folders with `;` in their names are kept.
- Options stays on screen, and an export of millions of results no longer freezes the window.

Updates and setup:
- An update starts only once SearchForm has closed, so a slow disk can't make it fail. The portable exe opens the
  download page instead of installing a second SearchForm.
- Uninstalling removes the fast indexing service (an earlier first install left it behind). Running Setup again
  applies what is ticked in it.
- The fast indexing service answers at most eight requests at once, and no other program can answer in its place. If
  an earlier version installed it, Options offers to update it (Windows asks for administrator approval once).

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
