# Roadmap

> **Positioning:** get files to your server reliably — and know they arrived intact.
>
> Every feature should make transfers *more reliable*, *more trustworthy*, or *easier to get right*.
> Anything that turns ResiliSSH into a file manager, a terminal or a deployment system is out of scope.

## Shipped

### v1.0.0 — 2026-07
Single-file SFTP upload/download, 1 MB block resume, automatic reconnect, SHA-256 verification, saved connections, history, dark mode.

### v1.1.0 — 2026-10
- **Security:** host key verification with fingerprint confirmation; passwords in the macOS Keychain
- **Reliability:** unlimited reconnect for network errors only; non-blocking UI; connect timeout; keepalive during hashing; verify-only resume; diagnostic log file
- **Interface:** sidebar layout, block map, activity log, history with resumable transfers
- **Transfer:** bookmarked/recent remote folders, post-transfer command, multi-file upload queue, batch download, folder upload and download
- **Preflight:** free-space check on the destination (remote or local), skip files that are already identical (SHA-256) in both directions
- **Recovery:** offer to resume unfinished transfers on launch
- **Privacy:** per-server "remember password in Keychain" option
- **i18n:** English and Chinese UI
- **Internals:** persistent remote file handle + adaptive write size (≈3× faster at 100 ms RTT), Content Security Policy, frontend split into modules, end-to-end tests against a real `sshd`, run in CI on every push

### v1.2.0 — 2026-10
- **Jump hosts** (ProxyJump), multi-hop, imported from `~/.ssh/config`
- **Safe replace**: uploads and downloads go to a temporary file, swapped in after verification
- **Stay awake**: no idle sleep during transfers
- **Transfer receipt**: copy/save a verified-transfer record
- **Batches**: one confirmation, overall progress (also on the Dock icon), one history entry and one notification per batch
- **First run**: one-click import from `~/.ssh/config`

See [CHANGELOG.md](./CHANGELOG.md) for details.

### v2.0.0 — 2026-11
- **Faster on bad links**: parallel connections, server-side verification, only changed blocks
- **Unattended**: whole batches resume after a restart, immediate reconnect on network change
- **Command line**: `resiliss put / get` on the same engine

## Project health

Releases are **not signed or notarized**, and this is not planned (it needs a paid Apple Developer membership). The cost to users: macOS asks for confirmation on first launch, and asks again for Keychain access after each update. The README explains both.

## Later / maybe

bandwidth limit · keep running from the menu bar · Linux build of the command-line tool · Windows & Linux desktop builds (Tauri supports them; needs testing and packaging) · rolling-checksum delta for files whose content shifts · closing the remaining gap on a single upload connection (fixed set-up round trips: about 2 s more than `scp` at 100 ms round trip, independent of file size) · replacing an existing file on SFTP-only servers (needs the `posix-rename@openssh.com` extension, which libssh2 implements but the `ssh2` crate does not expose as of 0.9.7; until then such a replacement is refused before any data is sent) · a Homebrew cask.

## Out of scope

These are deliberate non-goals — good tools already exist for them:

- Dual-pane file manager / FileZilla replacement
- SSH terminal, port forwarding
- Deployment orchestration: multi-server fan-out, pipelines, watching folders for changes
- Two-way sync

Issues and pull requests that fit the positioning are very welcome. For anything on the "Later / maybe" list, comment on (or open) an issue so we don't duplicate work.
