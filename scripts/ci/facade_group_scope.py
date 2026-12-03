"""Select the advisory semver rail on the exact native group and its base."""
import json
import os
from pathlib import Path
import re
import subprocess

from scripts.ci.required_merge_group_suites import subject


BASELINES = ".ci/public-api-baselines/"
LIST = BASELINES + "ratchet-crates.txt"
REEXPORT = re.compile(r"(?<![A-Za-z0-9_])perl_[a-z0-9_]+(?=::)")


def git(*args):
    return subprocess.check_output(["git", *args])


def facade_paths(commit):
    surfaces = {}
    for entry in git("ls-tree", "-z", commit, "--", BASELINES).split(b"\0"):
        if not entry:
            continue
        metadata, name = entry.split(b"\t", 1)
        if not name.endswith(b".txt"):
            continue
        mode, kind, oid = metadata.split()
        if kind != b"blob" or mode not in {b"100644", b"100755"}:
            raise ValueError(f"unexpected baseline entry {name!r} on {commit}")
        surfaces[name.decode()] = git("cat-file", "blob", oid).decode()

    listing = surfaces.pop(LIST)
    crates = [word for line in listing.splitlines() if (word := line.partition("#")[0].strip())]
    if not crates or len(set(crates)) != len(crates) or any(
        not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_-]*", crate) for crate in crates
    ):
        raise ValueError(f"invalid ratchet inventory on {commit}")
    if {BASELINES + crate + ".txt" for crate in crates} != surfaces.keys():
        raise ValueError(f"ratchet list and committed baselines differ on {commit}")
    selected = set(crates)
    for name, contents in surfaces.items():
        if not re.search(r"(?m)^(?:#\[[^\n]*?\]\s+)*pub\s+\S", contents):
            raise ValueError(f"baseline {name} on {commit} contains no public surface")
        selected.update(token.replace("_", "-") for token in REEXPORT.findall(contents))
    return {("crates/" + name).encode() for name in selected} | {BASELINES.rstrip("/").encode()}


def group_commits():
    base, head, _, _ = subject()
    event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
    if event.get("action") != "checks_requested" or git("cat-file", "-t", base).strip() != b"commit":
        raise ValueError("expected a checks_requested event with an exact base commit")
    return base, head


def selected_for_group():
    base, head = group_commits()
    paths = facade_paths(base) | facade_paths(head)
    changes = git("diff", "--name-only", "--no-renames", "--no-ext-diff",
                  "--ignore-submodules=none", "-z", base, head, "--")
    return any(path in paths or any(path.startswith(prefix + b"/") for prefix in paths)
               for path in changes.split(b"\0") if path)


if __name__ == "__main__":
    selected = selected_for_group()
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
        print(f"selected={str(selected).lower()}", file=output)
