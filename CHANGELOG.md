# Changelog

Each release's notes; the release workflow copies a version's section onto its GitHub release.

## 0.1.0.5

- SearchForm takes much less processor time while nobody uses it: half in the tray, a ninth with its window open behind
  others (measured side by side on a busy PC with 10.7 million files and folders: 0.25 seconds of one core a minute
  instead of 0.53, and 0.9 instead of 8). It looks at changed folders less often while nobody searches, and opens each
  only once; the window doesn't search again while it is minimized, behind others, on another desktop or behind the lock
  screen.
- Drives that come and go:
  - Another drive at a letter that one had before (a USB stick, a mounted image) is read. If it had no change journal,
    SearchForm took it for the first one and showed that one's files until its next start.
  - A mounted image leaves the index when it goes. Other drives keep their files in it while they aren't connected: these
    are lighter in the list now, and opening one says why that can't be. ***Tools > Options* lists such drives; untick one
    to take its files out of the index.** Before, nothing could.
  - A drive that vanishes while it is read, or a DrivePool pool that loses a disk for a moment, doesn't lose its files.
- A drive without a change journal that is written to all the time was read again and again without a pause, and the whole
  index saved after each time. Now it is read again once a minute at most, less often if that takes long, and the index is
  saved every quarter of an hour at most.
- **Updating SearchForm no longer asks you to update the fast indexing service as well**, unless the service itself has
  changed. (It hasn't this time.)

New in the window:
- Tab goes from the search box to the list and back. Ctrl+X cuts files, Shift+Delete deletes them for good, Ctrl+1 to 8
  sort, Ctrl+T keeps the window on top, Ctrl++ and Ctrl+- (or Ctrl and the wheel) change the size of the text, Ctrl+H lists
  recent searches: Everything's keys. The README and the menus have all of them.
- The keyboard stays where it was. After Windows had asked something, or a look at another window, it was always back in
  the search box, so that the next Delete or arrow key went there.
- The row under the mouse is highlighted, and what is selected shows whether the keyboard is in the list. A name or path
  that doesn't fit shows whole when the mouse rests on it. A double-click in the *Path* column opens the file's folder; one
  on the line between two column titles makes the column fit. What a `regex:` matches is bold too.
- *Tools > Options* can be used with the keyboard alone. Screen readers get every column of the list.

New in searches, as in Everything 1.5:
- `name:`, `stem:` (without the extension), `prefix:` and `suffix:` (at the start or end of a word); `parentname:`,
  `ancestorname:` and `location:` for the folders a file is in; `ancestor:c:\work` for everything below a folder.
- `dupe:name;size` finds what has the same name and size (also `dm`, `dc`, `ext`, `attrib`), `unique:` what shares its name
  with no other result.
- Functions can be written with hyphens (`date-modified:`, `child-count:`). If there is no function of a name, the status
  line says so.
- `len:` counts as Windows does: an emoji is two characters.

Also fixed:
- A function at the end of a group works: `<jpg dupe:>|mp4`. It found nothing before, because the `>` was read as part of
  the function.
- What you type doesn't wait for a search that the window is just repeating because files have changed.
- When SearchForm tidied up its index (at most every two hours, or after reading a drive) while files were selected, other
  files could be selected after that. Now none are.
- A program that asked SearchForm something through Everything's IPC and then hung kept it from answering others, and from
  closing: the index wasn't saved, and an update couldn't go on.
- After a power cut right after a change of the options, all of them could be lost, with the bookmarks.
- With over 100,000 files selected, their size was shown as 0 KB. The two texts of the status line no longer overlap in a
  small window.
- The window keeps its place if the taskbar is at the top or left of the screen, is maximized again if it was closed while
  minimized, and can't be made too small on displays with a high resolution.
- If SearchForm stops following files after an error, it says so. Until now it only stopped.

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
