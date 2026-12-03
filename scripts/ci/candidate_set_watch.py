"""Read GitHub observations that can drift between full candidate-set reconciliations."""
import datetime
import functools
import json
import os
from pathlib import Path
import subprocess
import tomllib


def read_api(endpoint, *, pages=False):
    args = ["gh", "api", "--method", "GET"]
    if pages:
        args.extend(["--paginate", "--slurp"])
    return json.loads(subprocess.check_output([*args, endpoint]))


def observe(policy, repository, now, api=read_api):
    if policy["schema_version"] != 2 or policy["repository"].casefold() != repository.casefold():
        raise ValueError("candidate policy schema or repository mismatch")
    claims_by_issue = {}
    for claim in policy["claim"]:
        claims_by_issue.setdefault(claim["issue"], []).append(claim)
    if not claims_by_issue:
        raise ValueError("candidate policy has no claims")
    findings = []

    @functools.cache
    def pull(pr):
        return api(f"repos/{repository}/pulls/{pr}")

    for issue, claims in claims_by_issue.items():
        known, observed = set(), set()
        open_refs = set()
        pages = api(f"repos/{repository}/issues/{issue}/timeline?per_page=100", pages=True)
        if not isinstance(pages, list) or not pages or not all(isinstance(page, list) for page in pages):
            raise ValueError(f"invalid timeline pages for #{issue}")
        for page in pages:
            for event in page:
                source = (event.get("source") or {}).get("issue")
                if source and "pull_request" in source and source["state"] == "open":
                    if source["repository_url"].casefold().endswith("/repos/" + repository.casefold()):
                        open_refs.add(source["number"])
        for claim in claims:
            observed.update(entry["pr"] for entry in claim.get("observed", []))
            for candidate in claim.get("candidates", []):
                pr = candidate["pr"]
                known.add(pr)
                live, recorded = pull(pr), candidate["observation"]
                if live["state"] not in ("open", "closed") or type(live["merged"]) is not bool:
                    raise ValueError(f"invalid live state for #{pr}")
                if live["merged"] and live["state"] != "closed":
                    raise ValueError(f"contradictory live state for #{pr}")
                state = "merged" if live["merged"] else live["state"]
                if state != recorded["state"] or (pr in open_refs) != (state == "open"):
                    findings.append(f"issue #{issue}, PR #{pr}: state or open cross-reference changed")
                moment = datetime.datetime.fromisoformat(recorded["observed_at"])
                age = int(now.timestamp()) - int(moment.timestamp()) if moment.tzinfo else None
                if age is None or age < -300 or (state == "open" and age > 30 * 86400):
                    findings.append(f"PR #{pr}: refresh the observation timestamp")
                if state == "open" and (live["head"]["sha"], live["base"]["ref"]) != (
                    recorded["head_sha"], recorded["base_ref"]
                ):
                    findings.append(f"PR #{pr}: refresh the observed head or base")
        for pr in sorted(open_refs - known - observed):
            findings.append(f"issue #{issue}: unassigned open cross-reference #{pr}")
        for pr in sorted(observed - open_refs):
            print(f"issue #{issue}: observed cross-reference #{pr} is no longer open")
    return findings


if __name__ == "__main__":
    with Path("policy/pr-candidate-sets.toml").open("rb") as src:
        policy = tomllib.load(src)
    findings = observe(policy, os.environ["GITHUB_REPOSITORY"], datetime.datetime.now(datetime.timezone.utc))
    for finding in findings:
        print(finding)
    if findings:
        raise SystemExit("Candidate observations changed. Run explicit full reconciliation.")
    print("Candidate-set live observations checked.")
