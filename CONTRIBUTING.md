# Contributing to Ferro

Thanks for helping. Bug reports, fixes, features and docs are all welcome.

## Before you start

- **Bugs:** open an issue with the bug report template. Include your Mac model, macOS
  version, the guest OS and ISO, and the VM's `run.log` (in its bundle; **Show in Finder**
  on the VM page opens it).
- **Features:** open an issue first for anything larger than a small fix, so we can agree
  on the approach before you spend time on it.
- **Security problems:** don't open a public issue. See [SECURITY.md](SECURITY.md).

## Development setup

You need an Apple Silicon Mac on macOS 14 or newer, and Rust 1.88 or newer
(`brew install rust` or [rustup](https://rustup.rs)). Full Xcode isn't required.

```sh
git clone https://github.com/tonorz/ferro.git
cd ferro
cargo run            # builds, signs and launches the app
```

Virtualization.framework only runs binaries signed with the
`com.apple.security.virtualization` entitlement. `cargo run` takes care of that through
`scripts/sign-and-run.sh`. If you build with `cargo build` and run the binary yourself,
sign it first:

```sh
codesign --force --sign - --options runtime --entitlements ferro.entitlements target/debug/ferro
```

Rebuilding replaces the binary with an unsigned one. The app starts each VM by running its
own binary, so a VM started after an unsigned rebuild fails with an entitlement error.
Restart the app with `cargo run` after rebuilding.

x86_64 VMs and the QEMU engine use the QEMU that ships inside Ferro.app. To build it,
run `scripts/build-qemu.sh` once (it needs Python 3.11+ and `pkg-config`; see the README).
It goes into `target/qemu`, which `cargo run` and `scripts/bundle.sh` pick up.

For Shared and Bridged, `scripts/bundle.sh` builds and signs socket_vmnet before
compiling Ferro with the helper's checksum. Use the resulting Ferro.app to test
starting and stopping the helper. To test a development build with an existing
helper, see [Networking](README.md#networking).

To try things without touching your real VMs, point Ferro at another folder:

```sh
FERRO_HOME=/tmp/ferro-test cargo run
```

## Checks

CI runs these on every pull request; run them before you push:

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Ferro is a Cargo workspace: the app at the root, and its own virtual machine monitor in
[`crates/vmm`](crates/vmm) (see its README and `docs/`). The VMM's device models build and
test on Linux as well, so `cargo test -p ferro-vmm` works on any machine.

Most of Ferro talks to Virtualization.framework and AppKit and can't be unit tested.
For changes there, describe in the pull request how you tested them (which guest, what
you clicked), and add screenshots for UI changes.

## Code style

- Formatting is whatever `cargo fmt` produces (see `rustfmt.toml`).
- Match the surrounding code: short doc comments on items, comments that explain *why*
  rather than *what*.
- User-facing text is plain and specific: say what happened and what to do next.
- Keep the one-process-per-VM design: the GUI never touches a running VM directly; it
  launches `ferro --run` and controls it with signals (see the README).

## Pull requests

- Keep each pull request to one change, with a clear title.
- Add a line under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md) for anything users
  will notice.
- Don't bump the version; that happens when a release is cut.

## Releases (maintainers)

Ferro follows [Semantic Versioning](https://semver.org). Releases are cut from `main` by
pushing a tag; `.github/workflows/release.yml` does the rest. To release version `X.Y.Z`:

1. On `main`, set `version = "X.Y.Z"` in `Cargo.toml` and run `cargo check` to update
   `Cargo.lock`.
2. In `CHANGELOG.md`, rename `## [Unreleased]` to `## [X.Y.Z] - YYYY-MM-DD`, add a fresh
   empty `## [Unreleased]` above it, and update the links at the bottom.
3. Check the notes and the packaging locally:
   ```sh
   scripts/release-notes.sh X.Y.Z
   scripts/package.sh            # writes target/dist/
   ```
4. Commit as `Release X.Y.Z`, push it to `main`, then tag that commit and push the tag:
   ```sh
   git tag -a vX.Y.Z -m "Ferro X.Y.Z"
   git push origin main vX.Y.Z
   ```

`scripts/package.sh` builds QEMU with `scripts/build-qemu.sh` first, which takes a few
minutes the first time. Bumping a version in that script (QEMU's or a library's) needs its
new SHA-256 too; Homebrew's formula for it lists one.

The workflow then:

- refuses the tag unless its commit is on `main`, it matches `Cargo.toml`, and
  `CHANGELOG.md` has a section for the version;
- runs `cargo fmt --check`, clippy and the tests;
- builds QEMU from source (cached until `scripts/build-qemu.sh` changes);
- builds `Ferro.app` with QEMU inside, signs it, and notarizes it when signing secrets are set;
- packages `Ferro-X.Y.Z-arm64.dmg`, `Ferro-X.Y.Z-arm64.zip`, `SHA256SUMS` and
  `Ferro-X.Y.Z-qemu-sources.tar` (the source of the QEMU inside the app), and attests the
  app's build provenance;
- publishes a GitHub release with that version's changelog section as its notes.

A version with a suffix, such as `vX.Y.Z-beta.1`, is published as a pre-release.

If a release fails, fix the problem on `main`, then delete and re-create the tag:
`git push --delete origin vX.Y.Z`, `git tag -d vX.Y.Z`, and tag again.

### Signing and notarization

Without secrets, release builds are signed ad hoc and users must approve the first launch.
To ship builds that open without warnings, add these repository secrets
(**Settings → Secrets and variables → Actions**):

| Secret | Value |
|---|---|
| `MACOS_CERTIFICATE_P12` | Your *Developer ID Application* certificate exported from Keychain Access as `.p12`, base64-encoded: `base64 -i cert.p12 \| pbcopy` |
| `MACOS_CERTIFICATE_PASSWORD` | The password you set when exporting the `.p12` |
| `NOTARY_APPLE_ID` | The Apple ID of your developer account |
| `NOTARY_TEAM_ID` | Your team ID, from [developer.apple.com/account](https://developer.apple.com/account) |
| `NOTARY_PASSWORD` | An [app-specific password](https://support.apple.com/102654) for that Apple ID |

The same variables work locally:
`FERRO_SIGN_IDENTITY="Developer ID Application: …" NOTARY_APPLE_ID=… NOTARY_TEAM_ID=… NOTARY_PASSWORD=… scripts/package.sh`.

## Changing the icon

The logo and icon live in `assets/` as SVGs. After editing `assets/icon/*.svg`, run
`scripts/make-icons.sh` to regenerate `Ferro.icns` and the Dock PNG, and commit the results.

## License

By contributing, you agree that your contributions are licensed under the same terms as
the project: MIT or Apache-2.0, at the user's option.
