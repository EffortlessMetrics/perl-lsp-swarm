"""Publish an exact native Trivy artifact from protected main. Never check out G."""
import base64
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import time
from urllib.error import HTTPError
from urllib.parse import unquote, urlencode, urlsplit
from urllib.request import build_opener, HTTPRedirectHandler, Request
import zipfile

REPO = "EffortlessMetrics/perl-lsp-swarm"
REPO_ID = 1244101844
ROOT = ".github/workflows/native-pr-contracts.yml"
LEAF = ".github/workflows/ci-security-group.yml"
PUBLISHER = ".github/workflows/ci-security.yml"
WORKER = "pr-portfolio-ci-security / Trivy Repository Scan"
ARCHIVE_STEP = "Bind archived SARIF to the exact group attempt"
CATEGORY = "trivy-repository/"
MIB = 1024 * 1024
ZIP_MAX = 8 * MIB
SARIF_MAX = 16 * MIB
LOG_MAX = 16 * MIB
SHA = r"[0-9a-f]{40}"
DIGEST = r"[0-9a-f]{64}"
GUID = r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def positive_number(value):
    return type(value) is int and value > 0


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *unused):
        return None


class GitHub:
    def __init__(self, token):
        self.token = token
        self.http = build_opener(NoRedirect())

    def request(self, path, *, json_body=None, limit=4*MIB, download=False):
        req = Request("https://api.github.com/repos/" + REPO + "/" + path,
                      headers={"Authorization": "Bearer " + self.token,
                               "Accept": "application/vnd.github+json", "X-GitHub-Api-Version": "2022-11-28"},
                      data=None if json_body is None else json.dumps(json_body).encode())
        if json_body is not None:
            req.add_header("Content-Type", "application/json")
        try:
            response = self.http.open(req, timeout=12)
        except HTTPError as error:
            if not download or error.code not in (302, 307):
                raise ValueError(f"GitHub request failed with HTTP {error.code}") from None
            signed = urlsplit(error.headers["Location"])
            require(signed.scheme == "https" and signed.hostname and not signed.username and not signed.password
                    and signed.port in (None, 443) and signed.hostname.endswith((".blob.core.windows.net", ".githubusercontent.com")),
                    "unrecognized GitHub download redirect")
            # No authorization or request body is forwarded to signed storage URLs.
            response = self.http.open(Request(signed.geturl()), timeout=18)
        with response:
            length = response.headers.get("Content-Length")
            require(length is None or 0 <= int(length) <= limit, "response exceeds byte limit")
            raw = response.read(limit + 1)
            require(len(raw) <= limit, "response exceeds byte limit")
        return raw if download else json.loads(raw)


def protected_blob(path):
    return subprocess.check_output(["git", "rev-parse", "--verify", "HEAD:" + path], text=True).strip()


def check_sources(api, tree_oid, read_blob):
    # Read three nonrecursive Git trees. Never interpret a candidate symlink or fetch candidate code.
    for segment in (".github", "workflows"):
        entries = api.request("git/trees/" + tree_oid)
        require(entries["truncated"] is False, "truncated control tree")
        row, = [r for r in entries["tree"] if r["path"] == segment]
        require(row["type"] == "tree" and row["mode"] == "040000" and re.fullmatch(SHA, row["sha"]), "invalid control directory")
        tree_oid = row["sha"]
    entries = api.request("git/trees/" + tree_oid)
    require(entries["truncated"] is False, "truncated workflows tree")
    for path in (ROOT, LEAF):
        row, = [r for r in entries["tree"] if r["path"] == path.rsplit("/", 1)[1]]
        require(row["type"] == "blob" and row["mode"] == "100644" and row["sha"] == read_blob(path),
                "group producer differs from the protected workflow source")


def archive_payload(raw, expected):
    # Read one bounded regular file directly, with no extraction, path resolution or evaluation.
    with zipfile.ZipFile(io.BytesIO(raw)) as zf:
        item, = zf.infolist()
        require(item.filename == item.orig_filename == "trivy-results.sarif"
                and not item.flag_bits & 1 and item.compress_type in (zipfile.ZIP_DEFLATED, zipfile.ZIP_STORED)
                and stat.S_IFMT(item.external_attr >> 16) in (0, stat.S_IFREG)
                and 0 < item.file_size <= SARIF_MAX, "invalid native SARIF archive")
        with zf.open(item) as stream:
            data = stream.read(SARIF_MAX + 1)
        require(len(data) == item.file_size and hashlib.sha256(data).hexdigest() == expected,
                "SARIF bytes differ from the producer receipt")
    document = json.loads(data)
    require(document["version"] == "2.1.0" and "inlineExternalProperties" not in document, "unsupported SARIF document")
    run, = document["runs"]
    require(run["tool"]["driver"]["name"] == "Trivy" and "externalPropertyFileReferences" not in run,
            "wrong SARIF tool or external property file")
    # Neither source branch, commit, category nor target URI can come from the artifact.
    require(not run["tool"]["driver"].get("guid") and not run["tool"].get("extensions"), "unexpected tool identity")
    require(set(run.get("originalUriBaseIds", {})) == {"ROOTPATH"}, "unexpected Trivy root")
    for finding in run.get("results", []):
        for location in finding.get("locations", []):
            artifact = location["physicalLocation"]["artifactLocation"]
            path = urlsplit(artifact["uri"])
            plain = unquote(path.path)
            require(artifact.get("uriBaseId") == "ROOTPATH" and not path.scheme and not path.netloc and
                    not path.query and not path.fragment and plain and not plain.startswith("/") and
                    "\\" not in plain and all(s not in (".", "..", "") for s in plain.split("/")),
                    "nonlocal SARIF finding location")
    run["originalUriBaseIds"] = {"ROOTPATH":{"uri":"file:///github/workspace/"}}
    run.pop("versionControlProvenance", None)
    run["automationDetails"] = {"id": CATEGORY}
    encoded = gzip.compress(json.dumps(document, allow_nan=False, separators=(",", ":")).encode(), mtime=0)
    require(len(encoded) <= ZIP_MAX, "compressed SARIF exceeds upload budget")
    return base64.b64encode(encoded).decode("ascii")


def current_runner(api, run, source, event_id):
    observed = api.request(f"actions/runs/{event_id}")
    require(all(run[key] == observed[key] for key in
                ("id", "workflow_id", "run_attempt", "event", "status", "head_sha", "head_branch", "path")) and
            observed["workflow_id"] == source and observed["event"] == "merge_group" and
            observed["status"] == "completed" and observed["path"] == ROOT and
            all(observed[key]["id"] == REPO_ID for key in ("repository", "head_repository")),
            "native run was superseded or belongs to a different producer")


def attempt_jobs(api, run_id, attempt):
    path = f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page="
    first = api.request(path + "1")
    total = first["total_count"]
    require(0 < total <= 300, "attempt job count outside budget")
    jobs = list(first["jobs"])
    for i in range(2, (total+99)//100+1):
        page = api.request(path + str(i))
        require(page["total_count"] == total, "attempt roster changed")
        jobs.extend(page["jobs"])
    require(len(jobs) == total == len({j["id"] for j in jobs}), "incomplete attempt jobs")
    return jobs


def selected_trivy(api, jobs, run_id, attempt, base, group, read_blob):
    selector, = [j for j in jobs if j["name"] == "select"]
    require(selector["run_id"] == run_id and selector.get("run_attempt", attempt) == attempt and
            selector["head_sha"] == group and positive_number(selector["id"]) and selector["labels"] == ["ubuntu-24.04"]
            and selector["status"] == "completed" and selector["conclusion"] == "success", "native selector did not succeed")
    for name in ("Record protected Trivy scope", "Select contracts on the base and group"):
        step, = [s for s in selector["steps"] if s["name"] == name]
        require(step["status"] == "completed" and step["conclusion"] == "success", "unproven path selection")
    log = api.request(f"actions/jobs/{selector['id']}/logs", download=True, limit=LOG_MAX)
    marker = rb"(?m)^(?:\d{4}-\d\d-\d\dT[0-9:.]+Z )?NATIVE_TRIVY_SCOPE_V1 ([^\r\n ]+) ([0-9a-f]{40}) ([0-9a-f]{40}) (selected|excluded)\r?$"
    record, = re.findall(marker, log)
    require(record[0] == f"{base}:{group}:{run_id}:{attempt}".encode() and record[1] != b"0"*40 and
            record[2] == read_blob("scripts/ci/group_pr_portfolio.py").encode(), "stale or untrusted scope decision")
    return record[3] == b"selected"


def publish(api, event, trusted, read_blob=protected_blob, wait=time.sleep):
    run = event["workflow_run"]
    require(event["action"] == "completed" and event["repository"]["id"] == REPO_ID
            and event["repository"]["full_name"] == REPO and event["repository"]["default_branch"] == "main"
            and run["repository"]["id"] == run["head_repository"]["id"] == REPO_ID, "foreign workflow completion")
    run_id, attempt, group = run["id"], run["run_attempt"], run["head_sha"]
    require(positive_number(run_id) and positive_number(attempt) and re.fullmatch(SHA, group), "invalid run identity")
    branch = run["head_branch"]
    match = re.fullmatch(r"gh-readonly-queue/main/pr-[1-9][0-9]*-(" + SHA + ")", branch)
    require(match, "not a native main queue subject")
    base, ref = match[1], "refs/heads/" + branch
    require(base != group and "0"*40 not in (base, group), "invalid group/base pair")
    source = api.request("actions/workflows/native-pr-contracts.yml")
    require(source["path"] == ROOT and positive_number(source["id"]) and event["workflow"]["id"] == source["id"],
            "workflow file does not own the event")
    current_runner(api, run, source["id"], run_id)
    jobs = attempt_jobs(api, run_id, attempt)
    producers = [j for j in jobs if j["name"] == WORKER]
    artifacts = api.request(f"actions/runs/{run_id}/artifacts?" +
                            urlencode({"name":f"trivy-repo-scan-{group}-{attempt}", "per_page":2}))
    records = artifacts["artifacts"]
    require(len(records) == artifacts["total_count"] <= 1, "ambiguous or incomplete native artifact result")
    commit = api.request("git/commits/" + group)
    require(commit["sha"] == group and [p["sha"] for p in commit["parents"]] == [base] and
            re.fullmatch(SHA, commit["tree"]["sha"]), "group is not the named squash of B")
    check_sources(api, commit["tree"]["sha"], read_blob)
    selected = selected_trivy(api, jobs, run_id, attempt, base, group, read_blob)
    if not selected:
        require(not records and (not producers or len(producers) == 1 and producers[0]["conclusion"] == "skipped"),
                "archive or execution contradicts protected scope exclusion")
        return "Protected cumulative path selection excluded Trivy for this exact group and attempt."
    job, = producers
    artifact, = records
    require(job["run_id"] == run_id and job.get("run_attempt", attempt) == attempt and job["head_sha"] == group
            and job["status"] == "completed" and job["conclusion"] in ("success", "failure")
            and job["labels"] == ["ubuntu-24.04"] and positive_number(job["id"]), "wrong native Trivy worker")
    def step(name):
        row, = [s for s in job["steps"] if s["name"] == name]
        require(row["status"] == "completed", "producer step did not finish")
        return row["conclusion"]
    require(all(step(s) == "success" for s in ("Verify native group source",
            "Run Trivy vulnerability scanner (filesystem mode)", "Upload Trivy scan results (artifact)", ARCHIVE_STEP))
            and step("Run Trivy vulnerability scanner (table format for PR comments)") in ("success","failure"),
            "native Trivy report was not generated and archived")
    num = artifact["id"]
    origin = artifact.get("workflow_run")
    require(positive_number(num) and artifact["expired"] is False and
            artifact["name"] == f"trivy-repo-scan-{group}-{attempt}" and 0 < artifact["size_in_bytes"] <= ZIP_MAX and
            (origin is None or (origin["id"] == run_id and origin["repository_id"] == origin["head_repository_id"] == REPO_ID
             and origin["head_sha"] == group and origin["head_branch"] == branch)) and
            re.fullmatch("sha256:"+DIGEST, artifact["digest"]), "invalid native artifact identity or size")

    log = api.request(f"actions/jobs/{job['id']}/logs", download=True, limit=LOG_MAX)
    # GitHub prefixes expanded script lines with timestamps too. Match only the
    # literal emitted record. Multiple records are ambiguous and fail closed.
    marker = rb"(?m)^(?:\d{4}-\d\d-\d\dT[0-9:.]+Z )?NATIVE_TRIVY_ARCHIVE_V1 ([^\r\n ]+) ([0-9]+) ([0-9a-f]{64})\r?$"
    receipt, = re.findall(marker, log)
    require(receipt[:2] == (f"{base}:{group}:{run_id}:{attempt}".encode(), str(num).encode()),
            "log receipt refers to another subject or artifact")
    raw = api.request(f"actions/artifacts/{num}/zip", download=True, limit=ZIP_MAX)
    require("sha256:"+hashlib.sha256(raw).hexdigest() == artifact["digest"], "ZIP digest mismatch")
    payload = archive_payload(raw, receipt[2].decode())
    main = api.request("branches/main")
    require(main["protected"] is True and main["commit"]["sha"] == trusted, "protected publisher revision moved")
    current_runner(api, run, source["id"], run_id)
    active = api.request("git/ref/heads/" + branch)
    require(active["ref"] == ref and active["object"]["type"] == "commit" and active["object"]["sha"] == group, "native ref was deleted or moved")

    ticket = api.request("code-scanning/sarifs", json_body={"commit_sha":group, "ref":ref,
                         "sarif":payload, "tool_name":"Trivy", "checkout_uri":"file:///github/workspace/"})["id"]
    require(isinstance(ticket, str) and re.fullmatch(GUID, ticket), "invalid upload tracking ID")
    print("GitHub accepted SARIF upload " + ticket + " for " + group, flush=True)
    for _ in range(12):
        status = api.request("code-scanning/sarifs/" + ticket)["processing_status"]
        if status == "complete":
            break
        require(status == "pending", "GitHub rejected SARIF processing: "+ticket)
        wait(5)
    else:
        raise ValueError("SARIF processing still pending for "+ticket)
    analysis, = api.request("code-scanning/analyses?" + urlencode({"sarif_id":ticket,"per_page":2}))
    require(analysis["sarif_id"] == ticket and analysis["commit_sha"] == group and analysis["ref"] == ref and
            analysis["error"] == "" and not analysis.get("warning") and
            analysis["tool"]["name"] == "Trivy" and analysis["category"].rstrip("/") == CATEGORY.rstrip("/"),
            "GitHub processed an analysis with different provenance")
    return f"Published Trivy SARIF {ticket} from artifact {num} for {ref} at {group}."


def main():
    env = os.environ
    trusted = env["GITHUB_WORKFLOW_SHA"]
    require(env["GITHUB_EVENT_NAME"] == "workflow_run" and env["GITHUB_REPOSITORY"] == REPO and
            env["GITHUB_REPOSITORY_ID"] == str(REPO_ID) and env["GITHUB_REF"] == "refs/heads/main" and
            env["GITHUB_WORKFLOW_REF"] == f"{REPO}/{PUBLISHER}@refs/heads/main" and
            re.fullmatch(SHA, trusted) and subprocess.check_output(["git","rev-parse","HEAD"], text=True).strip() == trusted,
            "publisher is not running protected default-branch code")
    message = publish(GitHub(env["GH_TOKEN"]), json.loads(Path(env["GITHUB_EVENT_PATH"]).read_bytes()), trusted)
    with open(env["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as output:
        print(message, file=output)


if __name__ == "__main__":
    main()
