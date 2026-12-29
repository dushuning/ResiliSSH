<p align="center">
  <img src="assets/brand/icon.svg" width="112" height="112" alt="ResiliSSH logo" />
</p>

<h1 align="center">ResiliSSH</h1>

<p align="center">
  <b>Get files to your server reliably — and know they arrived intact.</b><br />
  A focused SFTP transfer app for macOS: resumes after any interruption, verifies every byte.
</p>

<p align="center">
  <a href="https://github.com/dushuning/ResiliSSH/actions/workflows/ci.yml"><img src="https://github.com/dushuning/ResiliSSH/actions/workflows/ci.yml/badge.svg" alt="CI" /></a><br />
  English · <a href="./README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <img src="docs/screenshots/en-transfer.png" width="720" alt="Transfer in progress: block map showing resumed data, verified blocks and reconnect points" />
</p>

## Why

Copying a large file over SFTP sounds trivial until the VPN drops at 87%, the hotel Wi‑Fi stalls for a minute, or you're left wondering whether the file on the server is actually the file you sent.

ResiliSSH treats every transfer as something that **must finish correctly**:

- **It never gives up on the network.** Timeouts, resets and stalls trigger automatic reconnection with backoff, forever — until the transfer completes or you cancel.
- **Resume from a valid checkpoint.** Progress is saved in 1 MB blocks. After a crash, reboot or cancellation, resume if the source is unchanged and the checkpoint is valid.
- **See what was verified.** Reliable mode checks individual blocks and compares whole-file SHA-256 digests when the server can compute them. If it cannot, the whole-file comparison is skipped only for uninterrupted transfers from the beginning with every block verified.

## Features

**Transfer**
- Upload and download files one at a time or in **batches** — drag in several files or a **whole folder**, or multi-select remote files and folders to download (folder structure is kept both ways). The file list flags duplicate destinations and names used as both files and folders. Downloads also check for equivalent Unicode names and case collisions on case-insensitive volumes.
- **Concurrent transfers** share destination locks across the desktop app and CLI when both use the same data directory. A second writer or checkpoint cleanup targeting a reserved path must wait and retry. Other machines, SSH aliases and different remote paths to the same file can bypass this check.
- **Preflight**: refuses early if the destination disk (server or local) is out of space; skips files that are already identical (SHA-256) in either direction
- **Safe replace**: both uploads and downloads are written to a hidden temporary file next to the target and swapped in only after verification — neither the server nor your Downloads folder ever shows a half-written file, a failed transfer leaves the old version in place, and the app warns if it cannot copy the original permissions when replacing a remote file
- **Parallel connections**: large files are split across up to 8 SSH connections (4 by default) — on lossy links a single TCP stream crawls, several add up
- **Only what changed**: when an older version already exists at the destination, unchanged 1 MB blocks are detected by hash and not sent again
- **Verification without the round trip**: when the server allows commands, it computes the SHA-256 itself, so verifying no longer means reading the data back over the network (falls back to read-back on SFTP-only servers)
- Block-level resume with integrity check at the resume boundary; a whole batch can be continued after quitting the app
- Two modes: *Reliable* (read back every block) and *Fast* (verify once at the end)
- A live **block map** shows what was resumed, what's verified, where the connection dropped
- **Then run** — optionally execute a command on the server after a verified upload (e.g. `sudo systemctl restart app`), with `{remote_dir}` `{file_name}` `{remote_path}` `{files}` variables; their values are passed to the shell as data, never spliced into the command text, so a file name cannot inject commands wherever the variable is written

**Trust & security**
- **Host key verification** against `~/.ssh/known_hosts`; unknown hosts must be confirmed by fingerprint, changed keys are refused
- Passwords and key passphrases live in the **macOS Keychain**, never in config files — or, per server, aren't stored at all
- Private keys stay where they are; `ssh-agent` is supported
- **Transfer receipt**: capture the server, jump hosts, times, reconnects, and each file’s paths, size and verification method. Whole-file matches, including files skipped at preflight, include the verified SHA-256. Copying or saving a receipt never re-reads the files.

**Everyday comfort**
- Saved servers, import from `~/.ssh/config`, connection test
- **Jump hosts** (like `ssh -J`): reach internal servers through a bastion, multi-hop supported, `ProxyJump` picked up on import; host keys are confirmed hop by hop and transfers still reconnect and resume automatically
- Bookmarked and recent remote folders per server
- History with one-click reuse; unfinished transfers listed with a *Resume* button, and offered again on launch
- **Activity log**: every connect, auth, reconnect, permission error and verification step, filterable and copyable
- Keeps the Mac from idle-sleeping while a transfer runs (closing the lid still sleeps)
- macOS notifications, light/dark theme, English and Chinese UI

<table>
  <tr>
    <td><img src="docs/screenshots/en-compose.png" alt="Composing a transfer" /></td>
    <td><img src="docs/screenshots/en-result.png" alt="Verified upload followed by a restart command" /></td>
  </tr>
  <tr>
    <td align="center">Pick a server, a file and a destination</td>
    <td align="center">Verified, then the service restarted</td>
  </tr>
  <tr>
    <td colspan="2"><img src="docs/screenshots/en-activity.png" alt="Activity log" /></td>
  </tr>
  <tr>
    <td colspan="2" align="center">The activity log tells you exactly what happened</td>
  </tr>
</table>

## What it is not

ResiliSSH deliberately stays small. It is **not**:

- a dual-pane file manager or a FileZilla replacement
- an SSH terminal or port-forwarding tool
- a deployment / CI system (no multi-server fan-out, no pipelines, no folder watching)

If you need those, great tools already exist. ResiliSSH does one job: getting files there, intact.

## How it compares

| | ResiliSSH | scp | rsync -P | Typical SFTP client |
|---|---|---|---|---|
| Automatic reconnect & resume | ✅ unlimited | ❌ | manual re-run | varies |
| Per-block verification | ✅ | ❌ | ❌ | rare |
| Parallel connections for one file | ✅ | ❌ | ❌ | some |
| Skips unchanged blocks | ✅ same-offset blocks | ❌ | ✅ rolling checksum | rare |
| Whole-file check after transfer | SHA-256 (exceptions above) | ❌ | ✅ built-in checksum | rarely |
| Host key confirmation UI | ✅ | terminal prompt | terminal prompt | ✅ |
| Learning curve | fill a form | CLI | CLI | feature-heavy |

## Does it actually help?

Measured on one machine with [`scripts/bench-weak-network.sh`](./scripts/bench-weak-network.sh): a 48 MB file through a proxy that adds 100 ms round-trip latency and caps **each connection** at 8 Mbit/s — an approximation of a lossy link, where a single TCP stream is slow but several are each about as fast. Fault scenarios were run 4–10 times each; the range is shown.

| | `scp` / `rsync` | ResiliSSH, 1 connection | ResiliSSH, 4 connections (default) |
|---|---|---|---|
| Upload, stable but slow link | 55 s | 63 s | **26 s** |
| Download, stable but slow link | 55 s | 56 s | **22 s** |
| Upload, every connection dropped about every 20 s | `rsync --partial --append` re-run until done: 57–65 s · `scp`: never finishes | 70–94 s | **25–33 s** |
| Upload, every connection goes silent about every 30 s (neither working nor closed) | `rsync` with ssh keep-alive probes: 55–151 s | 62–195 s | **29–73 s** |

What this shows, and what it doesn't:

- With the default parallel connections it is more than twice as fast as `scp`/`rsync` here, and drops or stalls barely slow it down.
- With a **single** connection it has no speed advantage: uploads are about 15% slower than `scp` (each round of blocks is acknowledged and verified before the next) and downloads are on par. A connection that goes silent is cut after about 12 seconds without progress, but with only one connection there is nothing to cover for it while it reconnects. If your link is fine and one stream already fills it, `rsync` is the better tool.
- Letting the server compute hashes matters: on an SFTP-only server, verification has to read everything back and an upload takes almost twice as long (120 s instead of 63 s).
- The proxy cannot reproduce real packet loss, so treat the numbers as a check of the engine, not as a promise for your network. Run the script yourself — it needs no root and touches nothing outside `/tmp`.

## Install

**Requirements:** macOS 10.15 or later, on Apple Silicon or Intel. Developed and tested on recent macOS releases; older versions are untested.

### Download

Grab the `.dmg` for your Mac from [Releases](https://github.com/dushuning/ResiliSSH/releases) and drag ResiliSSH into Applications. There is one download per processor, about 3 MB each: `arm64` for Apple Silicon (M1 and later), `x64` for Intel. Not sure which you have?  → **About This Mac** shows "Chip: Apple M…" or "Processor: Intel…".

> Builds are not signed or notarized. If macOS blocks the first launch, right-click the app and choose **Open**. macOS may also ask once after each update to allow Keychain access — choose **Always Allow**.

### Build from source

```bash
git clone https://github.com/dushuning/ResiliSSH.git
cd ResiliSSH
npm install
npm run app            # installer for this Mac's processor → src-tauri/target/dist/
npm run app:all        # both: Apple Silicon (arm64) and Intel (x64)
```

## Usage

1. **Servers** — add a server or import one from `~/.ssh/config`, then *Test connection*. The first connection asks you to confirm the server's fingerprint.
2. **Transfer** — choose the server, drop one or more files, set the remote folder (end with `/`).
3. Optionally fill in **Then run** with a command to execute after a successful upload.
4. Press **Start upload** (⌘↩). If the network drops, just wait — it reconnects and resumes on its own.
5. Closed the app mid-transfer? Open **History** and press **Resume**.

Keyboard: ⌘1–⌘5 switch pages, ⌘O picks a file, ⌘↩ starts.

## Command line

The same engine is available as `resiliss`, for scripts, CI and machines without a desktop:

```bash
cargo install --path src-tauri/core --bin resiliss     # from source
# the app itself is the command-line tool when it is called by this name; the installer ships the link:
#   ln -s /Applications/ResiliSSH.app/Contents/MacOS/resiliss /usr/local/bin/resiliss

resiliss put app.jar deploy@prod.example.com:/opt/app/      # upload, verified, swapped in atomically
resiliss put dist @prod:/srv/www/ --then 'sudo systemctl reload nginx'   # a whole folder, to a server saved in the app
resiliss get deploy@prod.example.com:/var/backups/db.dump ./backups/
```

Folders keep their structure, files that are already identical are skipped, and `--then` runs a command on the server once everything has arrived (a failing command makes `resiliss` exit non-zero). Interrupted (Ctrl+C, power loss, dropped network)? Run the same command again — it resumes. `resiliss --help` lists the options (`-i` key, `-J` jump host, `-c` connections, `--fast`, `--accept-new`). Passwords come from `RESILISS_PASSWORD` or, for saved servers, the Keychain — never from the command line.

Batch recovery is stored atomically in `saved-batch.json` in the application data directory. Existing WebView recovery data is migrated after a successful save. If the recovery banner reports a save failure, do not rely on resuming the entire batch after quitting.

Replacing an existing remote file requires a safe server-side replacement. If command execution is unavailable, the app stops and preserves both the original file and the verified staging file; use a new destination name or ask the server administrator to enable the required command.

## Where your data lives

| What | Where |
|---|---|
| Passwords & passphrases | macOS Keychain (service `com.resiliss.desktop`) |
| Saved servers, checkpoints, history (last 30) | `~/Library/Application Support/ResiliSSH/` |
| Host keys you trusted in the app | `~/Library/Application Support/ResiliSSH/known_hosts` (your `~/.ssh/known_hosts` is read, never modified) |
| Diagnostic logs | `~/Library/Logs/com.resiliss.desktop/` |

ResiliSSH has no telemetry and makes no network connections other than to the servers you configure.

## Development

Prerequisites: [Rust](https://www.rust-lang.org/tools/install) (stable) and Node.js 20+.

```bash
npm install
npm run tauri dev       # run with hot reload
npm run check:i18n      # every UI string has an English translation
npm run test:frontend   # draft protection and batch recovery regressions
cd src-tauri && cargo test --workspace
```

End-to-end tests run against a throwaway `sshd` on `127.0.0.1` (no root, your `~/.ssh` is untouched): start `scripts/e2e-sshd.sh`, then follow the command printed in its header. CI runs them on every push.

| Layer | Tech |
|---|---|
| Shell | [Tauri 2](https://tauri.app/) |
| Backend | Rust · [ssh2](https://crates.io/crates/ssh2) (libssh2, vendored OpenSSL) · keyring |
| Frontend | TypeScript · Vite, no framework |

**Translations** use the Chinese source text as the key (gettext style): `t("开始上传")` → `src/i18n/en.ts`. To add a language, add a dictionary next to `en.ts`; backend messages use `tr!(zh, en)` in `src-tauri/core/src/i18n.rs`.

Contributions are welcome — see [CONTRIBUTING.md](./CONTRIBUTING.md), and please open an issue to discuss larger changes first. For security problems see [SECURITY.md](./SECURITY.md). See [ROADMAP.md](./ROADMAP.md) for direction and [CHANGELOG.md](./CHANGELOG.md) for history.

## License

[MIT](./LICENSE)
