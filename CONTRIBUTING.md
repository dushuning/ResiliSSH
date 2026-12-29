# Contributing to ResiliSSH

Thanks for helping. Bug reports, fixes, translations and documentation are all welcome.

## Before you start

- **Larger changes: open an issue first.** ResiliSSH has a deliberately narrow scope — getting files to a server reliably and proving they arrived intact. [ROADMAP.md](./ROADMAP.md) lists what is planned and what is explicitly out of scope (file manager, terminal, deployment orchestration, two-way sync). An issue saves you from writing something that cannot be merged.
- **Security problems:** see [SECURITY.md](./SECURITY.md) for what to include and what to hold back.
- **Bug reports** are most useful with: the app version, macOS version, what the server is (OpenSSH version, SFTP-only or not, jump host or not), and the log from the app's Log page ("Copy log"). Copying hides known identities, paths and command output; please still look it over before posting.

## Setup

Prerequisites: macOS, [Rust](https://www.rust-lang.org/tools/install) (stable) and Node.js 20.

```bash
npm ci
npm run tauri dev        # the app, with hot reload
```

## Layout

| Path | What lives there |
|---|---|
| `src-tauri/core/` | `resiliss-core`: the transfer engine, checkpoints, saved servers and the command line. No UI framework. |
| `src-tauri/src/` | The Tauri shell: IPC commands and turning engine progress into UI events. |
| `src/` | Frontend (TypeScript, no framework). `src/app/` is logic, `src/ui/` is rendering. |
| `tests/frontend/` | Frontend tests; they compile the real modules and replace only the IPC/DOM boundary. |
| `src/styles/` | Page and control styles. Import order lives in `src/style.css` and shared colors in `src/theme.css`. |
| `tests/browser/` | Offline smoke tests for the production bundle with synthetic Tauri responses. |
| `scripts/` | Test `sshd`, benchmarks, packaging. |

## Checks

CI runs these checks before merging. The browser tests use an installed Google Chrome. They cover both languages, both themes and the minimum and default window sizes. Set SCREENSHOTS to an output directory to save previews. Verify native dialogs, Keychain prompts and window controls in the macOS app separately.

```bash
npm run build
npm run test:ui
npm run test:frontend
npm run check:i18n                    # every UI string has an English translation

cd src-tauri
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

**End-to-end tests** run against a throwaway `sshd` on `127.0.0.1`. It needs no root and does not touch `~/.ssh`.

```bash
scripts/e2e-sshd.sh      # leave running in one terminal

# in another terminal, from src-tauri/
RESILISS_E2E_PORT=2299 \
RESILISS_E2E_KEY=/tmp/resiliss-sshd/client_ed25519 \
RESILISS_E2E_HOSTKEY=/tmp/resiliss-sshd/host_ed25519.pub \
cargo test -p resiliss-core e2e -- --test-threads=1
```

Without those variables the end-to-end tests are skipped, not failed. The SFTP-only server tests and their environment are in `.github/workflows/ci.yml`.

**Dependencies** are audited in CI with [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) (known vulnerabilities, licenses, sources; rules in `src-tauri/deny.toml`) and `npm audit`. A new dependency needs a reason in the pull request: what it is for and why the existing ones do not cover it.

**Performance changes** should come with numbers from `scripts/bench-local.sh` (engine overhead on loopback) or `scripts/bench-weak-network.sh` (slow, lossy link), before and after.

## Conventions

- **A change to transfer behaviour needs a test that fails without it** — end-to-end where the behaviour depends on a real server, a unit test otherwise.
- **Comments explain why, not what.** Code comments and commit messages in this repository are written in Chinese; English is fine in pull requests, and nobody will ask you to translate.
- **Never cap network retries.** A transfer keeps retrying until it succeeds or the user stops it; only errors that retrying cannot fix (authentication, permissions, a changed source file) end it.
- **UI strings** use the Chinese source text as the key: `t("开始上传")`, translated in `src/i18n/en.ts`. Backend messages use `tr!(zh, en)`. Do not hard-code display strings.
- **Rust**: default `rustfmt`, no clippy warnings. **TypeScript**: `strict`, no framework.
- **Commits** follow `type(scope): summary` (`feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `build`, `ci`).
- User-visible changes get a line under `[Unreleased]` in [CHANGELOG.md](./CHANGELOG.md), written for users rather than for developers.

## Releasing (maintainers)

1. In `CHANGELOG.md`, rename `[Unreleased]` to the version and date, and add a new empty `[Unreleased]`.
2. Set the same version in `src-tauri/tauri.conf.json`, both `Cargo.toml` files and `package.json`.
3. Tag the commit `vX.Y.Z` and push the tag. The release workflow builds both installers (`arm64`, `x64`) and creates a **draft** release with the changelog section and checksums.
4. Download the installers from the draft, check that they open and transfer a file, then publish.

`npm run app:all` builds the same installers locally into `src-tauri/target/dist/`.

## License

By contributing you agree that your contribution is licensed under the [MIT License](./LICENSE).
