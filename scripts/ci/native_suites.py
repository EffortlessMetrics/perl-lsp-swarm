"""Run selected unittest suites with a named, nonempty execution denominator."""

from collections import Counter
import json
from pathlib import Path
import sys
import unittest


def identities(suite):
    for test in suite:
        if isinstance(test, unittest.TestSuite):
            yield from identities(test)
        else:
            yield test.id()


class Executed(unittest.TextTestResult):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.passed = []

    def addSuccess(self, test):
        self.passed.append(test.id())
        super().addSuccess(test)


def run(suites, receipt):
    expected = []
    for suite in suites:
        names = list(identities(suite))
        if not names:
            raise ValueError("empty selected suite")
        expected.extend(names)
    if not expected or len(expected) != len(set(expected)):
        raise ValueError("empty or duplicate case selection")
    result = unittest.TextTestRunner(resultclass=Executed, failfast=True).run(unittest.TestSuite(suites))
    receipt.write_text(json.dumps({"expected": expected, "passed": result.passed}, indent=2))
    if not result.wasSuccessful() or Counter(result.passed) != Counter(expected):
        raise ValueError("missing, skipped, duplicated or failed selected cases")


if __name__ == "__main__":
    sys.path.insert(0, str(Path.cwd()))
    run(
        [
            unittest.defaultTestLoader.loadTestsFromName(
                name if name.startswith("scripts.tests.") else f"scripts.ci.{name}"
            )
            for name in sys.argv[2:]
        ],
        Path(sys.argv[1]),
    )
