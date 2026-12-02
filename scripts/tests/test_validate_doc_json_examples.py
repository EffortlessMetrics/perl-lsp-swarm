#!/usr/bin/env python3
"""Falsifiers for the fenced-json trailing-comma check.

A gate that cannot fail is not proof. Each negative case feeds the validator
one realistic defect and asserts it is rejected *and located*; each positive
case asserts documentation that is correct as written is left alone.

The positive cases matter as much as the negative ones. Documentation
legitimately uses partial json -- bare fragments, elision markers, and
``//``-annotated blocks -- so a check that demanded strict JSON everywhere
would fail documents that are not wrong. The rule under test is narrow on
purpose: a trailing comma, and nothing else.

The final test runs the validator against the real checkout, so the committed
documentation must genuinely be free of trailing commas.
"""
from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

CI_DIR = Path(__file__).resolve().parents[1] / "ci"
if str(CI_DIR) not in sys.path:
    sys.path.insert(0, str(CI_DIR))

from validate_doc_json_examples import (  # noqa: E402
    DEFAULT_TARGETS,
    classify_blocks,
    find_trailing_commas,
    scan_text,
    validate,
)

REPO_ROOT = Path(__file__).resolve().parents[2]

# The exact shape the gate exists to reject: a trailing comma before the
# closing brace of an object.
TRAILING_COMMA_OBJECT = """\
# Limits

```json
{
  "perl": {
    "limits": {
      "workspaceSymbolCap": 300,
      "referencesCap": 1000,
    }
  }
}
```
"""

# The same defect before a closing bracket.
TRAILING_COMMA_ARRAY = """\
# Lists

```json
{
  "includePaths": ["lib", "local/lib/perl5",]
}
```
"""

# The same defect with the closing brace on the next line: whitespace must
# not hide the comma.
TRAILING_COMMA_NEWLINE = """\
# Limits

```json
{
  "perl": {
    "limits": {
      "referencesCap": 1000,
    }
  }
}
```
"""

# A comma inside a string literal is data, not a separator.
COMMA_IN_STRING = """\
# Labels

```json
{
  "description": "values are a, b, and c",
  "title": "x"
}
```
"""

# A comma inside a `//` comment is commentary, not a separator.
COMMA_IN_COMMENT = """\
# Annotated

```json
{
  // keys are a, b, and c
  "title": "x"
}
```
"""

# Legitimately partial json: a bare fragment, an elision marker, and an
# annotated block. These are correct as written and must not be reported.
PARTIAL_FRAGMENT = """\
# Fragments

```json
"includePaths": [
  "lib",
  "local/lib/perl5"
]
```

```json
{
  "perl": {
    "limits": {
      "workspaceSymbolCap": 300,
      ...
    }
  }
}
```

```json
{
  // the remaining keys are omitted
  "title": "x"
}
```
"""


class DocJsonExampleTests(unittest.TestCase):
    def setUp(self) -> None:
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        # Both scanned trees must exist, otherwise the validator cannot tell
        # "no defect here" apart from "this tree is missing".
        (self.root / "docs").mkdir()
        (self.root / "book").mkdir()

    def write(self, relative: str | Path, text: str) -> Path:
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def test_trailing_comma_before_object_close_is_rejected(self) -> None:
        self.write("docs/reference/CONFIG.md", TRAILING_COMMA_OBJECT)
        failures = validate(self.root)
        self.assertEqual(len(failures), 1, failures)
        self.assertIn("docs/reference/CONFIG.md", failures[0])
        self.assertIn("trailing comma", failures[0])

    def test_trailing_comma_before_array_close_is_rejected(self) -> None:
        self.write("docs/reference/CONFIG.md", TRAILING_COMMA_ARRAY)
        failures = validate(self.root)
        self.assertEqual(len(failures), 1, failures)

    def test_trailing_comma_across_a_newline_is_rejected(self) -> None:
        # The defect shape in the repository is a comma on one line and the
        # closing brace on the next. Whitespace is not significant.
        self.write("docs/reference/CONFIG.md", TRAILING_COMMA_NEWLINE)
        failures = validate(self.root)
        self.assertEqual(len(failures), 1, failures)

    def test_finding_locates_the_offending_line(self) -> None:
        path = self.write("docs/reference/CONFIG.md", TRAILING_COMMA_OBJECT)
        findings = scan_text(path.read_text(encoding="utf-8"), path)
        self.assertEqual(len(findings), 1)
        # The offending comma sits on the 8th line of the document.
        self.assertEqual(findings[0].line, 8)
        self.assertIn("referencesCap", findings[0].context)

    def test_comma_inside_a_string_literal_is_not_reported(self) -> None:
        self.write("docs/reference/CONFIG.md", COMMA_IN_STRING)
        self.assertEqual(validate(self.root), [])

    def test_comma_inside_a_line_comment_is_not_reported(self) -> None:
        self.write("docs/reference/CONFIG.md", COMMA_IN_COMMENT)
        self.assertEqual(validate(self.root), [])

    def test_partial_json_documentation_is_not_reported(self) -> None:
        # Correct as written: the gate must not demand strict JSON.
        self.write("docs/reference/COMMANDS_REFERENCE.md", PARTIAL_FRAGMENT)
        self.assertEqual(validate(self.root), [])
        counts = classify_blocks(self.root)
        self.assertEqual(counts["json_blocks"], 3)
        self.assertEqual(counts["strict"], 0)
        self.assertEqual(counts["partial_or_commented"], 3)

    def test_non_json_blocks_are_ignored(self) -> None:
        self.write(
            "docs/reference/CONFIG.md",
            "```toml\n[limits]\nvalue = 1,\n```\n\n```text\na, b\n```\n",
        )
        self.assertEqual(validate(self.root), [])

    def test_book_projection_is_out_of_scope(self) -> None:
        # The committed book copies are a generated projection refreshed at
        # publish time, and the freshness gate excludes them on purpose, so
        # this check holds the authority tree only. The scope is asserted
        # here so it cannot drift silently.
        self.assertEqual(DEFAULT_TARGETS, ("docs",))
        self.write("book/src/reference/performance-slo.md", TRAILING_COMMA_OBJECT)
        self.assertEqual(validate(self.root), [])

    def test_detector_reports_only_trailing_commas(self) -> None:
        # A comma that is not followed by a closing bracket is an ordinary
        # separator and must never be reported.
        body = '{\n  "a": 1,\n  "b": 2\n}\n'
        self.assertEqual(find_trailing_commas(body), [])

    def test_real_repository_has_no_trailing_comma(self) -> None:
        self.assertEqual(validate(REPO_ROOT), [])
        counts = classify_blocks(REPO_ROOT, DEFAULT_TARGETS)
        self.assertGreater(counts["json_blocks"], 0)


if __name__ == "__main__":
    unittest.main()
