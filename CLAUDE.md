# SearchForm: notes for agents

Everything-style file name search in Rust (README.md says what it does and why). The engine is a library (`src/lib.rs`);
the window, tray, service and updater are the binary (`src/main.rs`).

## Map

- `src/index/`: the in-memory index. Entries up to `names.base()` were laid out by the last compaction (depth first,
  children by name: `Kids` reads the tree off that order, and it is the Path order); those after it, the tail, are
  appended and linked. `mod.rs`: narrow columns read through `size()`/`attr()`, dates as seconds since 1970
  (`secs`/`filetime`), folder sizes, `compacted`/`wasteful`. `names.rs`: the base's names once each, in name order
  (which gives the Name order), and the tail's as they come; names are `\n`-separated WTF-8. `sort.rs`: presorted orders
  (3-byte ids), their per-query merge and `fold`. `store.rs`: `index.db`, format 5; it reads 1 to 4 too, keep doing
  that for every released format (before 4, every drive is read once more). `letters.rs`: letters that count as
  others (`uber` finds `über`); the names with such letters are kept a second time, folded, in each `List`.
- `src/search/`: the syntax (`mod.rs`), values of `size:`/`dm:` (`values.rs`), the SIMD needle (`simd.rs`), and
  evaluation (`eval.rs`: compile, bulk scans of the different names and then the entries that have them, column scans
  (`Bits::of`), per-candidate filtering for AND; a path is matched name by name, from its drive down if it starts
  with one, never built for all entries). The test `a_base_and_a_tail_are_one_index` holds all of it against an
  index never laid out: add every new kind of search to its list, and to those of `random_searches`. `answers.rs` holds
  the answers of 420 searches (`tests/searches.txt`, on the files of `examples/shared/files.rs`): how those that are meant
  to change are written again is said there.
- `src/fs/`: volumes and DrivePool pools (`volumes.rs`), folder listing and parallel walk and pool merge (`scan.rs`),
  the MFT reader plus the service's wire format (`mft.rs`), unprivileged USN journal reads (`journal.rs`),
  `ReadDirectoryChangesW` (`watch.rs`).
- `src/engine.rs`: the running index: load, plan roots, index (MFT, service, or walk), journal watchers, folder
  rescans, order folding, `tidy` (lays the index out anew), saves (at exit, at a Windows shutdown, once a day, or
  every two hours without the service). One updater thread is the only writer. How soon changes are looked at depends on
  who would notice (`Care`; `Query::refresh` marks the window's own searches). A journal's position in the index only moves
  over what has been looked at (`Span`), and a drive that is away, busy or half read never costs the index its files:
  `up_to_date`, `there` and `gone` decide, with tests that need no drives. A folder is read whole only if it was
  renamed into its name: DrivePool keeps "creating" folders the pool has long had, on its other disks.
- `src/ui/`: the window (`mod.rs`; what keys do: `shortcut`), menu bar (`menu.rs`), list painting (`list.rs`), its
  tooltip (`tip.rs`), Explorer integration (`shell.rs`), Options (`options.rs`), tray (`tray.rs`), colours and fonts
  (`theme.rs`, light only).
- `src/ipc.rs`: Everything's IPC server. `src/service.rs`: the fast indexing service (a volume's MFT, or one folder the
  user can't open: `scan::list_dir` and `journal::folder_path` ask it when Windows denies access; the wire format is in
  `mft.rs`, and older services refuse what they don't know). `src/update/`: SwitchForm's signed updater.
  `installer/SearchForm.iss`, `build.ps1`, `release.ps1`, `.github/workflows/`.
- `scripts/verify.ps1`: tests, lints, the build of what ships and the soak, side by side; `release.ps1` uses it. GitHub
  tests a release as it ships while it builds it.
- `examples/probe.rs` (measure on this PC; `probe measure <copy of index.db> ...` compares two builds on one index),
  `examples/idle.rs` (the processor time it takes while nobody uses it: two builds only compare side by side),
  `examples/bench.rs` (SearchForm vs Everything through IPC), `examples/compare.rs` (the searches of
  `tests/searches.txt` on real files in Everything and in the engine; what still differs is meant to: empty alternatives,
  a stray `>`, accents in `dupe:`, a few kinds of files), `examples/soak.rs` (random changes,
  kills and restarts, then the index against the disk: run it after any change to the engine or `src/fs`, in a folder and
  with `drive`, with several seeds at once),
  `examples/diff.rs` (what the running Everything has that the running SearchForm lacks; it found the protected
  folders 0.1.0.2 didn't follow).

## Rules

- Light theme only (the owner asked for no other themes).
- Background app rules from the DevFolder CLAUDE.md: `PROCESS_MODE_BACKGROUND_BEGIN` and `IDLE_PRIORITY_CLASS` in the
  tray (`priority.rs`), normal while the window shows; anything opened for the user goes through
  `priority::normal_for`. Background mode also makes 32 MB a hard working-set maximum: `priority::set` puts the
  soft limits back each time, or every search pages the whole index back in (3x slower than Everything, ~3 CPU-s).
- D: and H: on the owner's PC are DrivePool pools (members have no drive letters). Test pool behaviour on them.
- Never touch the owner's real settings or index in tests: run test instances with `SEARCHFORM_DATA` set to a scratch
  folder; they have their own mutex and window class, so they run beside the installed SearchForm (turn
  `everything_ipc` off in their settings: both would answer). The probe writes its index wherever it is told.
- Never pass an empty Rust slice's pointer to a Win32 text API (DrawTextW reads it even for length 0): see `draw`.
- `github.com/rockenrooster/SearchForm` is meant to be public: commits use the GitHub noreply address (release.ps1
  checks). Never commit `keys\`, settings, logs, or screenshots of the owner's files.
- The installed service counts as out of date only if its version is below `service::CHANGED_IN`. Whoever changes what the
  service does (`service.rs`; `mft.rs`: reading an MFT, `serve`, the wire format; `scan::list_on_volume` with `entries`;
  `journal::path_on_volume`) sets that to the next version; otherwise leave it alone: replacing the service asks every
  user for an administrator's approval.
- The update signing key: `keys\update-signing-private.pem` (git-ignored, back it up) and the secret
  `SEARCHFORM_UPDATE_SIGNING_PRIVATE_KEY_PEM` of the GitHub environment `release`. Never replace it and never run
  `scripts\new-signing-key.ps1` again. The installer's AppId is permanent too.
