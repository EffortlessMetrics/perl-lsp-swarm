import subprocess
import unittest
from unittest.mock import patch

from hosted_queue_admission import API, REPO


class ReadScope(unittest.TestCase):
    def test_exact_transport(self):
        root = "/repos/" + REPO
        response = subprocess.CompletedProcess([], 0, stdout="{}")
        with patch("subprocess.run", return_value=response) as run:
            for path in (root, root + "/git/ref/heads/main",
                         root + "/pulls/14/reviews?per_page=100&page=2"):
                API().get(path)
                self.assertEqual(run.call_args.args[0], [
                    "gh", "api", "--hostname", "github.com", "--method", "GET", path])
            run.reset_mock()
            for suffix in ("/", "-other", "x/branches/main", "//pulls", "/../other",
                           "/pulls%2f..", "/pulls#frag", "/pulls?", "?page=1"):
                with self.subTest(suffix=suffix), self.assertRaisesRegex(RuntimeError, "read scope"):
                    API().get(root + suffix)
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
