"""Read the two commit-bound baselines through the protected #10063 landing owner.

The owner is passed by protected caller code, never selected by an event or
receipt. It reads current main and the accepted landing independently, and
retrieves native run/check records and immutable archive bytes. There is no
adapter installed here. Missing authority always leaves current main unproven.
"""

from dataclasses import dataclass
from datetime import datetime
from hashlib import sha256
import hashlib
from io import BytesIO
from pathlib import Path
import os
import sys
import tempfile
import json
import re
import stat
import subprocess
from zipfile import BadZipFile, ZipFile

from rust_small_evidence import unique_object
from hosted_queue_admission import producer_generation
from rust_small_group_leaf import PRODUCT_JOBS, REPOSITORY, TERMINAL_STEPS, exactly_one, has_step, require

FORMATTER = ".github/workflows/ci-group.yml"
UPLOAD = "Retain exact-group Rust Small receipt"
GENERATION = {key: "tree" for key in (".github", ".ci", ".cargo", "scripts", "xtask")}
GENERATION.update({key: "blob" for key in ("Cargo.lock", "Cargo.toml", "rustfmt.toml", "rust-toolchain.toml")})
MAX_BYTES = 16 * 1024 * 1024


@dataclass(frozen=True)
class Proof:
    # Native IDs and digests sealed by the protected group's acceptance record.
    workflow_id: int
    run_id: int
    attempt: int
    job_id: int
    artifact_id: int
    archive_sha256: str
    receipt_sha256: str


@dataclass(frozen=True)
class Landing:
    # Projection of the protected owner's authenticated accepted transition.
    repository: str
    branch: str
    group_ref: str
    base: str
    group: str
    landed: str
    tree: str
    approved_generation: str
    accepted_at: str
    landed_at: str
    entry_id: str
    group_gate_job: int
    formatter: Proof
    rust_small: Proof


@dataclass(frozen=True)
class ProtectedUpdate:
    """Independent #10063 projection of the accepted entry and protected ref update.

    A protected reader authenticates the native entry/removal, merge event and
    successful applicable rule suite on the ref update before constructing this
    value. Candidate metadata and newly produced M archives have no authority.
    """
    repository: str
    ref: str
    entry_id: str
    accepted_group: str
    previous_main: str
    merged_commit: str
    suite_id: int
    suite_result: str
    merge_queue_evaluation: str
    required_checks_evaluation: str


def stamp(value):
    result = datetime.fromisoformat(value.replace("Z", "+00:00"))
    require(result.tzinfo is not None, "timestamp lacks timezone")
    return result


def git(root, *args):
    return subprocess.check_output(["git", "--no-replace-objects", *args], cwd=root, text=True, timeout=10).strip()


def check_landing(root, m, landing, update):
    require(landing.repository == REPOSITORY and landing.branch == "refs/heads/main", "wrong landing owner")
    for value in (m, landing.group, landing.landed, landing.base, landing.tree, landing.approved_generation):
        require(isinstance(value, str) and re.fullmatch("[0-9a-f]{40}", value) and value != "0"*40,
                "invalid immutable subject")
    require(m == landing.landed and landing.base != landing.group, "wrong landed subject")
    require(isinstance(update, ProtectedUpdate) and isinstance(landing.entry_id, str) and landing.entry_id
            and type(update.suite_id) is int and update.suite_id > 0 and (update.suite_result, update.merge_queue_evaluation, update.required_checks_evaluation) == ("pass", "pass", "pass")
            and (update.repository, update.ref, update.entry_id, update.accepted_group,
                 update.previous_main, update.merged_commit) ==
                (REPOSITORY, landing.branch, landing.entry_id, landing.group, landing.base, m),
            "missing or mismatched protected transition")
    require(re.fullmatch(r"gh-readonly-queue/main/pr-[1-9][0-9]*-" + landing.base, landing.group_ref),
            "wrong singleton group ref")
    for commit in (landing.group, m):
        require(git(root, "cat-file", "-t", commit) == "commit"
                and git(root, "rev-parse", commit+"^{tree}") == landing.tree, "group/landed tree mismatch")
        require(git(root, "show", "-s", "--format=%P", commit) == landing.base, "singleton base mismatch")
    require(git(root, "cat-file", "-t", landing.approved_generation) == "commit", "unavailable protected generation")
    require(producer_generation(root, m, GENERATION) == producer_generation(root, landing.approved_generation, GENERATION),
            "producer differs from independently approved generation")
    # Until the owners approve a narrower transitive closure, include every
    # tracked input to Rust build scripts, Cargo and the formatter.
    require(git(root, "rev-parse", landing.approved_generation+"^{tree}") == landing.tree,
            "unapproved transitive producer inputs")
    require(stamp(landing.accepted_at) <= stamp(landing.landed_at), "qualification after landing")


@dataclass(frozen=True)
class CanonicalVerifiers:
    """Protected installer supplies immutable tool paths outside the subject."""
    xtask: Path
    tool_bin: Path
    # Issued by the protected tool installer independently of the artifact.
    digests: tuple[str, str, str, str]

    def tool_identity(self, root):
        result = []
        for tool in (self.xtask, *(self.tool_bin / name for name in ("cargo", "rustc", "rustfmt"))):
            require(tool.is_absolute() and not tool.resolve(strict=True).is_relative_to(root),
                    "verifier must be installed outside the subject")
            with tool.open("rb") as stream:
                result.append(hashlib.file_digest(stream, "sha256").hexdigest())
        require(tuple(result) == self.digests, "tool differs from protected installer identity")

    def verify(self, root, rail, data, landing):
        root = Path(root).resolve(strict=True)
        self.tool_identity(root)
        require(git(root, "rev-parse", "HEAD^{commit}") == landing.group, "wrong group verifier checkout")
        # No candidate-selected tools or ambient Git/Cargo configuration.
        with tempfile.TemporaryDirectory() as work:
            target = Path(work) / "receipt.json"
            target.write_bytes(data)
            bin_dir = Path(work) / "bin"
            bin_dir.mkdir()
            for name in ("cargo", "rustfmt", "rustc"):
                (bin_dir / name).symlink_to(self.tool_bin / name)
            env = {"PATH": str(bin_dir) + os.pathsep + os.defpath, "HOME": work,
                   "CARGO_NET_OFFLINE": "true", "GIT_CONFIG_NOSYSTEM": "1", "GIT_NO_REPLACE_OBJECTS": "1",
                   "RUSTUP_TOOLCHAIN": "1.100.0", "RUSTUP_AUTO_INSTALL": "0"}
            if rail == "formatter":
                command = [sys.executable, "-IB", Path(__file__).with_name("verify_rustfmt_receipt.py"),
                           "--receipt", target, "--root", root, "--candidate-sha", landing.group,
                           "--candidate-tree-sha", landing.tree, "--producer", "scripts/ci/rustfmt_check.py",
                           "--cargo", self.tool_bin / "cargo", "--rustfmt", self.tool_bin / "rustfmt",
                           "--rustc", self.tool_bin / "rustc"]
            else:
                command = [self.xtask, "--worktree-root", root, "rust-small-proof", "--verify-receipt", target]
            run = subprocess.run(command, cwd=root, env=env, timeout=60, capture_output=True)
            self.tool_identity(root)
            require(run.returncode == 0 and target.read_bytes() == data, rail + " canonical verifier refused")
        return sha256(data).hexdigest()


def receipt(observed, proof, name, member, group):
    metadata, archive = observed
    require(metadata["id"] == proof.artifact_id and metadata["expired"] is False and metadata["name"] == name,
            "wrong or expired artifact")
    expected = {"id": proof.run_id, "head_sha": group, "repository_id": 1244101844, "head_repository_id": 1244101844}
    require(all(metadata["workflow_run"][k] == v for k, v in expected.items()), "artifact owner mismatch")
    require(len(archive) <= MAX_BYTES and metadata["digest"] == "sha256:" + proof.archive_sha256
            and sha256(archive).hexdigest() == proof.archive_sha256, "archive digest mismatch")
    with ZipFile(BytesIO(archive)) as z:
        info = exactly_one(z.infolist(), "missing or ambiguous archive member")
        require(info.filename == member and info.file_size <= MAX_BYTES and not info.is_dir()
                and stat.S_IFMT(info.external_attr >> 16) in (0, stat.S_IFREG), "unexpected receipt member")
        data = z.read(info)
    require(sha256(data).hexdigest() == proof.receipt_sha256, "receipt differs from accepted bytes")
    return data


def verify_proof(root, owner, verifiers, landing, rail):
    proof = getattr(landing, rail)
    require(isinstance(proof, Proof) and all(type(n) is int and n > 0 for n in
            (proof.workflow_id, proof.run_id, proof.attempt, proof.job_id, proof.artifact_id)), "missing accepted proof IDs")
    group = landing.group
    capture = owner.native_capture(proof)
    run = capture["run"]
    jobs = capture["jobs"]
    require(capture["workflow"] == {"path": FORMATTER, "id": proof.workflow_id}, "wrong group registration")
    expected = {"id": proof.run_id, "workflow_id": proof.workflow_id, "run_attempt": proof.attempt,
                "event": "merge_group", "path": FORMATTER, "head_sha": group, "head_branch": landing.group_ref,
                "status": "completed", "conclusion": "success", "repository_id": 1244101844,
                "head_repository_id": 1244101844}
    require(all(run[k] == v for k, v in expected.items()) and capture["attempt"] == capture["final"] == run
            and capture["list"] == {"total_count": 1, "runs": [run]} and capture["parents"] == [landing.base],
            "wrong or incomplete group run/attempt")
    require(len(jobs) == capture["total_jobs"] and len({j["id"] for j in jobs}) == len(jobs)
            and all((j["run_id"], j["run_attempt"], j["head_sha"]) == (proof.run_id, proof.attempt, group)
                    for j in jobs), "duplicate, incomplete or stale group jobs")

    def completed(name, steps=(), conclusion="success"):
        job = exactly_one([j for j in jobs if j["name"] == name], "missing or duplicate " + name)
        require(job["status"] == "completed" and job["conclusion"] == conclusion
                and all(has_step(job, step, "success") for step in steps), "incomplete " + name)
        if conclusion == "success":
            require(stamp(job["completed_at"]) <= stamp(landing.accepted_at), "job finished after acceptance")
        return job

    gate = completed("CI Gate (Advisory Aggregate)", ["Gate summary"])
    require(gate["id"] == landing.group_gate_job, "wrong accepted group gate")
    completed("Perl LSP CI Result", ["Require terminal integration and native RIPR on this group attempt"])
    if rail == "rust_small":
        prefix = "Rust Small proof / "
        completed(prefix + "Route Perl LSP Rust Small", ["Select GitHub-hosted qualification for the native group"])
        for lane, (name, _) in PRODUCT_JOBS.items():
            if lane != "github":
                completed(prefix + name, conclusion="skipped")
        completed(prefix + "Perl LSP Rust Small Result", [*TERMINAL_STEPS, "Bind successful direct hosted group proof"])
        completed("Perl LSP Rust Small Result", ["Verify native Rust Small result"])
        name, command = PRODUCT_JOBS["github"]
        terminal = completed(prefix + name, [command, UPLOAD])
        artifact_name = f"rust-small-proof-{group}-{proof.run_id}-{proof.attempt}-rust-small-github"
        member = "rust-small-proof.json"
    else:
        terminal = completed("Rust formatting", ["Bind formatter evidence to the checked-out tree",
                             "Run candidate-bound rustfmt check", "Verify candidate-bound rustfmt receipt",
                             "Upload candidate-bound rustfmt receipt"])
        artifact_name = f"rustfmt-check-{group}-{proof.run_id}-{proof.attempt}"
        member = "rustfmt-check.json"
    url = f"https://github.com/{REPOSITORY}/actions/runs/{proof.run_id}/job/{proof.job_id}"
    check = {"id": proof.job_id, "name": terminal["name"], "head_sha": group, "status": "completed",
             "conclusion": "success", "app_id": 15368, "suite_id": run["check_suite_id"], "details_url": url}
    require(terminal["id"] == proof.job_id and terminal["html_url"] == url and capture["check"] == check,
            "wrong accepted producer check")
    observed = owner.native_artifact(proof)
    require(stamp(observed[0]["created_at"]) <= stamp(landing.accepted_at), "archive created after acceptance")
    data = receipt(observed, proof, artifact_name, member, group)
    record = json.loads(data, object_pairs_hook=unique_object)
    # The selected, generation-checked product job already ran the full canonical
    # verifier. Bind those accepted bytes to G again before associating their evidence with the protected update to M.
    if rail == "rust_small":
        require(record["schema_version"] == "rust_small_proof.v1" and record["result"] == "success"
                and record["subject"]["git_sha"] == group and record["subject"]["worktree_dirty"] is False,
                "wrong Rust receipt subject or result")
    else:
        require(record["schema_version"] == "rustfmt_check.v1" and record["receipt_kind"] == "rustfmt_check"
                and record["result"] == "pass" and record["subject"] == {"repository_sha": group,
                "repository_tree_sha": landing.tree}, "wrong formatter receipt subject or result")
    require(verifiers.verify(root, rail, data, landing) == proof.receipt_sha256,
            rail + " canonical verification missing")
    return run, sorted(jobs, key=lambda job: job["id"])


def evaluate(root, owner=None, verifiers=None):
    """Only a protected owner may supply this interface; there is no JSON authority input."""
    try:
        require(owner is not None, "protected landing producer unavailable")
        m = owner.current_main()
        landing = owner.accepted_landing(m)
        require(isinstance(landing, Landing), "missing accepted landing witness")
        update = owner.protected_update(m)
        check_landing(root, m, landing, update)
        f, r = landing.formatter, landing.rust_small
        require((f.workflow_id, f.run_id, f.attempt) == (r.workflow_id, r.run_id, r.attempt)
                and f.job_id != r.job_id and f.artifact_id != r.artifact_id,
                "rails must be independent leaves of one group attempt")
        require(isinstance(verifiers, CanonicalVerifiers), "protected semantic verifiers unavailable")
        formatter = verify_proof(root, owner, verifiers, landing, "formatter")
        rust = verify_proof(root, owner, verifiers, landing, "rust_small")
        require(formatter == rust, "group job inventory changed between accepted leaves")
        require(owner.accepted_landing(m) == landing and owner.protected_update(m) == update and owner.current_main() == m, "stale landing or main")
        return "CURRENT_PROVEN", m
    except (ValueError, OSError, RuntimeError, TypeError, KeyError, AttributeError, IndexError,
            BadZipFile, subprocess.SubprocessError) as error:
        return "CURRENT_NOT_PROVEN", str(error)


if __name__ == "__main__":
    verdict, reason = evaluate(None)
    print(f"{verdict}: {reason}")
    raise SystemExit(1)
