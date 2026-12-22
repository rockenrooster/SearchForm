# Changelog

Each release's notes; the release workflow copies a version's section onto its GitHub release.

## 0.1.0.4

- The index takes a third less memory (250 MB less for 11.7 million files and folders) and a third less disk space
  (`index.db`: 370 MB instead of 530): each different name is stored once, and only one in four is different.
- Most searches take about half as long; paths from a drive on (`startwith:c:\windows\sys`), `dupe:` over everything
  and sorting by extension take a fifth or less.
- On DrivePool pools: whenever DrivePool put the first file of a folder on another of its disks, SearchForm read that
  whole folder again, with everything below it. With many files moving that was millions of entries an hour. Now it
  only looks at what is new: side by side for five minutes on a busy pool, 4% of one core instead of 18%.
- When a drive has to be read again at a start (its change journal no longer reaches back to the last time), a pool is
  read once, not once for each of its disks, and with less memory for that moment.
- The index is saved when Windows shuts down, so that the next start has less to catch up on, and with the fast
  indexing service otherwise once a day instead of every two hours: gigabytes less written to your disk every day.

New:
- F2 (or *Rename* in the right-click menu) renames the selected file or folder in the list.
- Folders never to index can be given by name: `node_modules` in *Tools > Options* leaves out every folder called so.
  *Exclude this folder from the index* in a folder's right-click menu adds that one.
- *Which pool disk is it on?* in the right-click menu of anything in a DrivePool pool.
- "Search here with SearchForm" in Explorer's right-click menu of folders and drives, if you turn it on in
  *Tools > Options* (`SearchForm.exe --in <folder>` does the same).

Also fixed:
- Sorted by extension, `.JPG` and `.jpg` files are together, in order of their names.
- If Windows refuses to delete or rename something (no access, a path too long), SearchForm says so.

## 0.1.0.3

- Updating from 0.1.0.0 or 0.1.0.1 works while SearchForm sits in the tray: Setup waits until it has saved its index
  and closed. Before, Setup could give up too early and leave SearchForm closed and not updated.
- Files that appear in folders you can't open (Store apps in `WindowsApps`, other users' profiles) show at once, as in
  Everything, if the fast indexing service is installed: it lists such a folder when something in it changes. Before,
  they showed only after the drive was read again. **Update the service in *Tools > Options*** for this (Windows asks
  for administrator approval once).
- The first start reads every drive once more, while the index stays searchable: files that versions before 0.1.0.2
  missed would never have shown otherwise. That takes seconds with the service and a few minutes without it.
- Memory goes back to its usual size after a drive was read again.

Searches read the way Everything 1.5 reads them, checked with 380 searches on the same files in both:
- Letters match with and without their accents: `uber` finds `über`, `lodz` finds `łódź`, `strasse` finds `straße`,
  in other alphabets too. *Search > Match Diacritics* (Ctrl+M), or `diacritics:` for one term, tells them apart.
- In a term with `\`, `*` and `?` stay within one folder's name, and `**` spans folders: `c:\work\*.txt` is the text
  files right in that folder, `c:\work\**.txt` all below it, `src*\*.rs` those in any folder named so. (Before, `*`
  spanned folders, and such a term had to be the whole path.) `c:` alone is everything on that drive.
- `ww:` (whole words) takes `_` as the end of a word: `ww:film` finds `film_2019.mkv`.
- `size:1kb` is every size shown as 1 KB (1,024 to 2,047 bytes), `size:=1kb` exactly that. `!=` and several values
  with `;` work for sizes, dates and numbers: `size:!=0`, `dm:2020;2024`.
- `dm:lastweek`, `dm:lastmonth`, `dm:last3days` count back from this moment, and `dm:>last2years` is older than that;
  `dm:prevweek`, `dm:thismonth`, `dm:next2months` are weeks and months of the calendar. Also `dm:june`, `dm:monday`,
  `dm:2024-05-31T14`, `dm:05/2024`, `dm:unknown`.
- `ext:tar.gz`, `ext:` (files without an extension) and `ext:do?x`; `.gitignore` is a file with one.
- `regex:` terms can hold `|`, `<` and `>`: `regex:^(a|b)`.
- New: `child:*.mkv` (folders with such a file in them), `childcount:0`, `childfilecount:>1000`, `childfoldercount:`;
  `path:len:>259` finds the paths that are too long for some programs.
- `*abc*def*` is 5 to 10 times faster, and paths with wildcards are matched name by name, not path by path.
- `dupe:` tells folders from files; `sizedupe:` finds folders and empty files too. `video:` no longer takes every
  `.bin` and `.ps` for a video.
- `AND`, `OR` and `NOT` are ordinary words now, as in Everything: `|` and `!` are the operators.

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
