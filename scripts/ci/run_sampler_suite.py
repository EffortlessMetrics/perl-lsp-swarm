"""Require at least one ordinary unittest success in a present sampler suite."""

import sys
import unittest


class SamplerResult(unittest.TextTestResult):
    passing_cases = 0

    def addSuccess(self, test):
        super().addSuccess(test)
        self.passing_cases += 1


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: python3 -m scripts.ci.run_sampler_suite SUITE")
    runner = unittest.TextTestRunner(verbosity=2, resultclass=SamplerResult)
    result = unittest.main(module=None, testRunner=runner, exit=False).result
    print(f"{sys.argv[1]}: passing cases={result.passing_cases}", file=sys.stderr)
    if not result.wasSuccessful():
        sys.exit(1)
    sys.exit(0 if result.passing_cases else 5)
