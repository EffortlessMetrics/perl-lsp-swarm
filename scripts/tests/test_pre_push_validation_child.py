"""Exercise the installed pre-push hook through native Git without product builds.

The supplied hook is installed in disposable linked worktrees. Compiler/tool
recorders reject any attempted bootstrap, including an ignored failed command.
Every case retains its source, native push output and result under --evidence.
This is POSIX hook proof; native Windows launch behavior remains separate.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import uuid


BUILD_TOOLS = ("cargo", "rustc", "rustup", "just", "nix")


def main():
    if not __debug__:
        raise RuntimeError("hook qualification requires Python assertions enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("--hook", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--case", help="Run one named discriminator")
    parser.add_argument(
        "--installed", type=Path,
        help="Older hook to install for the upgrade cases (default: --hook with an older marker)",
    )
    args = parser.parse_args()
    # A relative evidence path would be read from different directories by
    # `git worktree add` and `git -C`; anchor it once.
    args.evidence = args.evidence.resolve()
    source = args.hook.read_text(encoding="utf-8")
    args.evidence.mkdir(parents=True, exist_ok=True)
    run = args.evidence / ("publication-" + uuid.uuid4().hex[:8])
    run.mkdir()
    git = shutil.which("git")
    if git is None:
        raise RuntimeError("native Git is required")
    env = {key: value for key, value in os.environ.items() if not key.upper().startswith("GIT_")}
    templates = run / "templates"
    templates.mkdir()
    env.update(
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=str(run / "no-global"),
        GIT_TEMPLATE_DIR=str(templates),
        GIT_OPTIONAL_LOCKS="0",
        PYTHONDONTWRITEBYTECODE="1",
    )

    def command(root, *argv):
        result = subprocess.run([git, "-C", str(root), *argv], env=env, capture_output=True)
        if result.returncode != 0:
            raise AssertionError((argv, result.stderr.decode(errors="replace")))
        return result.stdout.decode().strip()

    def digest(path):
        return hashlib.sha256(path.read_bytes()).hexdigest()

    modes = (
        "docs", "rust", "multi-crate", "test-change", "new-branch", "mixed-refs", "mixed-refused",
        "tag", "delete-branch", "protected-delete", "non-fast-forward",
        "admitted-rewrite", "quoted-refusal", "upgrade-barrier", "upgrade-copy-failure",
        "no-downgrade", "hostile-selectors",
    )
    if args.case:
        if args.case not in modes:
            raise ValueError("unknown case: " + args.case)
        modes = (args.case,)
    report = {
        "hook_sha256": digest(args.hook),
        "installed_sha256": digest(args.installed) if args.installed else None,
        "qualification": "native POSIX Git push with installed generated hook and refusing build tools",
        "cases": [],
    }
    for mode in modes:
        case = run / mode
        case.mkdir()
        outer = case / "outer"
        outer.mkdir()
        writer = case / "writer with spaces"
        remote = case / "remote.git"
        command(outer, "init", "--initial-branch=main")
        command(outer, "config", "user.name", "Hook Fixture")
        command(outer, "config", "user.email", "hook@example.invalid")
        command(outer, "config", "commit.gpgsign", "false")
        sentinel = outer / "sentinel.txt"
        sentinel.write_text("outer content must survive\n")
        command(outer, "add", "sentinel.txt")
        command(outer, "commit", "-m", "seed")
        base = command(outer, "rev-parse", "HEAD")
        command(outer, "worktree", "add", "-b", "candidate", str(writer))
        command(case, "init", "--bare", str(remote))
        command(writer, "push", str(remote), "HEAD:refs/heads/proof")
        command(writer, "push", str(remote), "HEAD:refs/heads/main")
        if mode == "mixed-refused":
            command(writer, "push", str(remote), "HEAD:refs/heads/master")
            # Keep master deletable on the remote side, so only the hook refuses it.
            command(remote, "symbolic-ref", "HEAD", "refs/heads/main")
        paths = ["docs/probe.md"] if mode == "docs" else ["crates/fixture/src/lib.rs"]
        if mode == "multi-crate":
            paths += ["crates/second/src/lib.rs", "Cargo.toml"]
        if mode == "test-change":
            paths = ["crates/fixture/tests/probe.rs"]
        for name in paths:
            path = writer / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("candidate content\n")
        command(writer, "add", *paths)
        command(writer, "commit", "-m", "candidate")
        head = command(writer, "rev-parse", "HEAD")
        if mode in ("non-fast-forward", "admitted-rewrite", "quoted-refusal"):
            command(writer, "push", str(remote), "HEAD:refs/heads/proof")
            command(writer, "reset", "--hard", base)
        tools = case / "bin"
        tools.mkdir()
        calls = case / "build-calls.log"
        for name in BUILD_TOOLS:
            script = tools / name
            script.write_text(
                "#!/usr/bin/env bash\nprintf '%s\\n' " + shlex.quote(name)
                + " >> " + shlex.quote(str(calls)) + "\nexit 97\n",
                encoding="utf-8", newline="\n",
            )
            script.chmod(0o755)
        hook = writer / ".githooks/pre-push"
        hook.parent.mkdir()
        selected = source
        if mode in ("upgrade-barrier", "upgrade-copy-failure"):
            # The first push of an upgrade runs the OLD hook's self-heal, so
            # --installed lets the case run a hook that actually shipped.
            selected = (
                args.installed.read_text(encoding="utf-8") if args.installed
                else source.replace("# pre-push-hook-version: 5", "# pre-push-hook-version: 4")
            )
            assert selected != source, (mode, "installed hook must differ from the checkout hook")
        hook.write_text(selected, encoding="utf-8", newline="\n")
        hook.chmod(0o755)
        checkout_hook = writer / "hooks/pre-push"
        if mode in ("upgrade-barrier", "upgrade-copy-failure", "no-downgrade"):
            checkout_hook.parent.mkdir()
            checkout = source if mode != "no-downgrade" else source.replace(
                "# pre-push-hook-version: 5", "# pre-push-hook-version: 4"
            )
            checkout_hook.write_text(checkout, encoding="utf-8", newline="\n")
        if mode == "upgrade-copy-failure":
            copy = tools / "cp"
            # Fail after writing partial bytes to the destination, so a hook
            # that copied straight over itself would be caught truncated.
            copy.write_text(
                "#!/usr/bin/env bash\nprintf 'partial' > \"${@: -1}\"\nexit 98\n", newline="\n"
            )
            copy.chmod(0o755)
        command(writer, "config", "core.hooksPath", ".githooks")
        local = dict(env, PATH=str(tools) + os.pathsep + env.get("PATH", ""))
        if mode == "hostile-selectors":
            gitdir = Path(command(writer, "rev-parse", "--absolute-git-dir"))
            common = outer / ".git"
            local.update(
                GIT_DIR=str(gitdir), GIT_COMMON_DIR=str(common), GIT_WORK_TREE=str(writer),
                GIT_INDEX_FILE=str(gitdir / "index"), GIT_OBJECT_DIRECTORY=str(common / "objects"),
            )
        argv = ["push", str(remote), "HEAD:refs/heads/proof"]
        expected_ref = "refs/heads/proof"
        expected_head = head
        rejected = mode in ("protected-delete", "mixed-refused", "non-fast-forward", "quoted-refusal",
                            "upgrade-barrier", "upgrade-copy-failure")
        if mode == "new-branch":
            expected_ref = "refs/heads/new"
            argv = ["push", str(remote), "HEAD:" + expected_ref]
        elif mode == "mixed-refs":
            argv += ["HEAD:refs/heads/second"]
        elif mode == "mixed-refused":
            # Git feeds pre-push the refs the remote already has first, in
            # ref-name order, whatever the argv order: the valid fast-forward
            # of main therefore reaches the hook before the protected
            # deletion of master, and a hook reading only its first record
            # would let both through.
            expected_ref = "refs/heads/main"
            argv = ["push", str(remote), ":refs/heads/master", "HEAD:" + expected_ref]
            expected_head = base
        elif mode == "tag":
            command(writer, "tag", "publication-probe")
            expected_ref = "refs/tags/publication-probe"
            argv = ["push", str(remote), expected_ref]
        elif mode in ("delete-branch", "protected-delete"):
            expected_ref = "refs/heads/main" if mode == "protected-delete" else "refs/heads/proof"
            argv = ["push", str(remote), ":" + expected_ref]
            expected_head = base if rejected else ""
        elif mode in ("non-fast-forward", "admitted-rewrite", "quoted-refusal"):
            argv = ["push", "--force-with-lease=refs/heads/proof:" + head,
                    str(remote), "HEAD:refs/heads/proof"]
            expected_head = base if mode == "admitted-rewrite" else head
            if mode == "admitted-rewrite":
                local["PERL_LSP_ALLOW_HISTORY_REWRITE"] = "refs/heads/proof"
            if mode == "quoted-refusal":
                # A legal ref can contain shell command substitution. The printed
                # recovery commands must remain inert when copied into Bash.
                strange = "refs/heads/$(touch${IFS}unexpected)"
                command(writer, "push", str(remote), head + ":" + strange)
                expected_ref = strange
                argv = ["push", "--force", str(remote), "HEAD:" + strange]
        before = {
            "sentinel": digest(sentinel), "writer_sentinel": digest(writer / "sentinel.txt"),
            "hook": digest(hook), "head": command(writer, "rev-parse", "HEAD"),
        }
        result = subprocess.run([git, "-C", str(writer), *argv], env=local, capture_output=True)
        (case / "push.stdout").write_bytes(result.stdout)
        (case / "push.stderr").write_bytes(result.stderr)
        output = result.stdout + result.stderr
        build_calls = calls.read_text().splitlines() if calls.exists() else []
        if build_calls:
            raise AssertionError((mode, "publication invoked product tooling", build_calls))
        if rejected:
            if result.returncode == 0:
                raise AssertionError((mode, "guard unexpectedly allowed push"))
        elif result.returncode != 0:
            raise AssertionError((mode, result.returncode, output.decode(errors="replace")))
        actual = command(remote, "for-each-ref", "--format=%(objectname)", expected_ref)
        if mode in ("upgrade-barrier", "upgrade-copy-failure"):
            expected_head = base
        if actual != expected_head:
            raise AssertionError((mode, "unexpected remote ref", actual, expected_head))
        if mode == "mixed-refs":
            assert command(remote, "rev-parse", "refs/heads/second") == head
        if mode == "mixed-refused":
            assert command(remote, "rev-parse", "refs/heads/master") == base
        if mode in ("protected-delete", "mixed-refused"):
            assert b"Refusing deletion of protected ref" in output
        if mode in ("non-fast-forward", "quoted-refusal"):
            assert b"Refusing non-fast-forward push" in output
        if mode == "quoted-refusal":
            recovery = [line for line in output.decode().splitlines() if "Recover with:" in line]
            assert recovery, (mode, "refusal printed no recovery command")
            for line in recovery:
                fetch = line.split("Recover with:", 1)[1].split(" && ", 1)[0]
                captured = case / "recovery-argv"
                shell_git = tools / "git"
                shell_git.write_text(
                    "#!/usr/bin/env bash\nprintf '%s\\0' \"$@\" > "
                    + shlex.quote(str(captured)) + "\n", newline="\n",
                )
                shell_git.chmod(0o755)
                parsed = subprocess.run(["bash", "-c", fetch], cwd=writer, env=local)
                assert parsed.returncode == 0
                assert captured.read_bytes().split(b"\0") == [
                    b"fetch", str(remote).encode(), strange.encode(), b"",
                ]
            assert not (writer / "unexpected").exists()
        if mode == "upgrade-barrier":
            assert b"This push was refused so stale logic never guards it" in output
            assert hook.read_text() == source
            retry = subprocess.run([git, "-C", str(writer), *argv], env=local, capture_output=True)
            assert retry.returncode == 0, retry.stderr
            assert command(remote, "rev-parse", expected_ref) == head
            assert not calls.exists()
        elif mode == "upgrade-copy-failure":
            assert b"could not be self-updated" in output
            assert digest(hook) == before["hook"]
            assert not list(hook.parent.glob(hook.name + ".tmp.*")), "failed heal left a staging file"
        elif mode == "no-downgrade":
            assert b"keeping the installed hook" in output
            assert digest(hook) == before["hook"]
        else:
            assert digest(hook) == before["hook"]
        assert digest(sentinel) == before["sentinel"]
        assert digest(writer / "sentinel.txt") == before["writer_sentinel"]
        assert command(writer, "rev-parse", "HEAD") == before["head"]
        report["cases"].append({
            "case": mode, "push_exit": result.returncode, "remote_ref": expected_ref,
            "build_calls": build_calls, "outer_preserved": True,
        })
        (run / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({"evidence": str(run), "cases_passed": len(report["cases"])}))


if __name__ == "__main__":
    main()
