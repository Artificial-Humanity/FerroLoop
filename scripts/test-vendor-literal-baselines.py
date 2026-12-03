#!/usr/bin/env python3
"""Exercise the vendor-literal ratchet against committed fixture baselines."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


CHECK = Path(__file__).with_name("check-vendor-literal-baselines.py").resolve()
RUST = "crates/core/tests/vendor_literals.tsv"
UI = "ui/tests/vendorLiterals.baseline.json"


def rust_row(value, count):
    return f'crates/example/src/lib.rs\tvendor\t{count}\t"{value}"\n'


def ui_row(value, count):
    return ["App.tsx", "vendor", value, count]


class BaselinesTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.repo = Path(directory.name)
        self.git("init", "-q")
        self.git("config", "user.name", "Vendor literal fixture")
        self.git("config", "user.email", "fixture@example.net")

    def git(self, *args):
        return subprocess.check_output(["git", *args], cwd=self.repo, text=True).strip()

    def commit(self, rust=None, ui=None):
        for name, content in ((RUST, rust), (UI, None if ui is None else json.dumps(ui))):
            path = self.repo / name
            if content is None:
                path.unlink(missing_ok=True)
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")
        self.git("add", "-A")
        self.git("commit", "--allow-empty", "-qm", "Fixture")
        return self.git("rev-parse", "HEAD")

    def check(self, base, expected_status):
        result = subprocess.run(
            [sys.executable, CHECK, base], cwd=self.repo, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, expected_status, result.stdout + result.stderr)
        return result

    def test_each_count_can_decrease_to_zero(self):
        base = self.commit(rust_row("grok", 2), [ui_row("claude", 7)])
        self.commit(rust_row("grok", 1), [])
        self.check(base, 0)

    def test_smaller_totals_do_not_mask_new_or_increased_tuples(self):
        base = self.commit(rust_row("claude", 5) + rust_row("grok", 1), [ui_row("claude", 7)])
        self.commit(rust_row("grok", 2), [ui_row("grok", 1)])
        result = self.check(base, 1)
        self.assertIn(
            f'{RUST}: crates/example/src/lib.rs: vendor "grok" increased from 1 to 2',
            result.stderr,
        )
        self.assertIn(f'{UI}: App.tsx: vendor "grok" increased from 0 to 1', result.stderr)

    def test_first_baseline_is_bootstrapped_independently(self):
        base = self.commit(ui=[ui_row("claude", 1)])
        self.commit(rust_row("grok", 2), [ui_row("claude", 1)])
        self.assertIn(f"{RUST}: first baseline", self.check(base, 0).stdout)
        self.commit(rust_row("grok", 2), [ui_row("claude", 2)])
        self.assertIn(f"{UI}: App.tsx", self.check(base, 1).stderr)

    def test_missing_base_is_not_a_bootstrap(self):
        self.commit("", [])
        self.check("0" * 40, 1)

    def test_missing_head_baseline_fails(self):
        base = self.commit("", [])
        self.commit(ui=[])
        self.assertIn(f"{RUST}: missing from HEAD", self.check(base, 1).stderr)

    def test_invalid_rows_in_either_revision_fail(self):
        duplicate = ui_row("claude", 1)
        bad_base = self.commit("", [duplicate, duplicate])
        good_base = self.commit("", [])
        self.assertIn("duplicate row 2", self.check(bad_base, 1).stderr)
        self.commit(rust_row("grok", 0), [])
        self.assertIn("invalid row 1", self.check(good_base, 1).stderr)


if __name__ == "__main__":
    unittest.main()
