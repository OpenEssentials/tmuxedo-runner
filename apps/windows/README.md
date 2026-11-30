# tmuxedo for Windows

A tray app that keeps this PC's terminals reachable from tmuxedo: from your phone and any browser.
It ships the Rust `tmuxedo-runner` from this repository beside itself (it never reimplements it) and
supervises it. It follows tmuxedo for Mac ([apps/mac](../mac/README.md)) feature for feature where
Windows allows it. It is built with [Tauri 2](https://tauri.app).

**Status: early.** The core is unit-tested on every OS; the Windows calls are type-checked, and this
repository's CI is their first run on a real Windows host. There is no installer or update feed yet.

## What it does

- **Pair this PC**: a QR code for the tmuxedo phone app, a passkey (Windows Hello), or a link in a
  browser. The credential is bound to a machine key held by Windows (the TPM through the Microsoft
  Platform Crypto Provider, else the software key provider, and the app says which), so a copied token is
  useless anywhere else. The token itself lives in Windows Credential Manager.
- **Supervises the runner**: starts `tmuxedo-runner.exe` `--managed` (no self-update; the app updates
  as a whole), hands it one end of a private pipe for signing connection proofs, restarts it with
  backoff, and stops for good when the server refuses this PC.
- **Checks what it runs**: a signed app only starts a runner signed by the same publisher; an unsigned
  development build may start an unsigned runner; a broken signature never runs.
- **The holder**: your terminals live in the runner's holder, registered as a logon task, so they
  survive quitting the app and ordinary updates.
- **Dashboard**: machine status, sessions and agents (working / needs you / done / idle) from the
  runner's local API over a named pipe, links into tmuxedo, the log, and About.
- **Settings**: where terminals run (as you, or as a separate locked-down Windows user through the
  `tmuxedo-helper` service, with the folders you grant), watch-only mode, notifications, SSH keys for
  the runner's agent, Unpair, and a **kill switch**. New sessions offer PowerShell, Command Prompt and
  your WSL distributions.
- **Confirm on this PC**: optional Allow / Deny (behind Windows Hello) before remote control.

## Layout

| Path | What it is |
|---|---|
| `core/` | The app's logic as a library (`tmuxedo-windows-core`): machine key, token store, signer, runner launch, pairing, dashboard model, settings, notices. Pure parts are tested on any OS; the Windows implementations are in `core/src/win/`. |
| `app/` | The Tauri shell: tray, window (`app/ui/`), toasts, Windows Hello and the folder picker. Builds on Windows only. |
| `app/tools/rc-check-only.sh` | A resource-compiler stand-in for **type-checking** the shell from Linux. Never use it to build. |

## Build and test

The core, on any OS:

```sh
cd apps/windows
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

The app, on Windows 10 or 11 with the Rust MSVC toolchain and the WebView2 runtime (Windows 11 has it):

```powershell
cd runner
cargo build --locked --release --bin tmuxedo-runner
cd ..\apps\windows\app
cargo build --locked --release
copy ..\..\..\runner\target\release\tmuxedo-runner.exe target\release\
target\release\tmuxedo-windows.exe
```

The app looks for `tmuxedo-runner.exe` beside itself. `TMUXEDO_SERVER` points it at another tmuxedo
server (the default is tmuxedo.dev).

From Linux, the shell can be type-checked (not built) with
`RC_x86_64_pc_windows_gnu=$PWD/tools/rc-check-only.sh cargo check --target x86_64-pc-windows-gnu` in `app/`.

CI (`.github/workflows/ci.yml`, job `windows-app`) runs the core's checks, builds the runner and the
app **unsigned** on `windows-latest`, and checks that the app really is unsigned.

## Signing your own build

Builds from this repository are unsigned. Windows SmartScreen warns before running them, and a signed
app refuses an unsigned runner, so sign both executables with the same identity or neither.

To sign with your own certificate, create `app/tauri.signing.local.json` (it is gitignored) naming the
command that signs one file, `%1` being its path, for example:

```json
{
  "bundle": {
    "active": true,
    "windows": {
      "signCommand": "signtool sign /fd sha256 /tr http://timestamp.example /td sha256 /n \"Your Publisher\" %1"
    }
  }
}
```

then build with the Tauri CLI (`cargo install tauri-cli --version "^2" --locked`) from `app/`:

```powershell
cargo tauri build --config tauri.signing.local.json
```

and sign `tmuxedo-runner.exe` with the same command before placing it beside the app. Distributing a
signed build is up to whoever signs it.

## Licences

The app's code is under this repository's licence (see the root `LICENSE` and `NOTICE`). Tauri and the
crates it bundles are MIT or Apache-2.0.
