#!/usr/bin/env python3
"""Release notes for a tip build: every change on main since the previous tip.

usage: tip_notes.py --repo OWNER/NAME --sha SHA [--since PREVIOUS_TIP_SHA]

Merged pull requests are listed by their title. Without --since (the first tip, or a tip that
isn't an ancestor of SHA), the newest changes are listed; a rebuild of the same commit lists
none.
"""

import argparse
import re
import subprocess
import sys

MAX_ENTRIES = 50
MERGE_PR = re.compile(r"^Merge pull request #(\d+) from ")
MANAGED_CHAT_REMOVAL_MARKER = "remove parallel managed chat stack"
MANAGED_CHAT_UPGRADE_WARNING = (
    "> **Upgrading from a managed-chat build:** Parallel managed chat (`thurm chat`, "
    "`managed-chat/state.seal`) has been removed in favor of terminal-native agent chat. "
    "Before replacing the app or restarting an older daemon, finish or stop active turns "
    "and save needed transcripts privately with the old CLI (`thurm chat list` and "
    "`thurm --json chat page THREAD --after SEQ` until `more` is `false`). "
    "Memory-only threads disappear on restart, and terminal panes do not import managed "
    "journals. See the [Upgrading from managed chat guide]"
    "(https://docs.thurm.rs/agents/#upgrading-from-managed-chat)."
)


def commits(sha, since=None, limit=None):
    """(sha, subject, body) of main's own commits, newest first."""
    args = ["git", "log", "--first-parent", "--format=%H%x1f%s%x1f%b%x1e"]
    if limit:
        args.append(f"-{limit}")
    args.append(f"{since}..{sha}" if since else sha)
    out = subprocess.run(args, check=True, capture_output=True, text=True).stdout
    result = []
    for record in out.split("\x1e"):
        record = record.strip("\n")
        if not record:
            continue
        h, subject, body = (record.split("\x1f") + ["", ""])[:3]
        result.append((h, subject, body))
    return result


def entry(repo, h, subject, body):
    """One list line (main's first parents only, so a branch's catch-up merges never get
    here)."""
    m = MERGE_PR.match(subject)
    if m:
        title = next((line.strip() for line in body.splitlines() if line.strip()), subject)
        return f"- {title} ([#{m.group(1)}](https://github.com/{repo}/pull/{m.group(1)}))"
    return f"- {subject} ([`{h[:7]}`](https://github.com/{repo}/commit/{h}))"


def includes_managed_chat_removal(items):
    """True only for Tip ranges that include the managed-chat removal transition."""
    for _, subject, body in items:
        if MANAGED_CHAT_REMOVAL_MARKER in subject.lower():
            return True
        if MERGE_PR.match(subject):
            title = next((line.strip() for line in body.splitlines() if line.strip()), "")
            if MANAGED_CHAT_REMOVAL_MARKER in title.lower():
                return True
    return False


def render(repo, sha, since, items):
    lines = [f"**Tip build** of [`{sha[:7]}`](https://github.com/{repo}/commit/{sha})", ""]
    if includes_managed_chat_removal(items):
        lines.append(MANAGED_CHAT_UPGRADE_WARNING)
        lines.append("")
    entries = [entry(repo, *c) for c in items]
    if since:
        compare = f"https://github.com/{repo}/compare/{since[:7]}...{sha[:7]}"
        lines.append(f"Changes since the previous tip ([`{since[:7]}`]({compare})):")
    else:
        compare = f"https://github.com/{repo}/commits/{sha}"
        lines.append("Latest changes:")
    lines.append("")
    if not entries:
        lines.append("- No changes to the app (rebuilt).")
    lines.extend(entries[:MAX_ENTRIES])
    if len(entries) > MAX_ENTRIES:
        lines.append(f"- …and [{len(entries) - MAX_ENTRIES} more]({compare})")
    return "\n".join(lines) + "\n"


def is_ancestor(a, b):
    return subprocess.run(["git", "merge-base", "--is-ancestor", a, b]).returncode == 0


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--repo", required=True)
    ap.add_argument("--sha", required=True)
    ap.add_argument("--since", default="")
    a = ap.parse_args(argv)
    since = a.since if a.since and is_ancestor(a.since, a.sha) else None
    items = commits(a.sha, since, None if since else 20)
    sys.stdout.write(render(a.repo, a.sha, since, items))


if __name__ == "__main__":
    main()
