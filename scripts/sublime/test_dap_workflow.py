"""Verify when GitHub can allocate a runner for the native Sublime DAP journey."""

from pathlib import Path
import unittest

import yaml


WORKFLOW = ".github/workflows/sublime-dap-real-host.yml"


class SublimeDapWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        source = (Path(__file__).resolve().parents[2] / WORKFLOW).read_text(encoding="utf-8")
        cls.workflow = yaml.load(source, Loader=yaml.BaseLoader)

    def test_pr_lifecycle_has_no_entry_to_the_host_job(self):
        # Excluding both PR event families at the workflow boundary covers
        # draft/ready open, reopen, synchronize, ready transitions and labels.
        self.assertEqual(set(self.workflow["on"]), {"merge_group", "push", "workflow_dispatch"})

    def test_native_group_and_scoped_main_push_keep_the_host_job(self):
        events = self.workflow["on"]
        self.assertEqual(events["merge_group"], {"types": ["checks_requested"]})
        self.assertEqual(events["push"]["branches"], ["main"])
        self.assertCountEqual(events["push"]["paths"], [
            "clients/sublime/**", "scripts/sublime/**", "crates/perl-dap/**",
            "crates/perl-lsp-rs-core/**", "Cargo.toml", "Cargo.lock", WORKFLOW,
        ])
        job = self.workflow["jobs"]["exact-source-runtime-and-host"]
        self.assertNotIn("if", job)
        self.assertEqual(job["env"]["PERLLSP_SOURCE_SHA"], "${{ github.sha }}")
        self.assertEqual(job["runs-on"], "ubuntu-latest")


if __name__ == "__main__":
    unittest.main()
