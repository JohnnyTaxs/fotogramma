# Native architecture

Fotogramma Desktop has no HTTP server; its only network client is the opt-in update check. The executable starts an `egui`/`eframe` window backed by OpenGL and talks to FFmpeg only through child processes.

```text
fotogramma (Rust binary)
        |
        v
eframe + egui (glow / OpenGL)
        |
        +--> rfd file dialogs
        +--> TOML settings (directory, window size, defaults)
        |
        +--> scan thread --------------------------------+
        |       discover_videos                          |
        |       probe_videos (up to 8 ffprobe processes) |
        |       mpsc channel --> GUI thread              |
        |                                                |
        +--> conversion thread (sequential queue)        |
                StreamPlan, build_ffmpeg_args            |
                ffmpeg -progress pipe:1                  |
                validate_conversion_output               |
                replace_verified_output                  |
                mpsc channel --> GUI thread              |
```

## Workspace

`Cargo.toml` defines a two-crate workspace (the version is there too):

| Crate | Responsibility |
| --- | --- |
| `fotogramma-core` | Discovery, probing, classification, conversion profiles, FFmpeg arguments, verification, formatting. No UI dependency. |
| `fotogramma` | `eframe` window, table, dialogs, theme, settings, worker threads, platform helpers. |

Release profile: `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, `strip = true`, `opt-level = "z"`. The executable is about 5 MB.

## Modules

### `crates/core/src/scanner.rs`

- `discover_videos`: deterministic recursive traversal of `.mp4`, `.mkv`, and `.webm`; collects warnings instead of aborting on unreadable directories. Links, macOS `._` files and unfinished `.partial` files are not videos; a leftover `.fotogramma-backup` is reported as a warning.
- `probe_video`: runs `ffprobe` with a 45-second timeout on the first video stream (`v:0`), then reads duration, size, resolution, and stream categories.
- `probe_videos`: up to eight concurrent `ffprobe` processes, cancellable through an `AtomicBool`; a cancelled probe kills the child with `Popen`-equivalent semantics.
- Classification: `hevc` and `av1` are compatible; any other readable codec is `convert`; probe failures are `error`.

### `crates/core/src/media_tools.rs`

`find_tool()` searches, in order: `FOTOGRAMMA_FFMPEG_DIR`, the executable folder, `bin/` beside it, the macOS `Resources/bin` folder, then `PATH`. Never the working directory: a program left in a video folder must not run.

On macOS, `tool_environment()` points `DYLD_LIBRARY_PATH` at the tool folder when shared libraries sit next to the binary. Packaged builds use `@loader_path` install names instead, so no environment variable is required. `prepare_command()` applies the same environment to every child process.

### `crates/core/src/conversion.rs`

`ConversionProfile` defines CRF, preset, pixel format, tune, AQ mode, and audio behavior. The built-in profiles are `max_quality` (veryslow, about 6x the time of `balanced`), `high_quality` (CRF 20, slow, AQ 3: nearly the same quality in a third of the time), `balanced`, and `fast`, plus `custom_profile`. The conversion dialog explains the differences in a collapsible comparison (`profile_comparison`); the times there are indicative.

`build_ffmpeg_args()` generates:

- `-n` to prevent overwriting;
- one `-map` per stream of the `StreamPlan` (below), never `-map 0`;
- `libx265` with the selected CRF, preset, and pixel format;
- audio `copy` or AAC at the selected bitrate;
- every other track `copy` (`mov_text` becomes SubRip in MKV);
- original metadata and chapters;
- `+faststart` only for MP4;
- `-progress pipe:1` for native progress reporting.

`allocate_output_path()` adds `.h265` and a numeric suffix when the destination exists. `allocate_partial_path()` names the temporary file every conversion writes to, in the destination folder; `finish_output()` gives it its final name only after the checks, without overwriting. Every failure removes it. `output_dir_for()` turns an empty destination into a `Fotogramma-H265` folder next to each original; `existing_output()`, and `earlier_results()` for a whole scan, recognise a file already converted, by name and date; a result that two originals could have made is given to none.

### `crates/core/src/streams.rs`

`read_streams()` lists the tracks of a file and `StreamPlan::new()` decides about each one for a container: encode (the main video only), copy, turn into SubRip, extract and attach again (covers in MKV), rebuild (chapters and timecode), or drop with a note. `container_for()` moves a file to MKV when MP4 cannot hold its tracks. The same plan builds the command and tells the verification what to expect, so a lost track is always seen.

### `crates/core/src/i18n.rs`

Italian and English. `Lang` resolves the setting (`auto`, `it`, `en`) against the system locale; the current language is a process-wide atomic because messages are produced on worker threads too. `tr_str(it, en)` picks a static string and `tr!(it, en, args…)` formats one. Number formats follow the language (`1.234,5` or `1,234.5`). `auto` maps `it*` locales to Italian and everything else to English.

### `crates/core/src/update.rs`

Self-update, the only code that touches the network. `check` reads the latest GitHub release and `pick_release` chooses this platform's archive (`Fotogramma-<System>-<arch>.zip`), accepting only assets under this repository's download URL. `download` streams the archive while hashing it and refuses it unless the SHA-256 equals the entry in `SHA256SUMS.txt`. `stage` unpacks it next to the installed copy (`ditto` on macOS, the zip crate elsewhere) so the final move is a rename, and on macOS checks the code signature. `spawn_swap` starts a detached helper (`sh` on macOS, on Linux and Windows the program itself with `--apply-update`, a copy of it on Windows) that waits for the app to exit, puts the new version in place, restores the old one if that fails, and relaunches. On macOS the whole bundle is swapped. On Linux and Windows only the files named in `package-files.txt` (written by `build_rust.py`) are moved, one by one: anything else in the folder belongs to the user and is not touched. `check_swap` refuses the update, while the window is still open, when something of the user (or a link) is where a new file has to go. A swap that could not be finished nor undone leaves `.update-unfinished` in the old copy, and nothing deletes that copy. `InstallTarget::detect` is `None` for a development binary, which is never replaced.

The window in `dialogs.rs` shows the release notes, then *Update and restart*, *Later* or *Skip this version* (stored in `settings.toml`). The restart is held back while a scan or conversion runs.

### Early stop and advice (in `conversion.rs`)

`heading_for_too_big(original, current, fraction, min_saving)` projects the final size from the bytes written so far. It says nothing in the first 10% of a file and allows a margin of 10% over the limit (the original, reduced by the minimum saving), because CRF output varies from scene to scene. `worker::convert_one` calls it on every progress line when the option is on (default), kills the `ffmpeg` child, removes the partial output and reports the file as skipped with the projected size, keeping the original. `recommend_quality(videos)` turns the average bits per pixel per second of a selection into a CRF suggestion (old codecs 22, then 26, 24, 22 and 20 as the bitrate grows); the conversion dialog shows it with a button that switches to a custom profile. The profile copy that the combo uses is taken after that button runs, or the old profile would be put back in the same frame.

### Background queue and the mascot (`app.rs`, `dialogs.rs`, `mascot.rs`)

The progress window can be minimized (`session_minimized`) to a bar at the bottom (`show_background_bar`). While a session exists, the conversion dialog adds its batch to `FotogrammaApp::waiting` (button "Add to the queue"); `advance_queue` starts the next batch when the running one finishes and drops them all if the user stopped it. `ConversionSession::scene()` tells the mascot what to do: she runs along the bar with her centre on the head of the fill (and stops short of the TV), stands when paused or stopped, and when the session finished for good dashes to the TV, which turns on. `ConversionSession::stopped()` separates a stop from a completion for the title and the summary. The frames come from `deployment/mascot.png` and `deployment/tv.png`, drawn by `deployment/make_mascot.py`.

### Content type (in `conversion.rs`)

`MediaKind` is `Anime` or `Live`. `detect_kind(path)` tokenizes the folder names above a file (lowercase, split on non-alphanumerics) and returns `Anime` if any token is an anime word, else `Live` if any is a film/series word; `detect_selection` requires the files of a selection to agree. The dialog (`ConversionDialog::effective_kind`) combines the setting (`auto`, `anime`, `live`) with the detection and applies only the x265 tune: `animation` for anime, none for live action. The audio choice is merged into built-in profiles in `current_profile`, so every preset honours it.

### `crates/app/src/markdown.rs`

A small Markdown renderer for the release notes in the update window: headings, bullet and numbered lists, bold, italic, inline code, code blocks, quotes, rules; links show their text only (the app opens no browser). `parse_blocks` and `parse_inline` are pure and tested. `sanitize` runs first because the notes come from the network and the interface font cannot draw every character: arrows become `->`, check marks `OK`, anything unknown `?`. Bullets are drawn, not typed.

### Menu (`menu.rs`, `native_menu.rs`)

One definition, two renderers. `MenuAction` lists what the menu can do; `menus(native)` says which menu holds what (on macOS Settings, About, Check for Updates and Quit are in the application menu and Help is left to the system, elsewhere they are in Edit, File and Help); `MenuState::enabled` greys out what cannot work (no results yet, nothing selected, a scan or a window in the way). On macOS `NativeMenu` builds the menu bar with `muda` (`init_for_nsapp`, with the Window and Help menus registered with the system), chosen items go into a queue that the next frame reads, and the menu is rebuilt when the language changes. On Windows and Linux `show_bar` draws an `egui::MenuBar` in a top panel and `shortcut_pressed` reads the keys; on macOS the native menu takes the key before the window sees it. `FotogrammaApp::handle_menu_action` carries every action out, and the tests exercise it directly, so the logic is checked on every platform even though the macOS menu bar itself is not drawn by egui.

### Scan cache, queue, export and the command line

`cache::ScanCache` stores the probe result of readable videos keyed by path, with size and modification time as the validity check. `scanner::probe_videos_cached` runs a pool of up to 8 threads that each take the next file, looks each file up in the cache first, and reports how many results came from it; a complete scan prunes entries under the scanned root that were not seen, an interrupted one forgets nothing. `queue::PendingQueue` is written after every file and removed when the queue ends or is stopped, and the app offers to resume a leftover one at startup. `export` renders paths, CSV (a field that starts with `=`, `+`, `-` or `@` is prefixed so a spreadsheet does not run it) or JSON, and computes the bitrate shown in the table. `paths::config_dir` is shared by the app and `fotogramma-cli`, a small binary of `fotogramma-core` with a hand-written argument parser that shares the cache with the app.

### Converted videos

`FotogrammaApp::converted` maps each original to the file made from it (the original's own path when it was replaced); it lives in memory and is cleared by a new scan. `mark_replaced_videos` runs every frame, so rows change as the queue advances: a replaced video is reclassified as HEVC with its new size (and the statistics are recomputed), any success is removed from the selection, and `table::show` shows *Already converted* with the output path in the tooltip. `convertible_in` (Select all) and the export skip converted videos; `conversion_progress` gives the pending and done counts used by the card and the hint.

### Space saved

`ConversionResult` carries `original_size` (read before the conversion, so before any replacement) and `new_size` (read after it). `formatting::SpaceChange` adds up the files that succeeded and gives the saved or added bytes and the signed percentage. `ConversionSession` keeps the total in `space` once the queue ends; the progress dialog shows it, each log line carries the per-file figures, and closing the dialog leaves a line in the status bar.

When the queue holds more than one file, the progress dialog offers **Show results**, which opens `results::show` over it: one row per finished file with its outcome, size before and after, and the saving, sortable by column (biggest saving first), and the total of the files that were kept. `advance_queue` hands the finished batch to the next one (`ConversionSession::continue_from`, into `history`), so the table covers the whole queue until the dialog is closed.

### `crates/core/src/verification.rs`

Every conversion is checked, not only a replacement:

1. `is_source_error()` looks for read errors in the encoder's messages. The original is then never replaced: the new file is kept next to it with a note.
2. `validate_conversion_output()` checks HEVC, the duration, that no frame was dropped, the tracks against the `StreamPlan`, the timecode and chapters, the MD5 of every copied track against the source (`streamhash` muxer), and a full decode with `-xerror` whose frame count must equal the encoder's. Any error message fails it, whatever the exit code. It reports the seconds decoded so far and kills the decode when the cancel flag is set.
3. `check_replaceable()`, a `FileStamp` (size and date, taken before the conversion) and a `Fingerprint` (size and a hash of the start, the middle and the end, read on a thread of its own from the moment the batch is queued, and kept in `queue.json`) refuse a link, a name with no room for the backup's ending, and an original that changed meanwhile.
4. `replace_verified_output()` syncs the new file, copies the attributes, keeps the original as `.fotogramma-backup` (a hard link where the disk allows it, so the path never disappears), moves the `.partial` over the original path, checks again, and only then deletes the backup.

If any test fails, no replacement occurs. If the final check fails, the backup restores the original. A network share can move a file and lose the answer: what is there is then recognised by its fingerprint, and when it is not, nothing more is renamed or deleted and the message names the two paths. After a crash in the middle the backup stays, and the next scan reports it: the app does not guess which file is the good one.

### `crates/app/src/app.rs`

Owns the window state: directory, scan lifecycle, filters, selection, sorting, warnings, conversion dialog, and progress session. All widget interaction happens in the GUI thread. Smoke-test mode closes the window after startup or after the scan completes.

The `egui_kittest` snapshot tests render the windows at several sizes; the accepted images are in `crates/app/tests/snapshots/`.

### `crates/app/src/table.rs`

A virtualized `egui_extras::TableBuilder` with six columns: Video, Codec, Duration, Resolution, Size, and Action. Sorting uses typed values, so size and duration never sort as strings. Selection supports click, Ctrl/Cmd toggle, and Shift ranges; category filters and case-insensitive search match name, path, and codec.

### `crates/app/src/worker.rs`

`spawn_scan()` and `spawn_conversion()` return `mpsc::Receiver`s and request a repaint after every message. The scan worker sends `Progress`, `Completed`, and `Failed`. The conversion worker sends `FileStarted`, `Progress`, `VerificationStarted`, `VerificationProgress`, `FileCompleted`, and `ConversionCompleted`.

Conversions run sequentially to avoid saturating CPU and disk. `stdout` carries the progress and `stderr` is read on its own thread by `verification::read_log`: FFmpeg exits with 0 after decode errors, so its messages are the only sign of them. `PartialOutput` removes the temporary file whenever a conversion does not end well.

### `crates/app/src/dialogs.rs`

Profile selection, custom CRF/preset/pixel format/tune/AQ controls, audio mode, container, destination, three-row FFmpeg command preview, progress, log, per-file results, and the close confirmation. The modal is capped in width and height and scrolls its body while pinning the action buttons.

### `crates/app/src/theme.rs`

Cinema Pop colors and embedded **Outfit** (a static Regular instance of the variable font, because egui cannot pick a weight and the default would be Thin) / **IBM Plex Mono** fonts (SIL Open Font License, licenses in `static/fonts/`). `Visuals::strong_text_color()` derives from `widgets.active.fg_stroke`; it must stay light or `.strong()` labels become nearly invisible.

### `crates/app/src/settings.rs`

Reads and writes `settings.toml` in `~/Library/Application Support/Fotogramma`, `%APPDATA%\Fotogramma`, or `$XDG_CONFIG_HOME/fotogramma`. The directory, window size, language, accepted codecs, conversion defaults, the user's presets, the cache switch, and the scan filter (included extensions and excluded name words, `scanner::ScanFilter`) are stored. Scan results are not in `settings.toml`; the only copy of them is the scan cache described below. Changing the accepted codecs re-classifies the loaded library with `scanner::reclassify` instead of scanning again. The config directory is disabled under `cfg!(test)` so snapshots never touch user files.

## UI states

The window shows the initial composition summary, the results table after a scan, and inline progress while scanning. The conversion dialog is a modal with a fixed action row. Controls are disabled when no video is selected or while a job is active.

## Packaging

`deployment/build_rust.py` runs on the target operating system:

- macOS: `Fotogramma.app` with `Contents/MacOS/fotogramma`, `Contents/Resources/bin`, `Contents/Resources/lib`, `Info.plist`, and icon; ad-hoc signed; ZIP created with `ditto` and the extracted bundle verified with `codesign`.
- Linux: `Fotogramma/` with the binary, `bin/ffmpeg`, `bin/ffprobe`, and `lib/` shared objects; the tools carry an `$ORIGIN/../lib` runpath.
- Windows: `Fotogramma/` with `fotogramma.exe`, `bin/ffmpeg.exe`, `bin/ffprobe.exe`, and the required DLLs.

Every package has a `licenses` folder (`deployment/licenses.py`), and the exact FFmpeg and x265 sources are published with each release.

The build fails when the application exceeds 45 MB or the ZIP exceeds 18 MB.

## Testing

- Core unit tests for discovery, probing, classification, presets, arguments, allocation, verification tolerance, and formatting.
- App unit tests for settings, selection, filters, and dialog outcomes.
- `egui_kittest` snapshots, accepted with `UPDATE_SNAPSHOTS=1 cargo test`.
- Real FFmpeg pipeline tests: copy mode, atomic replacement, damaged sources and results, and two fixtures with the tracks that are easy to lose (`crates/core/tests/fixtures/README.md`). They skip when no tools are installed, and fail instead with `FOTOGRAMMA_REQUIRE_TOOLS=1` (CI).
- Packaging round-trip: moved bundle, clean `PATH`, bundled tools, `codesign --verify --deep --strict`.
