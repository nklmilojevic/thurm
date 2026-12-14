"""Tests for tip_notes.py: python3 -m unittest discover -s macos/release"""

import contextlib
import io
import os
import subprocess
import tempfile
import unittest

import tip_notes

REPO = "owner/thurm"


def git(cwd, *args):
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.com",
               GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.com")
    return subprocess.run(["git", *args], cwd=cwd, env=env, check=True,
                          capture_output=True, text=True).stdout.strip()


class NotesTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        git(self.dir, "init", "-q", "-b", "main")
        git(self.dir, "commit", "-q", "--allow-empty", "-m", "first")
        self.previous = git(self.dir, "rev-parse", "HEAD")
        # Two pull requests (one brought up to date with main first) and a direct commit.
        for n, branch in [(1, "fix/a"), (2, "feat/b")]:
            git(self.dir, "switch", "-q", "-c", branch)
            git(self.dir, "commit", "-q", "--allow-empty", "-m", f"work on {branch}")
            if n == 2:
                git(self.dir, "merge", "-q", "--no-ff", "main", "-m",
                    f"Merge remote-tracking branch 'origin/main' into {branch}")
            git(self.dir, "switch", "-q", "main")
            git(self.dir, "merge", "-q", "--no-ff", branch, "-m",
                f"Merge pull request #{n} from owner/{branch}\n\nPR title {n}")
        git(self.dir, "commit", "-q", "--allow-empty", "-m", "direct change")
        self.head = git(self.dir, "rev-parse", "HEAD")
        self.cwd = os.getcwd()
        os.chdir(self.dir)

    def tearDown(self):
        os.chdir(self.cwd)
        self.tmp.cleanup()

    def notes(self, since):
        items = tip_notes.commits(self.head, since or None, None if since else 20)
        return tip_notes.render(REPO, self.head, since or None, items)

    def test_every_change_since_the_previous_tip(self):
        out = self.notes(self.previous)
        self.assertIn(f"compare/{self.previous[:7]}...{self.head[:7]}", out)
        entries = [line for line in out.splitlines() if line.startswith("- ")]
        self.assertEqual(len(entries), 3, out)
        self.assertTrue(entries[0].startswith("- direct change ([`"), entries[0])
        self.assertEqual(entries[1], f"- PR title 2 ([#2](https://github.com/{REPO}/pull/2))")
        self.assertEqual(entries[2], f"- PR title 1 ([#1](https://github.com/{REPO}/pull/1))")
        # Branch commits and up-to-date merges are inside the pull requests.
        self.assertNotIn("work on", out)
        self.assertNotIn("remote-tracking", out)

    def test_first_tip_lists_the_latest_changes(self):
        out = self.notes("")
        self.assertIn("Latest changes:", out)
        self.assertIn("- first ([`", out)

    def test_nothing_new(self):
        out = tip_notes.render(REPO, self.head, self.head, [])
        self.assertIn("No changes to the app", out)

    def test_rebuilding_the_tip_lists_nothing(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            tip_notes.main(["--repo", REPO, "--sha", self.head, "--since", self.head])
        self.assertIn("Changes since the previous tip", out.getvalue())
        self.assertIn("No changes to the app", out.getvalue())
        self.assertNotIn("PR title", out.getvalue())

    def test_branches_merged_into_main_are_listed(self):
        git(self.dir, "switch", "-q", "-c", "local")
        git(self.dir, "commit", "-q", "--allow-empty", "-m", "local work")
        git(self.dir, "switch", "-q", "main")
        git(self.dir, "merge", "-q", "--no-ff", "local", "-m", "Merge branch 'local'")
        self.head = git(self.dir, "rev-parse", "HEAD")
        self.assertIn("- Merge branch 'local' ([`", self.notes(self.previous))

    def test_long_lists_are_cut(self):
        items = [(f"{i:040x}", f"change {i}", "") for i in range(tip_notes.MAX_ENTRIES + 7)]
        out = tip_notes.render(REPO, self.head, self.previous, items)
        entries = [line for line in out.splitlines() if line.startswith("- ")]
        self.assertEqual(len(entries), tip_notes.MAX_ENTRIES + 1)
        self.assertIn("[7 more](https://github.com/owner/thurm/compare/", entries[-1])

    def test_managed_chat_removal_warning_only_appears_in_transition_tip(self):
        # Ordinary Tip ranges do not show the managed-chat transition warning.
        before = self.notes(self.previous)
        self.assertNotIn("Upgrading from a managed-chat build", before)

        # Transition Tip containing the revert commit (squash or PR merge) includes the export warning.
        git(self.dir, "commit", "-q", "--allow-empty", "-m",
            "revert(chat): remove parallel managed chat stack (#723)")
        transition = git(self.dir, "rev-parse", "HEAD")
        self.head = transition
        transition_notes = self.notes(self.previous)
        self.assertIn("Upgrading from a managed-chat build", transition_notes)
        self.assertIn("thurm chat list", transition_notes)
        self.assertIn("thurm --json chat page THREAD --after SEQ", transition_notes)
        self.assertIn("https://docs.thurm.rs/agents/#upgrading-from-managed-chat", transition_notes)

        # Merge-commit PR title form is also detected.
        pr_items = [(
            "a" * 40,
            "Merge pull request #723 from owner/revert/managed-chat",
            "revert(chat): remove parallel managed chat stack\n",
        )]
        pr_notes = tip_notes.render(REPO, transition, self.previous, pr_items)
        self.assertIn("Upgrading from a managed-chat build", pr_notes)

        # Subsequent Tips after the `tip` tag moves past the transition omit the warning.
        git(self.dir, "commit", "-q", "--allow-empty", "-m", "feat: later change")
        self.head = git(self.dir, "rev-parse", "HEAD")
        after_notes = self.notes(transition)
        self.assertNotIn("Upgrading from a managed-chat build", after_notes)
        self.assertIn("later change", after_notes)


if __name__ == "__main__":
    unittest.main()
