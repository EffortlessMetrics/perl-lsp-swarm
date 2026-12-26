"""Reports whose original bytes must survive through the native final step."""

from collections import Counter
import hashlib
import json

import native_public_api
import native_trusted


def contents(path):
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"missing or indirect report {path.name}")
    return path.read_bytes()


def digest(path):
    return hashlib.sha256(contents(path)).hexdigest()


def check(condition, name):
    if not condition:
        raise ValueError(f"incomplete or stale {name} report")


def reports(name, packet, output):
    """Resolve from the actual selector. Never let a directory listing define completeness."""
    subject = packet["subject"]
    retained = {}

    def get(stem):
        path = output / f"{stem}.json"
        raw = contents(path)
        retained[path.name] = hashlib.sha256(raw).hexdigest()
        return json.loads(raw)

    def suite(stem):
        result = get(stem)
        cases = result["expected"]
        check(
            isinstance(cases, list) and cases and all(isinstance(c, str) and c for c in cases)
            and len(set(cases)) == len(cases)
            and isinstance(result["passed"], list)
            and Counter(cases) == Counter(result["passed"]),
            stem,
        )

    if name == "formatting":
        record = get("formatter")
        check(
            record["result"] == "pass"
            and record["subject"]["repository_sha"] == subject["head"]
            and record["subject"]["repository_tree_sha"] == subject["tree"],
            name,
        )
    elif name in ("product-plan", "product"):
        data = get("product-plan" if name == "product-plan" else "product-run")
        check(data["plan"]["changed_paths"] == sorted(packet["paths"]), name)
    elif name == "queue-contract":
        suite("native-suites")
        portfolio = get("portfolio")
        check(
            portfolio["status"] == "planned"
            and portfolio["plan"]["changed_paths"] == sorted(packet["paths"])
            and "portfolio preview" in portfolio["plan"]["wide"]
            and portfolio["plan"]["obligations"]
            and portfolio["subject"] == {
                **{k: subject[k] for k in ("base", "head", "tree")},
                **{k: packet[k] for k in ("run_id", "run_attempt")},
            },
            name,
        )
    elif name == "enforcement":
        suite("enforcement-tests")
        policy = get("enforcement")
        check(policy["status"] == "SUCCESS" and not policy["findings"] and not get("docs-contract")["findings"], name)
    elif name == "workflow-policy":
        check(get("triggers")["overall_ok"] is True, name)
    elif name == "trusted-policy":
        mode = "merge_group" if len(subject["members"]) == 1 else "native_queue_stack"
        native_trusted.validate_tree(get("non-rust"), subject, mode)
        for member in subject["members"]:
            native_trusted.validate_containment(get(f"cp00-{member['number']}"), member, packet["repo"])
        if native_trusted.security_selected(packet["paths"]):
            for mode in ("check", "validate-baseline"):
                check(get(f"workflow-security-{mode}")["status"] == "pass", name)
    elif name == "merge-surface":
        get("merge-suites")
        surface = get("merge-surface")
        check(surface["head"] == subject["head"] and surface["result"] == "pass", name)
    elif name == "policy:check_from_raw":
        from native_policy import verify_staged

        verify_staged(get("from-raw-staged"), subject)
    elif name == "ripr-contract":
        suite("ripr-tests")
    elif name == "public-api":
        suite("api-filter")
    elif name == "dap-contract":
        get("dap-protocol-authority")
        check(get("dap-transport")["ok"] is True, name)
    elif name.startswith("shell:"):
        native_public_api.verify(name, packet, get(native_public_api.stem(name)))
    elif name.startswith("python:"):
        from native_policy import SCRIPT_PROTOCOLS

        test = name.removeprefix("python:")
        if test not in SCRIPT_PROTOCOLS:
            suite(test)
    elif name == "extension-tests":
        get(name)
    elif name == "vim-host":
        from native_editors import JOURNEYS

        get(name)
        for journey, variants in JOURNEYS.items():
            for variant in ("canonical", *variants):
                get(f"vim-{journey}-{variant}")
    return retained
