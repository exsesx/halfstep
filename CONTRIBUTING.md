# Contributing

Development currently targets Apple Silicon Macs. Install Xcode and its command line tools, [rustup](https://rustup.rs/), and [mise](https://mise.jdx.dev/). `rust-toolchain.toml` selects the stable Rust channel with Clippy and rustfmt. Run commands from the repository root.

```sh
mise run start
mise run check
mise run package
```

The first Cargo command installs the stable Rust toolchain if needed. Changelog tasks install their pinned git-cliff version through mise without replacing a system installation. To prepare those tools ahead of time, run `mise install --include-task-tools`.

## Developer commands

| Command | Purpose |
| --- | --- |
| `mise run start` | Start the desktop app in development mode. |
| `mise run fmt` | Format all Rust code with rustfmt defaults. |
| `mise run fmt-check` | Check formatting without modifying files. |
| `mise run comments` | Enforce the inline comment policy and ratchet ([ADR 0006](docs/adr/0006-comment-policy-and-ratchet.md)). |
| `mise run comments-ratchet` | Tighten `.comment-ratchet.json` after removing legacy inline comments. |
| `mise run licenses` | Check that every crate linked into the app has an accepted license and its notice text. |
| `mise run clippy` | Lint all workspace targets and features, treating warnings as errors. |
| `mise run test` | Run workspace tests and doc tests. |
| `mise run doc` | Build workspace docs and reject documentation warnings. |
| `mise run check` | Run formatting, comment and license checks, Clippy, tests, and docs sequentially, matching CI. |
| `mise run build` | Build the optimized desktop executable. |
| `mise run package` | Build `dist/Halfstep.app` and `dist/Halfstep-macos-arm64.zip`. |
| `mise run install` | Package, then replace `/Applications/Halfstep.app`. Quits a running Halfstep first and reopens it afterward. |
| `mise run duplicates` | Inspect dependency versions that appear more than once. |
| `mise run audit` | Check `Cargo.lock` against current RustSec advisories. Requires `cargo-audit`. |

Keep `Cargo.lock` committed. Build, run, test, documentation, and dependency inspection tasks use `--locked`, so dependency resolution cannot silently change. Use `cargo update` deliberately when updating dependencies, then run `mise run check`.

The optional audit tool can be installed with `cargo install cargo-audit --locked --version 0.22.2`. An audit fetches the current advisory database and needs network access. CI does not run an audit on every build; Dependabot checks Cargo and GitHub Actions updates weekly.

## Commits and changelog

Use [Conventional Commits](https://www.conventionalcommits.org/), such as `feat(capture): scale display previews`, `fix(macos): handle cancelled permission requests`, or `docs: explain local setup`. Common types are `feat`, `fix`, `perf`, `docs`, `refactor`, `test`, `build`, `ci`, `chore`, `style`, and `revert`. Mark breaking changes with `!` or a `BREAKING CHANGE:` footer.

```sh
mise run changelog
mise run changelog:update
```

The first command previews unreleased commits. The second regenerates `CHANGELOG.md` from Git history, including release tags. Both reject commits that do not follow the convention; merge commits are skipped and default `git revert` messages are read as `revert:`. Generated entries include maintenance changes, so setup and dependency changes remain visible. Review generated text before committing it. No Git hooks are installed or required.

For a release, update the workspace version, run the checks, and review the development package. Run `mise run changelog:update -- --tag v0.1.0` with the intended version to write a release section, then commit it. Before creating the tag, require a green `workflow_dispatch` run on that exact release commit, including packaging on macOS 26 and checks on macOS 15. If the commit changes, run the workflow again. The tag must be `v` followed by the workspace version; CI rejects a mismatch. At a tagged commit, `mise run release-notes` writes `dist/RELEASE_NOTES.md` for that release. A full Git history and tags are required for accurate notes.

## Signing and notarization

Packaging requires Xcode 26 and a numeric `major.minor.patch` version, with at most four, two, and two digits respectively. Prerelease and build-metadata suffixes are rejected because the same version is used for `CFBundleVersion`. Cargo's configured target directory is respected; packaging builds explicitly for `aarch64-apple-darwin`. Release packaging remaps home, registry, and checkout paths in Rust diagnostics without changing development builds.

| Environment variable | Purpose |
| --- | --- |
| `HALFSTEP_CODESIGN_IDENTITY` | Certificate name or SHA-1 from `security find-identity -v -p codesigning`. Set `-` for ad-hoc signing. If unset, use the single distinct Apple Development identity, or fall back to ad-hoc. |
| `HALFSTEP_REQUIRE_SIGNING_IDENTITY` | Set to `1` for distribution builds to refuse ad-hoc signing. Defaults to `0` for development. |
| `HALFSTEP_NOTARY_PROFILE` | Optional existing `notarytool` keychain profile. When set, submit the signed app, wait for acceptance, and staple and validate the ticket before creating the final zip. Requires `HALFSTEP_CODESIGN_IDENTITY` to be set. Failures stop packaging. |

Certificate builds enable the hardened runtime, request a secure timestamp when `HALFSTEP_NOTARY_PROFILE` is set (it needs the network), and include only the microphone audio-input entitlement. No JIT or library-validation exception is needed for the current native Rust/Metal renderer. Ad-hoc builds need no signing credentials and skip timestamping and notarization. A certificate signing operation may ask for Keychain access.

For distribution, use a Developer ID Application identity and a previously configured notarization profile:

```sh
HALFSTEP_CODESIGN_IDENTITY='Developer ID Application: Your Name (TEAMID)' \
HALFSTEP_REQUIRE_SIGNING_IDENTITY=1 \
HALFSTEP_NOTARY_PROFILE='your-notary-profile' \
mise run package
```

Without `HALFSTEP_NOTARY_PROFILE`, packaging skips notarization and labels the result for local testing. Configure the profile separately with `xcrun notarytool store-credentials`; do not put Apple credentials in the repository. The bundle includes `LICENSE`, a `THIRD_PARTY_NOTICES.md` generated from the locked dependencies, and the Rust standard library's notices.

When `mise run licenses` reports a crate, review its license before adding it to `ACCEPTED` in `scripts/third-party-notices.py`. If the crate ships no license file, add its repository's text to `packaging/licenses`.

Moving from the Apple Development certificate to Developer ID changes the app's designated requirement. Users must re-grant Screen Recording, Microphone, and Speech Recognition access once. Include this migration in that release's notes and verify the permission flows on a real Mac.

## CI and local validation

The GitHub workflow runs the same checks on a macOS 26 Apple Silicon runner for pull requests, version tags, and manual runs (Run workflow in the Actions tab). Pushes to main do not start it, since macOS runner minutes are limited; `mise run check` is the local gate. Tags and manual runs also check on macOS 15 without packaging. Packaging runs on macOS 26 for tags, manual runs, and pull requests changing `scripts/**`, `packaging/**`, `.github/workflows/ci.yml`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `mise.toml`, or the root `Cargo.toml`. It uses the image's Xcode 26 (Icon Composer assets need Xcode 26, and its actool crashed on a macOS 15 runner), then uploads only the generated notes. Manual and pull-request runs contain an unreleased preview; version tag runs contain that release's notes. The ad-hoc signed app bundle is built to check packaging and is not uploaded, so CI needs no certificate or notarization credentials. The workflow does not publish GitHub releases or commit generated files.

To try a build, run `mise run package` locally. Validate screen capture permissions, the captured display, and the visible app behavior on a real Mac when changing those paths. Automated tests cannot establish that system permission dialogs or ScreenCaptureKit sessions behave correctly.
