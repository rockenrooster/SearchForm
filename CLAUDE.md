# SearchForm: notes for agents

Everything-style file name search in Rust (README.md says what it does and why). The engine is a library (`src/lib.rs`);
the window, tray, service and updater are the binary (`src/main.rs`).

## Map

- `src/index/`: the in-memory index (`mod.rs`: columns, names buffer `\n`-separated WTF-8, append-only entries,
  folder sizes, `compact`), presorted orders and their per-query merge and `fold` (`sort.rs`), `index.db` (`store.rs`).
- `src/search/`: the syntax (`mod.rs`), values of `size:`/`dm:` (`values.rs`), the SIMD needle (`simd.rs`), and
  evaluation (`eval.rs`: compile, bulk scans, per-candidate filtering for AND).
- `src/fs/`: volumes and DrivePool pools (`volumes.rs`), folder listing and parallel walk and pool merge (`scan.rs`),
  the MFT reader plus the service's wire format (`mft.rs`), unprivileged USN journal reads (`journal.rs`),
  `ReadDirectoryChangesW` (`watch.rs`).
- `src/engine.rs`: the running index: load, plan roots, index (MFT, service, or walk), journal watchers, folder
  rescans, order folding, saves. One updater thread is the only writer.
- `src/ui/`: the window (`mod.rs`), menu bar (`menu.rs`), list painting (`list.rs`), Explorer integration
  (`shell.rs`), Options (`options.rs`), tray (`tray.rs`), colours and fonts (`theme.rs`, light only).
- `src/ipc.rs`: Everything's IPC server. `src/service.rs`: the fast indexing service. `src/update/`: SwitchForm's
  signed updater. `installer/SearchForm.iss`, `build.ps1`, `release.ps1`, `.github/workflows/`.
- `examples/probe.rs` (measure on this PC), `examples/bench.rs` (SearchForm vs Everything through IPC).

## Rules

- Light theme only (the owner asked for no other themes).
- Background app rules from the DevFolder CLAUDE.md: idle CPU and very low memory priority in the tray, very low I/O
  priority on the threads that read disks (`priority.rs`, `win::background_thread`), normal while the window shows;
  anything opened for the user goes through `priority::normal_for`. Never `PROCESS_MODE_BACKGROUND_BEGIN` for the
  process: it caps the working set at about 32 MB, and every search then pages the whole index back in.
- D: and H: on the owner's PC are DrivePool pools (members have no drive letters). Test pool behaviour on them.
- Never touch the owner's real settings or index in tests: run test instances with `SEARCHFORM_DATA` set to a scratch
  folder. The probe writes its index wherever it is told.
- Never pass an empty Rust slice's pointer to a Win32 text API (DrawTextW reads it even for length 0): see `draw`.
- `github.com/rockenrooster/SearchForm` is meant to be public: commits use the GitHub noreply address (release.ps1
  checks). Never commit `keys\`, settings, logs, or screenshots of the owner's files.
- The update signing key: `keys\update-signing-private.pem` (git-ignored, back it up) and the secret
  `SEARCHFORM_UPDATE_SIGNING_PRIVATE_KEY_PEM` of the GitHub environment `release`. Never replace it and never run
  `scripts\new-signing-key.ps1` again. The installer's AppId is permanent too.
