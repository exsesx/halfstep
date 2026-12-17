#!/usr/bin/env python3
"""Ratchet lint banning non-doc Rust comments outside `// SAFETY:` blocks.

Rustdoc (`///`, `//!`, `/** ... */`, `/*! ... */`) and `// SAFETY:` blocks on
unsafe code are allowed. Every other `//` or `/* ... */` comment line counts
against `.comment-ratchet.json`. New files default to 0, counts may never go
up, and lowering a file's count requires tightening the baseline with
`--update` so freed budget cannot be reused later.
"""

from __future__ import annotations

import argparse
import json
import pathlib
import sys
from typing import Iterator

ROOTS = ("apps", "crates")
BASELINE_FILE = ".comment-ratchet.json"


def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def _is_raw_string_start(source: str, i: int) -> tuple[bool, int]:
    """Return (True, quote_index) if `source[i:]` starts a raw string literal."""
    n = len(source)
    if source[i] != "r":
        return False, i

    # Must not be part of an identifier, except as `br#"` or `cr#"`.
    if i > 0 and _is_ident_char(source[i - 1]):
        if source[i - 1] not in ("b", "c"):
            return False, i
        if i > 1 and _is_ident_char(source[i - 2]):
            return False, i

    j = i + 1
    while j < n and source[j] == "#":
        j += 1

    if j < n and source[j] == '"':
        return True, j

    return False, i


def _is_doc_block_comment(text: str) -> bool:
    """Return whether a `/* ... */` comment is a Rust doc comment."""
    # `/**/` and `/***/` are empty non-doc comments; `/** ... */` (not `/***`) and `/*! ... */` are doc.
    if text in ("/**/", "/***/"):
        return False
    if text.startswith("/*!"):
        return True
    if text.startswith("/**") and not text.startswith("/***"):
        return True

    return False


def _is_doc_line_comment(text: str) -> bool:
    """Return whether a `//...` comment is a Rust doc comment."""
    if text.startswith("//!"):
        return True
    if text.startswith("///") and not text.startswith("////"):
        return True

    return False


def scan_non_doc_comments(source: str) -> list[tuple[int, str]]:
    """Return `(line_number, stripped_text)` for every banned comment line."""
    raw_comments: list[tuple[int, str, str, bool]] = []
    i = 0
    n = len(source)
    line = 1
    line_start = 0

    while i < n:
        ch = source[i]

        if ch == "\n":
            line += 1
            line_start = i + 1
            i += 1
            continue

        if source.startswith("//", i):
            end = source.find("\n", i)
            if end == -1:
                end = n
            text = source[i:end]
            whole = source[line_start:i].strip() == ""
            if not _is_doc_line_comment(text):
                raw_comments.append((line, "line", text.strip(), whole))
            i = end
            continue

        if source.startswith("/*", i):
            depth = 1
            j = i + 2
            while j < n and depth > 0:
                if source.startswith("/*", j):
                    depth += 1
                    j += 2
                elif source.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            text = source[i:j]
            if not _is_doc_block_comment(text):
                for offset, part in enumerate(text.split("\n")):
                    raw_comments.append((line + offset, "block", part.strip(), True))
            line += text.count("\n")
            if "\n" in text:
                line_start = i + text.rfind("\n") + 1
            i = j
            continue

        is_raw, quote_idx = _is_raw_string_start(source, i)
        if is_raw:
            hashes = quote_idx - (i + 1)
            closing = '"' + ("#" * hashes)
            end = source.find(closing, quote_idx + 1)
            if end == -1:
                line += source.count("\n", i, n)
                break
            end += len(closing)
            if "\n" in source[i:end]:
                line += source.count("\n", i, end)
                line_start = source.rfind("\n", i, end) + 1
            i = end
            continue

        if ch == '"':
            i += 1
            while i < n:
                if source[i] == "\\":
                    if i + 1 < n and source[i + 1] == "\n":
                        line += 1
                        line_start = i + 2
                    i += 2
                elif source[i] == '"':
                    i += 1
                    break
                elif source[i] == "\n":
                    line += 1
                    line_start = i + 1
                    i += 1
                else:
                    i += 1
            continue

        if ch == "'":
            # Char or byte literal (`'a'`, `'\''`, `'\u{1234}'`) vs lifetime (`'a`, `'static`).
            if i + 1 < n and source[i + 1] == "\\":
                j = i + 2
                while j < n and source[j] != "'" and source[j] != "\n":
                    j += 1
                if j < n and source[j] == "'":
                    i = j + 1
                    continue
            elif i + 2 < n and source[i + 2] == "'" and source[i + 1] != "\n":
                i += 3
                continue
            i += 1
            continue

        i += 1

    # Group consecutive whole-line `//` lines into blocks so multi-line `// SAFETY:` blocks are exempt.
    banned: list[tuple[int, str]] = []
    idx = 0
    total = len(raw_comments)

    while idx < total:
        line_no, kind, text, whole = raw_comments[idx]
        if kind != "line" or not whole:
            banned.append((line_no, text))
            idx += 1
            continue

        block = [(line_no, text)]
        idx += 1
        while (
            idx < total
            and raw_comments[idx][1] == "line"
            and raw_comments[idx][3]
            and raw_comments[idx][0] == block[-1][0] + 1
            and not raw_comments[idx][2][2:].lstrip().startswith("SAFETY:")
        ):
            block.append((raw_comments[idx][0], raw_comments[idx][2]))
            idx += 1

        first_body = block[0][1][2:].lstrip()
        if first_body.startswith("SAFETY:"):
            continue

        banned.extend(block)

    return banned


def iter_rust_files(repo_root: pathlib.Path) -> Iterator[pathlib.Path]:
    paths: list[pathlib.Path] = []
    for root_name in ROOTS:
        root = repo_root / root_name
        if not root.exists():
            continue
        for path in root.rglob("*.rs"):
            if "target" in path.parts:
                continue
            paths.append(path)

    for path in sorted(paths):
        yield path


def collect_counts(repo_root: pathlib.Path) -> tuple[dict[str, int], dict[str, list[tuple[int, str]]]]:
    counts: dict[str, int] = {}
    details: dict[str, list[tuple[int, str]]] = {}

    for path in iter_rust_files(repo_root):
        rel = path.relative_to(repo_root).as_posix()
        hits = scan_non_doc_comments(path.read_text(encoding="utf-8"))
        if hits:
            counts[rel] = len(hits)
            details[rel] = hits

    return counts, details


def load_baseline(path: pathlib.Path) -> dict[str, int]:
    if not path.exists():
        return {}
    data = json.loads(path.read_text(encoding="utf-8"))
    files = data.get("files", {})

    return {str(k): int(v) for k, v in files.items()}


def write_baseline(path: pathlib.Path, counts: dict[str, int]) -> None:
    ordered = {k: counts[k] for k in sorted(counts) if counts[k] > 0}
    payload = {
        "max_total": sum(ordered.values()),
        "files": ordered,
    }
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def run_self_test() -> int:
    sample = '''//! module doc
/// item doc
/** block doc */
/*! inner block doc */
fn demo() {
    let url = "https://example.com/a\\
// not a comment after line continuation";
    let raw = br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#;
    let raw2 = r"not // a comment";
    let ch = '\\'';
    let q = '"'; // trailing banned
    // SAFETY: invariant line 1
    // invariant line 2
    unsafe {}
    // regular banned
    //// four slashes is not doc
    /* block
       /* nested */
       end */
}
'''
    hits = scan_non_doc_comments(sample)
    expected_lines = [11, 15, 16, 17, 18, 19]
    got_lines = [line for line, _ in hits]
    assert got_lines == expected_lines, f"expected {expected_lines}, got {got_lines}: {hits}"

    print("check-comments self-test ok")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path.cwd())
    parser.add_argument("--update", action="store_true", help="Ratchet baseline down to current counts.")
    parser.add_argument("--init", action="store_true", help="Initialize baseline from current counts.")
    parser.add_argument("--self-test", action="store_true", help="Run built-in lexer tests.")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    repo_root = args.root.resolve()
    baseline_path = repo_root / BASELINE_FILE
    counts, details = collect_counts(repo_root)

    if args.init:
        write_baseline(baseline_path, counts)
        print(f"Initialized {BASELINE_FILE}: {sum(counts.values())} comment lines across {len(counts)} files.")
        return 0

    if not baseline_path.exists():
        print(f"error: {BASELINE_FILE} is missing; run with --init to create it.", file=sys.stderr)
        return 1

    baseline = load_baseline(baseline_path)
    increases: list[str] = []
    tighten: list[str] = []

    all_files = sorted(set(counts) | set(baseline))
    for rel in all_files:
        actual = counts.get(rel, 0)
        allowed = baseline.get(rel, 0)
        if actual > allowed:
            increases.append(rel)
        elif actual < allowed:
            tighten.append(rel)

    if args.update:
        if increases:
            print(
                "error: --update only ratchets counts down; these files increased:",
                file=sys.stderr,
            )
            for rel in increases:
                print(
                    f"  {rel}: {counts[rel]} > {baseline.get(rel, 0)}",
                    file=sys.stderr,
                )
            return 1

        write_baseline(baseline_path, counts)
        print(f"Updated {BASELINE_FILE}: {sum(counts.values())} comment lines across {len(counts)} files.")
        return 0

    failed = False
    if increases:
        failed = True
        print(
            "error: new non-doc comments are banned (use rustdoc, docs/adr/, or // SAFETY:):",
            file=sys.stderr,
        )
        for rel in increases:
            allowed = baseline.get(rel, 0)
            actual = counts[rel]
            print(f"  {rel}: {actual} comment lines (limit {allowed})", file=sys.stderr)
            for line_no, text in details[rel]:
                print(f"    {rel}:{line_no}: {text}", file=sys.stderr)

    if tighten:
        failed = True
        print(
            f"error: {BASELINE_FILE} can be tightened for {len(tighten)} file(s):",
            file=sys.stderr,
        )
        for rel in tighten:
            print(
                f"  {rel}: {counts.get(rel, 0)} < {baseline[rel]}",
                file=sys.stderr,
            )
        print(
            "Run `python3 scripts/check-comments.py --update` (or `mise run comments-ratchet`) to tighten the ratchet.",
            file=sys.stderr,
        )

    if failed:
        return 1

    print(f"Comment ratchet ok: {sum(counts.values())} legacy comment lines across {len(counts)} files.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
