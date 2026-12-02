#!/usr/bin/env python3
"""Reject fenced ```json documentation examples that contain a trailing comma.

Why this rule, and not "every json block must be strict JSON"
-------------------------------------------------------------
Documentation legitimately uses *partial* json: bare fragments such as
``"includePaths": [ ... ]``, elision markers, and ``//``-annotated blocks
(for example ``docs/reference/COMMANDS_REFERENCE.md``). Those blocks are
correct as written and cannot be repaired without inventing content, so a
strict-parse-everything gate would fail documentation that is not wrong.

A trailing comma is different: it is never valid JSON, in a partial block or
a complete one, so it is never legitimate inside a ```json fence. It is also
detectable without resolving elisions, comments, or partial wrappers -- which
is what makes it the right rule for a narrow, low-false-positive gate.

Detection details
-----------------
* string literals are skipped, so a comma inside ``"a, b"`` is not a trailing
  comma;
* ``//`` line comments are skipped, so a comma inside a comment is not;
* whitespace is not significant, so ``"key": 1,`` followed by a newline and
  ``}`` is caught -- that is the exact shape this gate exists to reject.

Scope
-----
The documentation authority tree (``docs/``) only.

The committed ``book/`` copies are a generated projection, refreshed by
``scripts/populate-book.sh`` at publish time, and the two committed mirrors
this check would otherwise police are listed in ``EXCLUDED_STUBS`` in
``scripts/ci/validate_book_copy_freshness.sh`` -- the freshness gate
deliberately does not hold them in sync. Regenerating them here would sweep
unrelated stale drift into a documentation-validity fix, so this check holds
the authority to the rule and lets the projection inherit the repair.

Usage:
    scripts/ci/validate_doc_json_examples.py [--root PATH] [--target DIR ...] [--stats]

Exit codes:
    0 - no fenced json block contains a trailing comma
    1 - at least one trailing comma was found
    2 - the gate could not run (missing tree, unreadable file)
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Iterable, Iterator, NamedTuple

DEFAULT_TARGETS: tuple[str, ...] = ("docs",)

# An opening fence: three or more backticks, then an optional info string.
# The info string's first word is the language tag.
_OPEN_FENCE = re.compile(r"^(?P<indent>\s*)(?P<ticks>`{3,})(?P<info>[^`]*)$")
# A closing fence: at least as many backticks as the opener, nothing else.
_CLOSE_FENCE = re.compile(r"^\s*`{3,}\s*$")


class Finding(NamedTuple):
    """One trailing comma inside a fenced json block."""

    path: Path
    line: int
    column: int
    context: str


class Block(NamedTuple):
    """One fenced code block inside a markdown document."""

    language: str
    start_line: int
    body: str


def iter_fenced_blocks(text: str) -> Iterator[Block]:
    """Yield every fenced code block in ``text``.

    ``start_line`` is the 1-based line of the opening fence. ``body`` is the
    block content with the trailing newline removed; line numbers inside the
    body are relative to the line after the opening fence.
    """
    lines = text.splitlines()
    index = 0
    while index < len(lines):
        match = _OPEN_FENCE.match(lines[index])
        if match is None:
            index += 1
            continue
        ticks = len(match.group("ticks"))
        info = match.group("info").strip()
        language = info.split()[0].lower() if info else ""
        start_line = index + 1
        index += 1
        body: list[str] = []
        while index < len(lines):
            closing = _CLOSE_FENCE.match(lines[index])
            if closing is not None and closing.group(0).count("`") >= ticks:
                index += 1
                break
            body.append(lines[index])
            index += 1
        yield Block(language=language, start_line=start_line, body="\n".join(body))


def find_trailing_commas(body: str) -> list[tuple[int, int]]:
    """Return ``(line, column)`` of every trailing comma in one block body.

    Line and column are 1-based and relative to the first line of ``body``.
    A trailing comma is a ``,`` followed only by whitespace and then ``}`` or
    ``]``. String literals and ``//`` comments are skipped.
    """
    hits: list[tuple[int, int]] = []
    index = 0
    length = len(body)
    line = 1
    column = 1

    def advance(stop: int) -> None:
        nonlocal index, line, column
        for character in body[index:stop]:
            if character == "\n":
                line += 1
                column = 1
            else:
                column += 1
        index = stop

    while index < length:
        character = body[index]
        if character == '"':
            cursor = index + 1
            while cursor < length:
                if body[cursor] == "\\":
                    cursor += 2
                    continue
                if body[cursor] == '"':
                    cursor += 1
                    break
                cursor += 1
            advance(min(cursor, length))
            continue
        if character == "/" and index + 1 < length and body[index + 1] == "/":
            cursor = index
            while cursor < length and body[cursor] != "\n":
                cursor += 1
            advance(cursor)
            continue
        if character == ",":
            cursor = index + 1
            while cursor < length and body[cursor] in " \t\r\n":
                cursor += 1
            if cursor < length and body[cursor] in "}]":
                hits.append((line, column))
            advance(index + 1)
            continue
        advance(index + 1)
    return hits


def scan_text(text: str, path: Path) -> list[Finding]:
    """Return every trailing comma in the fenced json blocks of ``text``."""
    findings: list[Finding] = []
    for block in iter_fenced_blocks(text):
        if block.language != "json":
            continue
        for line, column in find_trailing_commas(block.body):
            findings.append(
                Finding(
                    path=path,
                    # +1 for the opening fence line; the body starts after it.
                    line=block.start_line + line,
                    column=column,
                    context=block.body.splitlines()[line - 1].strip()
                    if line - 1 < len(block.body.splitlines())
                    else "",
                )
            )
    return findings


def markdown_files(root: Path, target: str) -> list[Path]:
    """Return every markdown file under ``root/target``."""
    base = root / target
    if not base.exists():
        raise FileNotFoundError(f"target tree does not exist: {base}")
    if base.is_file():
        return [base]
    return sorted(base.rglob("*.md"))


def scan_tree(root: Path, targets: Iterable[str] = DEFAULT_TARGETS) -> list[Finding]:
    """Scan every markdown file under each target tree."""
    findings: list[Finding] = []
    for target in targets:
        for path in markdown_files(root, target):
            findings.extend(scan_text(path.read_text(encoding="utf-8"), path))
    return findings


def classify_blocks(root: Path, targets: Iterable[str] = DEFAULT_TARGETS) -> dict[str, int]:
    """Count json blocks and classify them as strict or partial/commented.

    A fenced json block is *strict* when it parses with ``json.loads``. Every
    other fenced json block is classified *partial/commented*: it uses
    elisions, ``//`` comments, or bare fragments, which documentation uses
    deliberately. The gate applies the trailing-comma rule to both classes.
    """
    counts = {"json_blocks": 0, "strict": 0, "partial_or_commented": 0}
    for target in targets:
        for path in markdown_files(root, target):
            for block in iter_fenced_blocks(path.read_text(encoding="utf-8")):
                if block.language != "json":
                    continue
                counts["json_blocks"] += 1
                try:
                    json.loads(block.body)
                except ValueError:
                    counts["partial_or_commented"] += 1
                else:
                    counts["strict"] += 1
    return counts


def format_finding(finding: Finding, root: Path) -> str:
    try:
        location = finding.path.relative_to(root).as_posix()
    except ValueError:
        location = finding.path.as_posix()
    return (
        f"{location}:{finding.line}:{finding.column}: trailing comma in "
        f"fenced json block: {finding.context}"
    )


def validate(root: Path, targets: Iterable[str] = DEFAULT_TARGETS) -> list[str]:
    """Return one message per trailing comma found under ``root``."""
    return [format_finding(finding, root) for finding in scan_tree(root, targets)]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parents[2],
        help="repository root to scan (default: the checkout this script lives in)",
    )
    parser.add_argument(
        "--target",
        action="append",
        dest="targets",
        default=None,
        help="tree to scan, relative to --root (repeatable; default: docs)",
    )
    parser.add_argument(
        "--stats",
        action="store_true",
        help="print json block classification counts to stderr",
    )
    args = parser.parse_args(argv)

    root = args.root.resolve()
    targets = tuple(args.targets) if args.targets else DEFAULT_TARGETS

    try:
        findings = scan_tree(root, targets)
    except FileNotFoundError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    except OSError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2

    if args.stats:
        counts = classify_blocks(root, targets)
        print(
            "scanned {json_blocks} fenced json blocks: {strict} strict, "
            "{partial_or_commented} partial/commented".format(**counts),
            file=sys.stderr,
        )

    for finding in findings:
        print(format_finding(finding, root))

    if findings:
        print(
            f"error: {len(findings)} trailing comma(s) in fenced json blocks",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
