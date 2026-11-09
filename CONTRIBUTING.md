# Contributing

Development currently targets Apple Silicon Macs. Install Xcode and its command line tools, [rustup](https://rustup.rs/), and [mise](https://mise.jdx.dev/). The Rust version, Clippy, and rustfmt are pinned in `rust-toolchain.toml`. Run commands from the repository root.

```sh
mise run run
mise run check
mise run package
```

The first Cargo command installs the pinned Rust toolchain if needed. Changelog tasks install their pinned git-cliff version through mise without replacing a system installation. To prepare those tools ahead of time, run `mise install --include-task-tools`.

## Developer commands

| Command | Purpose |
| --- | --- |
| `mise run run` | Start the desktop app in development mode. |
| `mise run fmt` | Format all Rust code with rustfmt defaults. |
| `mise run fmt-check` | Check formatting without modifying files. |
| `mise run clippy` | Lint all workspace targets and features, treating warnings as errors. |
| `mise run test` | Run workspace tests and doc tests. |
| `mise run doc` | Build workspace docs and reject documentation warnings. |
| `mise run check` | Run formatting, Clippy, tests, and docs sequentially, matching CI. |
| `mise run build` | Build the optimized desktop executable. |
| `mise run package` | Build `dist/Halfstep.app` and `dist/Halfstep-macos-arm64.zip`. |
| `mise run duplicates` | Inspect dependency versions that appear more than once. |
| `mise run audit` | Check `Cargo.lock` against current RustSec advisories. Requires `cargo-audit`. |

Keep `Cargo.lock` committed. Build, run, test, documentation, and dependency inspection tasks use `--locked`, so dependency resolution cannot silently change. Use `cargo update` deliberately when updating dependencies, then run `mise run check`.

The optional audit tool can be installed with `cargo install cargo-audit --locked --version 0.22.2`. An audit fetches the current advisory database and needs network access. CI does not run an audit on every build; Dependabot checks Cargo and GitHub Actions updates weekly.

## Commits and changelog

Use [Conventional Commits](https://www.conventionalcommits.org/), such as `feat(capture): add window selection`, `fix(macos): handle cancelled permission requests`, or `docs: explain local setup`. Common types are `feat`, `fix`, `perf`, `docs`, `refactor`, `test`, `build`, `ci`, `chore`, `style`, and `revert`. Mark breaking changes with `!` or a `BREAKING CHANGE:` footer.

```sh
mise run changelog
mise run changelog:update
```

The first command previews unreleased commits. The second regenerates `CHANGELOG.md` from Git history, including release tags. Both reject commits that do not follow the convention; merge commits are skipped and default `git revert` messages are read as `revert:`. Generated entries include maintenance changes, so setup and dependency changes remain visible. Review generated text before committing it. No Git hooks are installed or required.

For a release, update the workspace version, run the checks, and review the development package. Run `mise run changelog:update -- --tag v0.1.0` with the intended version to write a release section before committing it and creating that tag. At a tagged commit, `mise run release-notes` writes `dist/RELEASE_NOTES.md` for that release. A full Git history and tags are required for accurate notes.

## CI and local validation

The GitHub workflow runs the same checks on a macOS 26 Apple Silicon runner for pull requests, version tags, and manual runs (Run workflow in the Actions tab). Pushes to main do not start it, since macOS runner minutes are limited; `mise run check` is the local gate. Outside pull requests it then packages the development app with the image's Xcode 26 (Icon Composer assets need Xcode 26, and its actool crashed on a macOS 15 runner), and uploads a zip plus generated notes. Manual builds contain an unreleased preview; version tag builds contain that release's notes. The workflow does not publish GitHub releases or commit generated files.

An uploaded build is a development artifact. Validate screen capture permissions, the captured display, and the visible app behavior on a real Mac when changing those paths. Automated tests cannot establish that system permission dialogs or ScreenCaptureKit sessions behave correctly.
