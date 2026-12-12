"""Select the advisory semver rail on the exact native group and its base."""
import os
from pathlib import Path
import re
import subprocess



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


def selected_for_group():
    head = os.environ["GITHUB_SHA"]
    group_base = os.environ["GROUP_BASE"]
    protected_ref = os.environ["PROTECTED_REF"]
    if not all(re.fullmatch("[0-9a-f]{40}", sha) for sha in (head, group_base)) or protected_ref not in {
        "refs/heads/main", "refs/heads/master",
    }:
        raise ValueError("invalid GitHub merge-group subject")
    if git("rev-parse", "--verify", "HEAD^{commit}").decode().strip() != head:
        raise ValueError("checked-out commit differs from native merge group")
    # event.base_sha may be another queue member. Compare the whole synthetic
    # group against its protected branch. Ambiguous ancestry runs both rails.
    ref = "refs/remotes/origin/" + protected_ref.removeprefix("refs/heads/")
    base = git("rev-parse", "--verify", ref + "^{commit}").decode().strip()
    for descendant in (group_base, head):
        if subprocess.run(["git", "merge-base", "--is-ancestor", base, descendant]).returncode != 0:
            return True
    paths = facade_paths(base) | facade_paths(head)
    changes = git("diff", "--name-only", "--no-renames", "--no-ext-diff",
                  "--ignore-submodules=none", "-z", base, head, "--")
    return any(path in paths or any(path.startswith(prefix + b"/") for prefix in paths)
               for path in changes.split(b"\0") if path)


if __name__ == "__main__":
    try:
        selected = selected_for_group()
    except (subprocess.CalledProcessError, KeyError, ValueError) as error:
        print(f"::warning::Cannot narrow native facade scope; running both checks: {error}")
        selected = True
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
        print(f"selected={str(selected).lower()}", file=output)
