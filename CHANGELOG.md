# Changelog

本项目的版本记录。ResiliSSH 以 **v1.0.0** 作为首个对外正式版。

## [Unreleased]

### Fixed
- Desktop and CLI transfers reserve their destination while writing. Checkpoint cleanup respects the same reservation.
- Batch checks catch file and folder name collisions. Local downloads also compare Unicode spellings and check whether the volume distinguishes case.
- Upload and download forms keep independent paths. Typing a local path keeps the input focused, and connection setup locks the transfer direction.
- Changing or deleting a server clears stale credentials and commands. SSH imports preserve warnings about missing jump hosts.
- The startup prompt now offers the most recently updated unfinished transfer across both directions.
- A missing temporary download now fails the final rename even if an old file of the same size exists at the destination.
- The desktop app blocks batches that map two files to the same destination path, even when that path is initially empty.
- Receipts preserve each file’s actual verification result and any matched SHA-256 at transfer time. Exporting a receipt no longer reads the current contents of the local path.
- The Activity list now fills the available width below the filter and privacy notice in both languages.

### Changed
- First launch offers SSH import or manual setup. Transfer options highlight commands and forced restarts, and the file list puts conflicts first.
- Improved contrast in both themes and kept the server editor actions visible at minimum window size.
- The app's data folder is now `~/Library/Application Support/ResiliSSH/` (it was `sshutil`, the project's first name). On first start the existing folder is renamed in one step, with everything in it. If you go back to 2.1 or earlier afterwards, that version will not see the data — it is still there, under the new name.
- Internals: the application package is named `resilissh` like the product.
- Internals: uploads and downloads now run on one shared skeleton (starting the parallel connections, the connect / work / back off / reconnect loop, tearing down a failed connection, the final checkpoint write). Each direction only supplies what is specific to it. While waiting to reconnect, downloads now also say how much has already been transferred, as uploads did.
- Internals: during a batch the form keeps showing the destination folder you entered; the files in the batch no longer pass through the path fields. The frontend's runtime state is grouped by purpose (current run, selection, pre-flight check, saved data, presentation) instead of some seventy loose fields.

## [2.1.0] - 2026-12-25

### Fixed
- Quitting with ⌘Q (or the Quit menu item) now goes through the same steps as closing the window: it asks first when a task is running, offers to save an unsaved server edit, and waits for transfers to stop and write their last checkpoint. It used to end the process on the spot. Quitting from the Dock icon's menu, or by shutting down, still ends it immediately — checkpoints are written atomically and survive, at most the last second of progress is sent again.
- A damaged data file (saved servers, history) no longer just looks like an empty list: the Log page shows an error saying which file was damaged and where the original was kept.
- Saving or deleting a server no longer blocks other work on the app's data while macOS is waiting for an answer to a Keychain prompt (transfers recording history, the command-line tool running at the same time).
- Preserve remote I/O error kinds and verification failure causes. Return structured errors from upload/download start and preflight commands; distinguish inaccessible remote paths from missing files during upload preflight.
- Add structured failure codes, retryability and recovery hints to transfer failure events. Preserve SFTP status codes at session/open/stat/rename boundaries and share classification between retry decisions and UI metadata; retain a legacy fallback for errors still represented as text.
- Tag every transfer attempt and command output with a task ID and ordered sequence. Ignore late, duplicate and out-of-order events, including after cancellation/retry and between batch files. Restore the active task ID when reconnecting the frontend to a running transfer.
- Preserve the original and staging file when a safe remote replacement is unavailable. Verify content, not just size, when recovering an uncertain final rename.
- Cancel and wait for active workers before closing; protect server drafts when navigating, switching servers or quitting.
- Persist complete batch recovery snapshots atomically, migrate legacy records only after success, and display recovery save failures.
- Serialize shared store updates across GUI and CLI processes, sync atomic writes, and distinguish Keychain access errors from missing credentials.

- Every transfer now has its own checkpoint. Previously there was one checkpoint per direction, so pausing a large upload and then transferring any other file to the same server silently discarded the paused transfer's progress and deleted its temporary file. Paused transfers are now independent: History lists all of them, each with its own Resume and Clear, and starting a transfer only replaces a checkpoint that targets the very same destination. Checkpoints from earlier versions keep working. A transfer that fails or is cancelled before any data was sent no longer leaves a checkpoint behind.
- Folder transfers no longer drop entries silently: symbolic links inside a folder (not followed), special files, names that are not valid UTF-8 and paths that disappeared after being selected are counted in the interface, listed in Activity, and printed by the command-line tool.
- Jump host passwords and key passphrases stored in the Keychain no longer travel through the interface: the request names the saved server and the backend fetches the secret itself when it connects, after checking that the host, port and user really are that saved server's. The interface only asks whether a secret exists, to decide if it must prompt for a temporary one.
- Post-transfer command: variable values are now handed to the shell as arguments instead of being quoted and pasted into the command text. A variable written inside double quotes (`echo "done {file_name}"`) previously let a file name such as `$(…)` run commands on the server; this can no longer happen in any quoting context. Variables inside quotes now expand to the plain value (earlier, literal quote characters appeared in the output).
- A full disk on the server stops the upload with that reason instead of being retried forever. OpenSSH reports "disk full" as a generic failure that looks like a transient error; the app now checks the free space when a write is refused and stops if nothing is left, keeping what was sent as a checkpoint. (An exhausted user quota on a disk that still has space cannot be detected this way and is still retried.)
- Reliable mode no longer skips the final whole-file SHA-256 when the server can compute it itself (no extra traffic). Previously a file whose blocks had each been verified was reported as verified even if data was lost or changed on the server afterwards (for example a server crash followed by a resumed transfer). The whole-file hash is only skipped when the server cannot hash at all *and* the transfer ran start to finish without a reconnect or resume; the result then says "per-chunk check" instead of claiming a SHA-256 match.
- SFTP-only servers (no command execution): the app now finds this out once, in about two round trips, instead of every helper command waiting for a timeout (for large files the hash step alone could wait tens of minutes). Uploading over an existing file on such a server is refused during the preflight and before any data is sent, rather than after the whole file has been transferred and verified.
- Helper commands on the server (hashing, atomic replace, free-space check, the post-transfer command) are run through `sh` consistently, so they also work for accounts whose login shell is csh/tcsh.
- Command line: a first-time host key prompt (and `--accept-new`) now also works for the inner hosts of a multi-hop jump chain; `-c` outside 1–8 is reported as a usage error instead of being silently adjusted.
- After a failed close (tasks still stopping), Start works again for single-file transfers instead of silently doing nothing until the app is restarted. Cancelling a batch at the moment a file finishes no longer lets the batch continue with the next file.
- A post-transfer command stopped while the connection was still being set up is no longer sent to the server.
- A network hiccup while creating remote folders is retried instead of being reported as a permanent path error; existing parent folders are confirmed in one round trip.
- Clearing a checkpoint locks the form until the server-side cleanup has finished; the remote browser no longer opens on top of a transfer that started while it was connecting; on launch, a checkpoint for an unsaved server is no longer paired with the address of the last used saved server.
- If the local file is modified while its final hash is being computed, the failure is reported as "local file changed" rather than as a verification mismatch.
- Unreadable or damaged checkpoint files are logged with their path instead of being silently treated as "no checkpoint".
- Application data files are created readable by the current user only (0600, folders 0700).
- The "Reuse" button on history rows can be reached with the keyboard.

### Changed
- Downloads are about a quarter of the previous size: one installer per processor (`arm64` for Apple Silicon, `x64` for Intel, about 3 MB each) instead of a single 11.8 MB universal one. The installed app shrank from about 25 MB to 6 MB.
- The app and the `resiliss` command-line tool are now one executable: `Contents/MacOS/resiliss` is a link to the app, which runs as the command-line tool when called by that name. Existing links to it keep working. Previously both carried their own copy of the SSH and crypto libraries.
- Requires macOS 10.15 or later.
- Internals: the transfer engine, checkpoints and command line live in a separate crate (`src-tauri/core`) that does not depend on the UI framework; the desktop app is a thin shell around it.
- Much faster on fast links. Measured on loopback with a 256 MB file: reliable download 34 → 257 MB/s, fast download 49 → 323 MB/s, fast upload 122 → 309 MB/s, reliable upload 68 → 224 MB/s. The causes that were removed: the final check hashed the local file and then waited for the server instead of doing both at once; on servers without `sha256sum` the slow `shasum` script was preferred over `openssl`; reliable uploads asked the server for one hash per megabyte instead of one per write round; checkpoints and downloaded data were forced to disk after every megabyte (now once per second, and always before verification and when a transfer stops), and SHA-256 ran without the processor's hardware acceleration (252 → 1278 MB/s). The guarantee that a checkpoint never claims data that is not on disk is unchanged; after a crash or power loss at most the last second of progress is sent again.
- Less waiting on high-latency links: in reliable mode the upload no longer pauses after every write round to wait for its verification — the request is sent and the next round starts immediately, with the reply read afterwards. A connection that was used a moment ago is reused without a liveness probe, and the final check opens an SFTP channel only if it has to read the file back. On a simulated 100 ms round-trip link a 16 MB reliable upload went from 25.3 s to about 23.5 s (`scp`: 19.2 s; the remaining difference is fixed set-up and verification round trips).
- Fewer fixed round trips per transfer: the steps that follow each other on one connection (connection test, pre-flight check, transfer, final verification, replacing the target) now share a single SFTP channel instead of each opening and closing its own (four round trips each time). On the same simulated 100 ms link a 1 MB upload went from 6.2 s to 4.8 s in reliable mode and from 5.8 s to 4.4 s in fast mode (`scp`: 2.9 s).
- Reliable downloads no longer read every block back from the local disk right after writing it (a read that was served from the system cache and proved little). Each block's SHA-256 is now taken as it arrives. The final whole-file comparison with the server is unchanged; on servers that cannot compute a hash, a download that ran without interruption is verified by reading the local file once against those recorded hashes instead of downloading the whole file a second time. A mismatch found there discards the download like any other failed verification.
- Smaller app binary (about 18% on Apple Silicon: 7.6 MB → 6.2 MB): unused framework features and commands are no longer compiled in, and the build optimises for size. Transfer speed is unchanged in the new unthrottled benchmark.
- `scripts/bench-local.sh`: an unthrottled loopback benchmark that shows the engine's own overhead, which the weak-network benchmark (limited to a few Mbit/s) cannot reveal.
- Rust code is formatted with rustfmt and lint-clean under clippy; CI enforces both.
- Dependencies are audited in CI and once a week: known vulnerabilities, licenses and sources for Rust (cargo-deny, rules in `src-tauri/deny.toml`) and `npm audit` for the frontend. The first run reported advisories in `libz-sys`, `serde_json`, `url`, `cookie`, `plist` and `quick-xml`; all were resolved by patch updates.
- Releases are built by a workflow: pushing a `vX.Y.Z` tag builds both installers and creates a draft release with the changelog section and checksums, to be checked and published by hand.
- Added `CONTRIBUTING.md` and `SECURITY.md`.
- Replace independent transfer/command booleans with a discriminated task lifecycle. Progress events now expose connecting, transfer, verification, commit and command phases, including an explicit 100% but not yet ready state.
- Add guarded command-only retry after an explicit remote-state warning; preserve the original connection snapshot and redact command output from copied diagnostics.
- Add temporary in-memory credential prompts for the selected server and jump hosts when saved credentials are unavailable; credentials are cleared after use and never written by this flow.
- Add history search/status filters, collapsible server details for compact windows, responsive form layout, and wire-contract tests for Rust/TypeScript DTOs.
- Split result presentation and remote browsing IPC coordination into focused modules, preserve typed remote browse errors, and show remote breadcrumb navigation.
- Separate remote browser checkboxes from directory navigation. Preserve selections on refresh and hidden-file toggles, confirm navigation that clears picks, expose refresh/copy-path actions, and discard folder expansion results after closing.
- Remove individual files from the pending selection without deleting source files. Preserve folder structure and exclusions across batch recovery, retries and history reuse; lock removal while preparing or running a transfer.
- Search saved servers by name, host, user and port. Inspect and search selected files with bounded rendering and duplicate-destination warnings.
- Discard stale directory expansion results after a newer selection, path edit, direction/server change or transfer start.
- Collapse secondary transfer options while keeping the selected mode and post-upload command visible in the summary.
- Improve text/action contrast, keyboard focus trapping and restoration, progress accessibility, and connection-status wording.
- Add frontend regression tests and a forced-SFTP replacement safety test to CI; type-check production builds.

## [2.0.0] - 2026-11-17

### Added
- Parallel transfers: large files (32 MB and up) are split across several SSH connections, 4 by default and configurable from 1 to 8 in Settings. Each connection takes the next unfinished piece, so a slow or dropped connection only delays its own piece. Progress is now recorded as a set of completed ranges; checkpoints from earlier versions still resume.
- Only changed blocks are transferred when an older version of the file already exists at the destination (uploads copy the old file on the server and compare block hashes; downloads do the same locally). Needs command execution on the server; otherwise the file is transferred in full as before.
- Verification on the server: per-block checks in Reliable mode and the final whole-file SHA-256 are computed by the server (`sha256sum`, `shasum` or `openssl`) instead of reading the data back, roughly halving the traffic of a verified transfer. SFTP-only servers fall back to read-back automatically.
- `resiliss` command-line tool (`put`, `get`, `servers`) built on the same engine, with its own per-task checkpoints so that re-running a command resumes it.
- A network change (new Wi‑Fi, VPN reconnect) is noticed within a couple of seconds and the transfer reconnects immediately instead of waiting for a timeout.
- A batch can be continued after quitting the app.
- Command line: upload and download whole folders (structure kept), skip files that are already identical, and `--then <command>` to run something on the server after all uploads succeed.
- `scripts/bench-weak-network.sh` and `scripts/netem-proxy.py`: a reproducible comparison against `scp` and `rsync` over a simulated slow, flaky link (no root needed); results are in the README.

### Changed
- The run view makes a dropped connection unmistakable and reassuring: "Reconnecting", what is already saved, when the next attempt happens and how many attempts so far — instead of showing the last speed for several seconds and then two contradictory labels. Reconnect delays are shown in seconds, not milliseconds.
- Activity page: warnings and errors stand out, long messages wrap cleanly, and an empty or fully filtered list says so. English wording was unified (Saved, Activity, Reconnecting, Resume) and nothing overflows at the minimum window size.
- Interface refresh: the primary action and the selected server use the gradient of the app icon; the empty drop area is now the focal point of the Transfer page; confirmation dialogs name the action on the button ("Upload and replace", "Delete") with a red button for destructive ones, and the remote browser's primary button is "Choose this folder" instead of "Close".
- Fewer steps: the last used server is selected on launch; downloads default to the Downloads folder; the Servers page has a "Use for transfer" shortcut; the result page says which file went where; the preflight summary sits below the form instead of pushing it around.
- "Then run" is only offered for uploads. Dismissing the "continue the batch?" prompt with Esc keeps the batch for next time; only "Discard" drops it.
- Much less waiting between "Test connection", pressing Start and seeing progress: the app now keeps the SSH connection it just used for up to 45 seconds and hands it to the next step (preflight, remote browser, the transfer itself, the next file of a batch, the post-transfer command) instead of doing a full handshake for each. A batch of many small files runs over one connection.
- Pressing Start gives immediate feedback ("Connecting to the server…", "Checking the remote file…"); leaving a path field no longer triggers a duplicate preflight.
- Inputs stay locked for a whole batch and while a post-transfer command runs, and a batch can be cancelled between files.
- A transfer whose data is complete but was interrupted before verification or the final replace (cancel, quit, network) now only finishes those steps instead of starting over. Network errors during final verification are retried automatically.
- A rejected password or key now stops the transfer instead of retrying forever (which could trigger fail2ban or an account lockout); timeouts during authentication are still retried.
- Reliable mode skips the final whole-file hash only if every block was read back; a transfer that used Fast mode for part of the file is hashed in full.
- Saving a server updates the one being edited (renaming keeps its bookmarks and commands); a name that is already taken is refused instead of silently overwriting the other server.
- Zero-byte files can be downloaded (folders often contain `__init__.py`, `.gitkeep`).

### Fixed
- Downloads were three to four times slower than the link allowed: every megabyte the SFTP read-ahead already requested from the server was thrown away and requested again. Downloads now match `scp` on one connection.
- Uploads on one connection write several blocks per round and verify them in one round trip, instead of pausing twice per megabyte; noticeably faster on fast, high-latency links.
- A finished and verified transfer could take another minute or more to return, and every dropped connection cost far more than the reconnect itself: closing the file, the hash channel and the session of a broken connection each waited for a full timeout. Broken connections are now torn down immediately.
- A connection that stops responding without closing is aborted after about 12 seconds without progress (also when it is the only connection), instead of holding its piece until the 30-second timeout. A connection that sat idle is checked before it takes more work, so the last piece of a transfer is no longer handed from one silently dead connection to the next. The handshake timeout is 30 seconds instead of 90.
- Post-transfer command: output that never ends a line no longer grows without bound, and a command killed by a signal is no longer reported as successful.
- Files whose name is close to the 255-byte limit could not be transferred because the temporary name was too long.
- A symlink dropped or selected directly is followed instead of silently ignored; exactly 10,000 files no longer shows the "truncated" warning; failing to write the checkpoint is reported as a local error instead of being retried as a network error.
- `~/.ssh/config` import follows OpenSSH rules: `Host a b` yields both hosts, `Host *` supplies defaults, the first value of a repeated option wins, `Key=Value` and quoted values are understood.
- Jump hosts: the forwarding thread no longer leaks a session on exit or spins while the target side is busy.
- A connection dropped in the middle of authentication was reported with the same code as a rejected key and stopped the transfer; only an explicit rejection by the server is permanent now. The command-line tool also retries its initial connection instead of exiting on the first network error. (Both found by the weak-network benchmark.)
- Transfers were reconnecting needlessly: with libssh2's keepalive enabled, any pause that happened to span a keepalive deadline was reported as a timeout. Keepalive is now only used where the connection is otherwise idle.
- A file modified while it was being transferred (local file during upload, remote file during download or between resume attempts) is now detected and reported instead of producing a file stitched from two versions.
- Servers whose `known_hosts` entry uses a different key type than the default (e.g. only ECDSA or RSA) were reported as "host key changed"; the known type is now negotiated first. A host on a non-default port is no longer compared against the port-22 entry of the same name.
- Preflight could offer to resume when the same file was re-sent to a parent folder of the previous target.
- Switching a server from password to key login left the old password in the Keychain.
- Concurrent writes to the history or server list could lose an update or corrupt the file; an unreadable file is now moved aside instead of blocking every later operation.
- Clearing a checkpoint while its transfer is running is refused; a transfer thread that crashes can no longer leave the app stuck in "a transfer is already in progress".
- Remote browser: symlinks to folders can be entered, selected symlinks are downloaded, and a network error while checking for existing files is reported instead of being read as "nothing exists".
- The checkpoint panel no longer claims "resumable" for a different file or server; switching direction no longer overwrites the form; reusing a retried batch keeps its folder structure; two confirmation dialogs in quick succession no longer mix up their answers.
- Dark mode: the command console is distinguishable from the window background.
- Uploading to an existing remote directory entered without a trailing `/` (e.g. `/opt/app`) reported success but left the file as a hidden `.app.resiliss-part` inside that directory. The target is now resolved after connecting, before the temporary file is created.
- A post-transfer command that stayed silent for more than about 30 seconds was reported as "no output for 10 minutes". The 10-minute idle limit is now measured as documented.
- Post-transfer command variables could be expanded twice when a file name itself contained a placeholder such as `{files}`, breaking the shell quoting. Command output containing multi-byte characters is no longer garbled at read boundaries.
- Every successful transfer emitted two "completed" events, which could shift batch results by one file and run the post-transfer command twice.
- Preflight could report "only verification will be retried" (and skip the overwrite confirmation) because of a failed checkpoint that belonged to a different file. Existing 0-byte remote files now also ask for confirmation.
- Relative remote paths (e.g. `uploads/app.jar`) had their parent folders created under `/` instead of the SFTP start directory.
- Remote paths containing words such as `auth` could turn a transient error into a permanent failure.
- A hung SSH handshake (server accepts the TCP connection but never answers) now times out after 90 s and is retried instead of blocking forever.
- Resume verification on very slow links no longer trips the stall watchdog in a loop.
- The reconnect delay now backs off (1 s → 15 s) when the server accepts connections but no data gets through, instead of reconnecting every second.
- A lost reply from the atomic-replace `mv` is no longer treated as success.
- Private key paths typed as `~/.ssh/…` are expanded when connecting; `Match` blocks in `~/.ssh/config` no longer overwrite the preceding host's settings on import.
- Closing the window during a transfer now actually closes it after confirmation (missing window permission).
- Cancelling a batch no longer replaces the destination folder field with the current file's full path.
- After stopping a post-transfer command, the Cancel button of the next transfer stayed disabled; ⌘↩ on a success page re-ran the transfer and its command; local file errors were shown as "remote path error"; speeds below 1 KB/s showed unrounded decimals.

## [1.2.0] - 2026-10-10

### Added
- First-run guidance on the Transfer page: hosts found in `~/.ssh/config` are offered for one-click import (the form is pre-filled for you to check and save), or “Add server” when there are none.
- Transfer progress on the Dock icon (overall progress for batches), so long transfers can run in the background.
- Transfer receipt on the result page: copy or save a plain-text record of a fully successful transfer (server and jump hosts, start/finish time with time zone, verification method, reconnects, and per-file local/remote paths, size and SHA-256). Not offered when any file failed, so it cannot be mistaken for proof of a partial run.
- The Mac no longer idle-sleeps while an upload or download is running (including while waiting to reconnect). Closing the lid or choosing Sleep still works, and the assertion ends with the app even if it crashes.
- Safe replace for uploads: data goes to a hidden `.name.resiliss-part` file in the same folder and replaces the target only after verification (atomic `mv` when the server allows commands, otherwise delete + rename). A failed or interrupted upload never leaves a half-written file at the target path, and the replaced file keeps its permissions. Checkpoints from earlier versions still resume in place.
- Downloads use the same safe replace locally: data goes to `.name.resiliss-part` next to the destination and is renamed into place only after verification, so the Downloads folder never shows a half-downloaded file.
- Jump hosts (like `ssh -J`): pick another saved server under “Via” to reach internal servers through a bastion. Multi-hop chains (up to 3), `ProxyJump` from `~/.ssh/config` on import, host keys confirmed hop by hop, and the usual unlimited reconnect/resume. A jump host that forbids forwarding is reported instead of retried forever.

### Changed
- Download mode lists the remote file before the save location (source → destination, like uploads); the Servers form gives the host more room, puts “Via” next to host and user, and no longer repeats the “password not saved” notice; History shows the Reuse button over the status on hover instead of reserving space that truncated the details.
- UI polish: batches that partly succeeded show an amber “Partly done” in History instead of a red “Failed”; the paths on the Settings page open in Finder; the About text matches the current positioning; the Activity category column is narrower in Chinese; the resume prompt on launch no longer wraps awkwardly.
- The remote browser hides dotfiles by default, with a remembered “Show hidden files” toggle and a count of what is hidden.
- Batch transfers show overall progress — bytes done of the total and an estimate for the whole batch — next to “3 / 238”.
- Batch transfers ask once before starting, with a count of new files and files that will replace existing ones, instead of asking for every existing file (re-uploading a `dist/` folder used to mean hundreds of prompts).

### Fixed
- A batch transfer no longer posts a system notification for every file; one summary notification is shown when the batch ends.
- Folder uploads and downloads no longer pick up `.resiliss-part` temporary files left by an unfinished transfer, and the remote browser never lists them.
- A batch transfer no longer floods the history (which keeps the last 30 entries): the whole batch is recorded as one entry — e.g. “dist/ · 238 files” with how many succeeded — and Reuse re-expands the original selection, picking up files added since.
- Clearing a checkpoint, or starting a different transfer that replaces it, now deletes the abandoned `.resiliss-part` temporary file (locally for downloads, on the server for uploads when connected to that server). If it cannot be removed, the checkpoint is still cleared and the leftover path is shown and logged.
- “New” server and “Import from ~/.ssh/config” no longer carry over the previous server's authentication type and private key path.

## [1.1.0] - 2026-10-10

### Added
- Host key verification: unknown servers require fingerprint confirmation; changed keys are refused. Trusted keys are stored in the app's own `known_hosts`; `~/.ssh/known_hosts` is read, never modified.
- Passwords and key passphrases are stored in the macOS Keychain (existing plaintext entries in `profiles.json` are migrated automatically) and read only when needed.
- New sidebar interface (Transfer / Servers / History / Activity / Settings) with a live block map, result page and unfinished-transfer list.
- Activity log: connection, auth, host key, network, permission, transfer, verification and command events, filterable and copyable.
- Bookmarked and recent remote folders per server.
- Post-transfer command with safely shell-quoted variables (`{remote_dir}` `{file_name}` `{remote_path}` `{files}`).
- Multi-file upload queue; the post-transfer command runs once after all files succeed.
- Batch download (multi-select files and folders in the remote browser) and folder upload; both keep the directory structure. Folders that cannot be read are reported instead of silently skipped.
- Preflight before every transfer: refuse early when the destination disk (remote for uploads, local for downloads) lacks space; skip files whose SHA-256 already matches.
- Offer to resume unfinished transfers on launch.
- Per-server option to not store the password in the Keychain (kept in memory for the current session only).
- English UI and language setting; backend messages follow the UI language.
- Diagnostic log file under `~/Library/Logs/com.resiliss.desktop/`.

### Changed
- Network errors are retried without limit; only errors that reconnecting cannot fix (permissions, paths, host keys, disk full) stop a transfer.
- Long-running commands no longer block the UI thread; TCP connect has a 20 s timeout; SSH keepalive is sent while hashing large files.
- Faster transfers on high-latency links: the remote file stays open across blocks, and write slices adapt to the measured speed (about 3× faster at 100 ms RTT).
- The webview runs under a strict Content Security Policy.
- Frontend split from a single `main.ts` into focused modules under `src/app/`.
- CI on every push: type check, translations, unit tests and end-to-end transfer tests against a real `sshd`.

### Fixed
- A single failed `stat` could reset upload progress to zero or permanently fail a download.
- "Retry verification only" re-transferred the whole file.
- Transfer direction could be switched mid-transfer, and double-clicking Start could mark a running transfer as failed.
- Repeated Keychain authorization prompts on launch.

## [1.0.0] - 2026-07-07

首个正式版（macOS）。

### 传输

- 单文件 SFTP 上传 / 下载，支持方向切换
- 1MB 块对齐断点续传
- 弱网自动重连重试（指数退避 1s → 15s）
- 45s 卡住检测与无响应提示
- 弱网可靠 / 快速传输两种模式
- 强制覆盖、传输中取消、关窗确认

### 完整性

- 传完 SHA-256 全文件校验
- 弱网可靠模式逐块读回校验（verified_bytes）
- 完成后校验摘要

### 连接与体验

- 密码 / 私钥认证，`~/.ssh/config` Host 填充
- 保存连接、测试连接、远端目录/文件浏览
- 拖拽选文件、精确进度、网速与 ETA
- 传输历史（最近 30 条）、系统通知
- 深色模式（系统 / 浅色 / 深色）
- 连接区与传输选项折叠

### 平台

- macOS（Apple Silicon / Intel）
- 构建：`npm run app` → `ResiliSSH.app` / `.dmg`

[Unreleased]: https://github.com/dushuning/ResiliSSH/compare/v2.1.0...HEAD
[2.1.0]: https://github.com/dushuning/ResiliSSH/compare/v2.0.0...v2.1.0
[2.0.0]: https://github.com/dushuning/ResiliSSH/compare/v1.2.0...v2.0.0
[1.2.0]: https://github.com/dushuning/ResiliSSH/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/dushuning/ResiliSSH/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/dushuning/ResiliSSH/releases/tag/v1.0.0
