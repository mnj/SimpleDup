# SimpleDup

SimpleDup is a Linux desktop app for deduplicating a quiet archive on Btrfs or ext4. It uses Rust, egui, SQLite and BLAKE3. Run it as the user who owns the archive.

[Website](https://mnj.github.io/SimpleDup/) · [Download the latest Linux x64 build](https://github.com/mnj/SimpleDup/releases/latest/download/simpledup-linux-x86_64)

![SimpleDup Results showing three dry-run pairs, HTML export controls and live memory usage](docs/simpledup.png)

## Launch

Starting with v0.1.2, the prebuilt Linux x64 binary requires **glibc 2.39 or newer**. Check your version with `getconf GNU_LIBC_VERSION`. On older distributions, build from source. To use the prebuilt binary, run these commands from your download folder.

```sh
chmod +x simpledup-linux-x86_64
./simpledup-linux-x86_64
```

### Build from source

Open `target/release/simpledup` directly or run the following from the project directory.

```sh
cargo build --release --locked
./target/release/simpledup
```

You can pass a master folder as the first argument. This loads its settings without starting a scan. The app uses a native Wayland or X11 window and an OpenGL renderer.

## First scan

1. Choose one mounted disk or folder. Reuse that same root on subsequent scans.
2. Enter exclusions as literal paths relative to that folder, one per line. A directory excludes all its contents. Globs are not supported. Under **Exclusions**, choose a **Minimum file size** preset or enter **Custom kB** at the bottom of the dropdown and select **Set**. For example, 100 kB skips files smaller than 100,000 bytes. The default includes all nonempty files. A normal scan saves both settings.
3. Choose **Dry run** and **Preview scan** to inspect proposed changes. Review the pairs in **Results** and export before closing the preview or starting another scan. Either action discards the temporary index. Preview leaves the persistent catalog, backups, links, scanned files and quarantine unchanged.
4. Choose **Automatic** and **Scan & link** to replace confirmed copies as they are found. Automatic is the default. **Stop scan** stops at a safe checkpoint. Changes already completed remain in place.
5. Review the report and open **Quarantine**. Space remains occupied until you explicitly empty quarantine. The byte counts describe logical file sizes. Compression, shared extents and snapshots can affect the actual free space.

**Use a trusted archive with no concurrent writers.** A symlink points to a shared original. Writing through the link can change every copy. Moving or deleting that original can break the links. A symlink also changes how permissions and file metadata work. Exclude live projects, databases and any files that need independent edits. Keep a separate backup of important data. The five database snapshots contain no file contents.

## Results and HTML reports

A completed scan opens **Results**. Use **Compare** to view the original (A) beside the proposed duplicate (B). After automatic replacement, B opens the quarantined copy while it is still available. Selecting the same folder again loads its latest saved report. Dry runs are temporary.

The in-app viewer tries `/usr/bin/ffmpeg` first. If FFmpeg is unavailable or decoding fails, it tries GStreamer (`/usr/bin/gst-launch-1.0`) with the installed plugins. Both run inside `/usr/bin/bwrap` and require `--ro-bind-fd` support and working unprivileged user namespaces. If sandboxing fails, SimpleDup skips the preview. Scans and HTML export work without these tools.

Click **Diagnostics** in the bottom bar on the affected computer. No scan is needed. The window checks the Bubblewrap executable, starts each decoder inside the preview sandbox and verifies a built-in JPEG. **Copy report** copies the versions and errors. If sandbox startup fails for both, check the Bubblewrap error first. A successful JPEG check does not guarantee support for every codec. GStreamer uses `imagefreeze` for still frames and `audiobuffersplit` for waveforms.

Choose a **Rows per HTML page** preset or set **Custom rows** (1–10,000, default 100) and select **Export HTML**. The executable’s folder must be writable. Start with `reports/<UTC timestamp>/index.html` beside the executable or click **Open report**. Each export has its own folder and survives closing a dry run.

Reports contain local paths and relative links. Keep them private. Moving the report or media, replacing duplicates or emptying quarantine can change or break the links. For supported media, expand **Compare A and B** to load both files in your browser. The browser handles decoding independently of the app’s sandbox.

## Matching and repeat scans

The scanner walks metadata again on each run. It skips nested mounts, reserved metadata directories, existing symlinks, special files and empty files. It counts existing hard links once and leaves their names intact. It does not need to open a unique-size file for duplicate detection.

- For pairs it compares the initial 16 KiB, then continues in chunks of up to 1 MiB while hashing. A difference stops the read. An unchanged pair known to differ needs no further content comparison.
- For larger groups it filters by prefix, computes missing full hashes for remaining candidates, then compares matching files byte for byte. One worker reads file contents. The read counter excludes SQLite traffic and filesystem metadata.
- The oldest modification time wins, with relative path as the tie-breaker. An established original takes priority on later runs. Every replacement uses a relative symlink.
- Only links recorded by SimpleDup are eligible for repair. A moved original may require a content read even when its size is unique. If SimpleDup cannot verify the target, it leaves the broken link alone and reports it. It cannot reconstruct a deleted original from a hash.

## Storage and recovery

Except for explicit HTML exports, SimpleDup stores its data under the selected folder. There is no global list of recently opened disks.

| Location under `.simpledup/` | Purpose |
| --- | --- |
| `index.sqlite` | File metadata, fingerprints, links, recovery journal and latest normal report |
| `backups/` | Up to five verified snapshots of the existing catalog taken before normal scans |
| `quarantine/<run>/<relative path>` | Displaced copies organized by their original location |
| `tmp/` | Temporary preview database, discarded on close, cancellation or the next startup for that root after an interruption |
| `settings.toml` | Exclusions, minimum size and memory preference |

A snapshot needs space for a new copy before the oldest is removed. Backup failure stops the scan. A dry run may also need space for a temporary copy of the full index. SimpleDup does not redirect temporary databases to the system drive.

A normal scan records a pending operation, stages a relative link in quarantine and exchanges both names atomically. It checks the resulting names before recording completion. The next normal run reconciles interrupted exchanges. If the names are ambiguous, inspect both paths before proceeding.

To restore a file manually, stop scanning, open the relevant quarantine folder and verify that the destination still contains the expected symlink. Remove only that link, then move the quarantined copy back to its original path. Never copy over a symlink because that can overwrite the shared original. Add an exclusion to keep the restored file independent. Quarantine totals reflect catalog records and may be stale after manual moves.

**Empty quarantine** asks for confirmation and permanently removes tracked copies after checking that the shared target still matches and the held file has not changed. Review skipped entries manually. Database backups are for diagnosis and recovery. Restoring an old database alone does not undo filesystem changes.

## Memory protection

The bottom bar shows SimpleDup’s current resident memory (RSS) in MiB alongside the active limits. The reading updates every second, even with protection off.

Select a master folder and click **Memory protection on** or **Memory protection off** to change the setting. The choice is saved immediately on that disk. Without a folder, the default is on. Passing the folder at launch applies its saved choice immediately.

| Layer | Default | Behavior |
| --- | ---: | --- |
| Application | 1536 MiB | Check process resident memory during work. Stop scanning at a safe boundary if reached. |
| MemoryHigh | 1792 MiB | Ask Linux to apply memory pressure to the private scope. |
| MemoryMax | 2048 MiB | Request a hard scope limit. Linux can terminate the process at this limit. |

SimpleDup contacts the existing systemd user manager over D-Bus. It requests a transient scope for its own PID and checks the actual cgroup files. No service installation, wrapper or persistent helper is required. If the manager or controllers are unavailable, the application guard remains active. Hover over the memory protection button to see the RSS guard, MemoryHigh and MemoryMax, including any unavailable limits. The kernel limits apply to cgroup memory, which can include filesystem cache. They differ from the resident memory measured by the application.

## Development checks

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo test --locked memory_catalog -- --ignored --nocapture
cargo test --locked -- --exact memory::live_user_scope --ignored --nocapture
```

The last check requires a systemd user session. It changes the private scope of the test process only. Filesystem tests create disposable directories inside the project directory. The large catalog test measures peak resident memory for a synthetic database and preview, without the desktop renderer.

## Releases

GitHub Actions builds and tests Linux x64 in a pinned Debian 13 container with Rust 1.96 and glibc 2.41. It checks the executable’s dynamic dependencies and reruns the compiled tests on Ubuntu 24.04 with glibc 2.39. Push a version tag such as `v0.1.2` to publish the tested executable as the latest GitHub Release. The download link stays the same across versions.

## License

SimpleDup is dedicated to the public domain under [the Unlicense](LICENSE). Dependencies retain their own licenses.
