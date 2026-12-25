# Security Policy

ResiliSSH handles SSH credentials and writes files on your servers, so security reports are taken seriously.

## Supported versions

Fixes are released for the latest version only. Please check that the problem still exists there before reporting.

## Reporting a vulnerability

Open an issue on the repository. This project has no private reporting channel.

If publishing the details would put users at risk before a fix is out, describe the problem in general terms in the issue (what is affected, how serious) and leave out the steps to exploit it; say that you have more details, and a way to pass them on privately will be arranged there.

Helpful to include:

- the app version and macOS version;
- what an attacker needs (a malicious server, a file with a crafted name, local access, a network position…);
- steps to reproduce, or a proof of concept (see above about what to hold back);
- what the impact is.

This is a volunteer project. You can expect an acknowledgement within a week, and an honest answer about whether and when it will be fixed. You will be credited in the release notes unless you prefer otherwise.

## What counts

In scope, for example:

- credentials (passwords, key passphrases) leaving the Keychain or the process in a way the user did not ask for: logs, the UI layer, files on disk, the clipboard;
- a server or a jump host being accepted without its host key having been verified or explicitly trusted;
- a malicious server, or a crafted file or directory name, causing files to be written outside the chosen destination, or commands to be executed that the user did not write;
- a transfer reported as verified when the file at the destination differs from the source;
- an existing file at the destination being lost or left half-written.

Out of scope:

- an attacker who already controls your macOS user account (they can read the Keychain entries and your SSH keys directly);
- weaknesses of the SSH server's own configuration;
- vulnerabilities in dependencies that cannot be reached from ResiliSSH — though a report is still welcome, and dependencies are audited in CI.

## How ResiliSSH handles sensitive data

- Passwords and key passphrases are stored only in the macOS Keychain (service `com.resiliss.desktop`), never in the app's own files.
- Host keys are checked against your `~/.ssh/known_hosts` (read, never modified) and the app's own list of keys you trusted. An unknown or changed key stops the connection until you decide.
- The app has no telemetry and makes no network connections other than to the servers you configure.
- Passwords and passphrases are not meant to appear in any log. "Copy log" additionally hides known identities, paths and command output, but review what remains before sharing it. If you find a secret in a log, that is a vulnerability — please report it.
