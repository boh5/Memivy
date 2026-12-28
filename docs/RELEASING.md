# Releasing Memivy

Pushing a version tag starts the release workflow. It builds a DMG, a signed updater archive and a version manifest, then creates
a stable GitHub Release directly after verification succeeds. Test local artifacts
before pushing the release tag.

Packages target Apple Silicon and macOS 26+. They are ad-hoc signed, without Apple
notarization. Building them does not require an Apple Developer account.

## Repository setup

Before the first release:

- Enable GitHub Actions and private vulnerability reporting in `boh5/memivy`.
- Use read-only workflow permissions by default. The dispatch and publish jobs request the write access they need; no additional secret is required.
- Protect `main` with the CI check, using its name from a completed run, and restrict release tags to maintainers.

## Updater signing setup (once)

The updater signature is independent of Apple code signing and costs nothing.
Keep the existing key pair: changing its public key prevents already-installed
clients from accepting new updates. Back up the private key outside the repository.

In [repository Actions secrets](https://github.com/boh5/memivy/settings/secrets/actions),
choose **New repository secret** and add:

- `TAURI_SIGNING_PRIVATE_KEY`: the complete private-key file contents, not its path.
- `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`: only if the key has a password.

The public key belongs in `src-tauri/tauri.release.conf.json`. Never put the private
key in source, release assets, logs or chat. GitHub builds use the two secrets only
for packaging. Local builds can use an absolute file path without printing the key:

```sh
export TAURI_SIGNING_PRIVATE_KEY="$HOME/.config/memivy-release/updater.key"
npm run build:release
```

If setting up a different project, generate its own key with `npm run tauri --
signer generate --ci -w /private/path/updater.key`; do not regenerate this project's
existing key for each release. The current key has no password; file permissions
and GitHub Secrets protect it.

## 1. Prepare the version

Update the version in `package.json`, the root entries in `package-lock.json`,
`Cargo.toml`, the workspace packages' entries in `Cargo.lock`, and
`src-tauri/tauri.conf.json`. Add a `## <version>` entry to `CHANGELOG.md` describing
what changed for users. The release workflow uses that entry as its release notes.

With the [build prerequisites](../CONTRIBUTING.md#run-the-app-locally) installed, run:

```sh
npm ci
cargo fetch --locked
npm run release:check
npm run i18n:check
npm run test:core-assets
python3 scripts/verify_restore.py
npm run build:release
```

`release:check` validates version and license metadata. The core suite runs the
Rust checks, UI tests, frontend build, and data regression checks. The release
build writes the DMG and its `.sha256` file to `target/release/bundle/dmg/`.
Tauri also writes `Memivy.app.tar.gz` and `Memivy.app.tar.gz.sig` beside the built
app under the Cargo target's `aarch64-apple-darwin/release/bundle/macos/` directory.
CI uses `scripts/prepare-update.mjs` to copy those artifacts and generate
`latest.json` with a fixed URL for that version. Both packages contain the same app.
Before uploading, CI uses Minisign to verify the actual archive against the shipped
public key, without rebuilding the application in test mode. The ordinary Rust
suite continues to test downloads, tampering and retries through Tauri's updater.
To check a local archive, install Minisign (`brew install minisign`) and run:

```sh
node scripts/verify-update.mjs target/aarch64-apple-darwin/release/bundle/macos/Memivy.app.tar.gz
```

Review dependency vulnerabilities and check for accidentally included secrets.
Commit the release changes, merge them into `main`, and wait for CI to pass.

After local artifact validation and successful CI on `main`, create the annotated
release tag as described below. The normal tagged release workflow verifies and
packages that exact commit before publishing. Its disposable macOS runner also
checks upgrading the signed 0.1.6 baseline into the local Markdown Vault, including
non-destructive startup, lossless migration, archived backup, saved material, drafts,
settings, restart, and 4-tool MCP serving. This automated check does not establish
interactive Gatekeeper, permission or in-app updater acceptance. Keep those
results separate from package verification.

## 2. Validate before publishing

Test the locally built DMG and updater artifacts before pushing a tag. Follow
[Install Memivy (Chinese)](../README.zh-CN.md#安装), including checksum verification.
Use another supported Mac or a separate macOS test account without development
tools or cached models.

Use sample notes and check the following:

- Install and open the app, including the macOS first-launch exception.
- Save notes without configuring a model. Restart and confirm they are still there.
- Type Chinese text, open the quick window with the global shortcut, and continue in the main window.
- Try voice input with microphone permission allowed and denied. Download the local models, load them, and retry an interrupted download.
- Ask AI about saved notes. Follow its sources, inspect a memory change, and undo it.
- Confirm MCP starts enabled and can be disabled. Use another AI app to save and search a memory while enabled.
- Back up and restore a library. Replace an existing installation with the new app and check that its notes, drafts, and settings are preserved.

Also test upgrading a release that already contains the updater in the separate
test account. Use settings → App updates: check, download, then restart and install.
Use a controlled test feed and a test-only build configuration for unpublished
artifacts, never by changing the production latest release or replacing your
daily installation. Verify:

- Both windows' drafts, notes, settings and cached models survive.
- Active recording, transcription and background work defer installation.
- Start the update with an MCP client still connected. Verify Memivy pauses new
  MCP requests to its library, lets active requests finish and closes its MCP
  sessions, then installs the update and restarts.
- Verify the client stays open and its MCP settings are preserved. If the client
  supports automatic reconnect, verify the connection resumes and both Memivy
  tools work. Otherwise reconnect in the client using its existing settings and
  verify both tools.
- Network or signature failure leaves the running app usable and supports retry.
- A read-only installation or an app launched from a DMG reports installation failure.
- Gatekeeper prompts, administrator authorization and microphone permissions are
  recorded separately after update and after another launch. Ad-hoc signing does
  not guarantee permission continuity; updater signatures do not change that.

Record results, failures and any unverified scenarios in `DEVELOPMENT_PLAN.md`.

## 3. Publish

Create an annotated `v<version>` tag on the checked commit on `main` and push
`main` and the tag. A short **Queue release** run starts the **Release** workflow
on `main`, passing the tag and its exact commit SHA. This keeps the build cache
reusable across versions; both verification and packaging check out that SHA,
and packaging checks that the tag matches and the commit belongs to `main`.
The first run or a toolchain/dependency change can still require a cold build.
Verification and packaging run sequentially on a single macOS runner to avoid
arm64 runner contention and share the build cache;
only after both succeed does it publish the DMG, checksum, updater archive,
signature and `latest.json` as a stable release marked **Latest**. No draft or
manual publication step is used.

A tag push authorizes public release. Download the public DMG and verify its
checksum, then check that the public update manifest refers to the same version.
The workflow refuses to overwrite an existing release. Rerun a failed job only
when no source change is needed and the release has not been created; otherwise
prepare a new version. Do not replace published assets in place.

Keep published tags and binaries unchanged. If a fix is needed, release a new
version. Release builds check for updates shortly after startup and every 24 hours
while running, then download and verify available updates automatically. Users can
disable this in Settings → General → App updates and still check manually.
Installation and restart always require a user action. Downloaded updates are
kept in memory until the app exits. Users on a release without the updater must
manually install an updater-enabled release once. The DMG remains the fallback.

## Storage & legacy upgrade compatibility

Since `0.2.0`, Memivy stores user memories and originals as plain Markdown files
in a portable local folder (default `~/Memivy`), keeping disposable FTS5 search
cache, conversations, drafts, and 2PC undo history under
`~/Library/Application Support/com.memivy.app/vaults/<vault_id>/`.

Users upgrading from `0.1.2`–`0.1.14` (SQLite schema 1–3 `memivy.db`) keep their
original database untouched until they confirm the built-in lossless migration.
Migration copies memories, originals, collections, pins, version history, trash,
conversations, and drafts into the new Markdown folder offline (zero AI calls) and
archives the original `memivy.db` into `~/Library/Application Support/com.memivy.app/legacy/`.
Downgrading to `0.1.x` requires restoring an archived `0.1.x` database backup.
