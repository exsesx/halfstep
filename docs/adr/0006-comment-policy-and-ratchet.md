# 0006: Inline comment policy and ratchet lint

Status: Accepted

## Context

Inline `//` comments drift out of sync with the code, repeat what the code already says, or excuse workarounds that should be tracked and fixed. At the same time, Halfstep relies on rustdoc (`///` and `//!`) as its API and architecture documentation (enforced by `cargo doc` with `-D warnings`), and requires `// SAFETY:` comments on `unsafe` blocks and FFI methods.

## Decision

- **Ban non-doc inline comments (`//` and `/* ... */`)** across `apps/` and `crates/`.
- **Exempt rustdoc** (`///`, `//!`, `/** ... */`, `/*! ... */`) and **`// SAFETY:` blocks** (a `// SAFETY:` comment and its immediately following continuation lines).
- **Capture architectural decisions in `docs/adr/`** instead of inline comments, and file tracked issues for any workaround that needs a real fix.
- **Enforce via a strict ratchet** (`scripts/check-comments.py` and `.comment-ratchet.json`), run by `mise run comments` and included in `mise run check` (which CI runs on every PR):
  - Every file not listed in `.comment-ratchet.json` has a limit of `0` (no new comments in new files).
  - Increasing any file's count fails the check.
  - Lowering a file's count fails until `.comment-ratchet.json` is tightened via `mise run comments-ratchet` (`python3 scripts/check-comments.py --update`), so freed budget can never be reused later.
  - `--update` refuses to raise any count.
