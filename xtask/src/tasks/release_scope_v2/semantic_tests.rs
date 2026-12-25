//! Semantic falsifiers for `release-scope-v2 emit|verify` over real Git objects.
//!
//! Every mutation starts from inputs that emit and verify, and every document
//! digest is recomputed after mutation, so a refusal is never an incidental
//! digest or JSON failure. All evidence here is synthetic.

use super::authorities::{
    Authorities, LandedAuthorities, LeafFacts, Scratch, TopologyManifest, TopologySubject, accept,
    as_product_change, python,
};
use super::inputs::{ReleaseScopeInputs, SWARM_REPOSITORY, parse_json, sha256_digest};
use super::refusal::{Refusal, RefusalCode};
use super::semantic::{Evaluation, emit, verify};
use super::subjects::{Checkout, VERSION_DERIVED_PATHS};
use super::*;
use crate::tasks::sync_divergence::{ScaffoldConfig, scaffold};
use crate::utils::project_root;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use xtask::git_ancestry::{is_ancestor, is_ancestor_verdict};
use xtask::pre_freeze_public_beta_acceptance::{CELLS, SCHEMA, ZeroBudgetCounts};

type TestResult<T = ()> = Result<T, String>;
type Edit = fn(&mut Value) -> TestResult;

fn text(error: impl std::fmt::Display) -> String {
    format!("{error:#}")
}

/// Synthetic leaf producers plus the landed frozen→prepared source comparison.
///
/// The full landed topology checker also derives the inventory from Cargo
/// metadata, which a miniature repository cannot provide.
struct SyntheticAuthorities;

const COMPARE_TOPOLOGIES: &str = r#"
import json, sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
import generate_release_topology as topology
frozen, prepared = (topology.load_manifest(Path(path)) for path in sys.argv[2:4])
subjects = [topology.immutable_projection(item) for item in (frozen, prepared)]
for subject in subjects:
    subject.pop("sources")
if subjects[0] != subjects[1]:
    raise SystemExit("prepared topology changes an immutable frozen product subject")
topology.validate_source_transition(frozen, prepared, Path(sys.argv[4]), Path(sys.argv[5]))
"#;

fn synthetic_leaf(bytes: &[u8]) -> Result<LeafFacts, Refusal> {
    let value: Value = parse_json(bytes, "synthetic leaf")?;
    let field = |name: &str| value[name].as_str().unwrap_or_default().to_string();
    let status = field("status");
    Ok(LeafFacts {
        subject_sha: field("subject_sha"),
        topology_digest: field("topology_digest"),
        failure: (status == "failed").then(|| status.clone()),
        gap: (status != "passed").then_some(status),
    })
}

impl Authorities for SyntheticAuthorities {
    fn frozen_topology(&self, _frozen: &TopologySubject<'_>) -> Result<(), Refusal> {
        Ok(())
    }

    fn prepared_topology(
        &self,
        frozen: &TopologySubject<'_>,
        prepared: &TopologySubject<'_>,
        _vsix_mapping: Option<&[u8]>,
    ) -> Result<(), Refusal> {
        let scratch = Scratch::new()?;
        let scripts = project_root()
            .map_err(|error| Refusal::new(RefusalCode::NotProven, text(error)))?
            .join("scripts");
        let output = python()
            .arg("-c")
            .arg(COMPARE_TOPOLOGIES)
            .arg(scripts)
            .arg(scratch.write("frozen.json", frozen.bytes)?)
            .arg(scratch.write("prepared.json", prepared.bytes)?)
            .arg(frozen.checkout.root())
            .arg(prepared.checkout.root())
            .output()
            .map_err(|error| Refusal::new(RefusalCode::NotProven, text(error)))?;
        accept(&output, RefusalCode::TopologyInvalid, "topology comparison")
            .map_err(as_product_change)
    }

    fn installed_acceptance(
        &self,
        packet: &[u8],
        _requirements: &[u8],
        _topology: &TopologyManifest,
    ) -> Result<LeafFacts, Refusal> {
        synthetic_leaf(packet)
    }

    fn release_integrity(
        &self,
        evidence: &[u8],
        _subject_sha: &str,
        _topology_digest: &str,
    ) -> Result<LeafFacts, Refusal> {
        synthetic_leaf(evidence)
    }
}

/// A miniature development and publication history plus editable evidence.
struct World {
    directory: tempfile::TempDir,
    base: String,
    frozen: String,
    observed: String,
    documents: BTreeMap<String, Value>,
    inputs: Value,
}

impl World {
    fn repository(&self) -> PathBuf {
        self.directory.path().join("repository")
    }

    fn git(&self, arguments: &[&str]) -> TestResult<String> {
        let output = xtask::git_environment::isolate(Command::new("git"))
            .args(["-c", "user.name=fixture", "-c", "user.email=fixture@example.invalid"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .args(arguments)
            .current_dir(self.repository())
            .output()
            .map_err(text)?;
        require(
            output.status.success(),
            format!("git {arguments:?}: {}", String::from_utf8_lossy(&output.stderr)),
        )?;
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn commit(&self, files: &[(&str, String)], message: &str) -> TestResult<String> {
        for (path, contents) in files {
            let path = self.repository().join(path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(text)?;
            }
            fs::write(path, contents).map_err(text)?;
        }
        self.git(&["add", "--all"])?;
        self.git(&["commit", "--quiet", "--message", message])?;
        self.git(&["rev-parse", "HEAD"])
    }

    /// A valid pre-preparation freeze.
    fn new() -> TestResult<Self> {
        let directory = tempfile::tempdir().map_err(text)?;
        fs::create_dir_all(directory.path().join("repository")).map_err(text)?;
        let mut world = Self {
            directory,
            base: String::new(),
            frozen: String::new(),
            observed: String::new(),
            documents: BTreeMap::new(),
            inputs: Value::Null,
        };
        world.git(&["init", "--quiet", "--initial-branch", "main"])?;
        world.base = world.commit(&[("README.md", "fixture\n".into())], "published baseline")?;
        let mut files = version_files("0.17.0");
        files.push(("src/lib.rs", "pub fn landed() {}\n".into()));
        world.frozen = world.commit(&files, "feat: landed work")?;
        world.observed = world.commit(&[("NOTES.md", "after\n".into())], "docs: later")?;
        world.describe()?;
        Ok(world)
    }

    fn receipt(&self, path: &str, repository: &str, sha: &str) -> Value {
        json!({
            "evidence": {
                "kind": "repository_receipt",
                "ref": format!("repo:{repository}:receipts/{path}@{sha}"),
                "digest": "computed"
            },
            "path": path
        })
    }

    fn describe(&mut self) -> TestResult {
        let (frozen, observed) = (self.frozen.clone(), self.observed.clone());
        let topology = self.topology("0.17.0", &frozen, None)?;
        let topology_digest = sha256_digest(&encode(&topology)?);
        let leaf = json!({
            "subject_sha": frozen, "topology_digest": topology_digest, "status": "passed"
        });
        let ledger = self.ledger(&frozen, &self.base)?;
        self.documents = BTreeMap::from([
            ("observation.json".into(), observation(&frozen, &observed)),
            (
                "denominator.json".into(),
                json!({
                    "schema_version": "perl_lsp.release_blocker_denominator.v1",
                    "release": "0.18.0",
                    "frozen_product_sha": frozen,
                    "feature_intake_closed": true,
                    "blockers": [
                        {"blocker_id": "critic", "controller_issue": 80001},
                        {"blocker_id": "text-sync", "controller_issue": 80002}
                    ]
                }),
            ),
            ("critic.json".into(), closeout("critic", 80001, &frozen, false)),
            ("text-sync.json".into(), closeout("text-sync", 80002, &frozen, true)),
            ("claim.json".into(), json!({"synthetic": true})),
            ("limitation.json".into(), json!({"synthetic": true})),
            ("topology.json".into(), topology),
            ("installed.json".into(), leaf.clone()),
            ("requirements.json".into(), json!({})),
            ("integrity.json".into(), leaf),
            ("lineage.json".into(), ledger),
        ]);
        let swarm = |path: &str, sha: &str| self.receipt(path, SWARM_REPOSITORY, sha);
        self.inputs = json!({
            "schema_version": "perl_lsp.release_scope_inputs.v1",
            "swarm": {
                "repository": SWARM_REPOSITORY,
                "path": "repository",
                "main_anchor_sha": observed,
                "preparation_anchor_sha": null
            },
            "publication": {
                "repository": "EffortlessMetrics/perl-lsp",
                "path": "repository",
                "boundary_sha": self.base,
                "target_sha": self.base
            },
            "observation_sha": observed,
            "frozen_product_sha": frozen,
            "prepared_swarm_sha": null,
            "pull_request_observation": swarm("observation.json", &observed),
            "blocker_denominator": swarm("denominator.json", &frozen),
            "blockers": [
                {"blocker_id": "critic", "closeout": swarm("critic.json", &frozen)},
                {"blocker_id": "text-sync", "closeout": swarm("text-sync.json", &frozen)}
            ],
            "product_claims": [
                {
                    "id": "critic.product", "strength": "full",
                    "statement": "Critic is native.", "proof": swarm("claim.json", &frozen)
                },
                {
                    "id": "text-sync.product", "strength": "bounded",
                    "statement": "Sync is bounded.", "proof": swarm("claim.json", &frozen)
                }
            ],
            "known_limitations": [{
                "id": "text-sync", "statement": "Only full-document sync is claimed.",
                "proof": swarm("limitation.json", &frozen)
            }],
            "topology": swarm("topology.json", &frozen),
            "preparation": null,
            "installed_acceptance": {
                "packet": swarm("installed.json", &frozen),
                "requirements": swarm("requirements.json", &frozen)
            },
            "release_integrity": swarm("integrity.json", &frozen),
            "lineage": self.receipt("lineage.json", "EffortlessMetrics/perl-lsp", &frozen)
        });
        Ok(())
    }

    /// Commit `files` on top of the frozen product and point the inputs at it.
    fn prepare(&mut self, files: &[(&str, String)]) -> TestResult<String> {
        self.git(&["checkout", "--quiet", "--detach", &self.frozen])?;
        let prepared = self.commit(files, "chore: prepare")?;
        self.select_prepared(&prepared)?;
        Ok(prepared)
    }

    fn select_prepared(&mut self, prepared: &str) -> TestResult {
        let topology = self.topology("0.18.0", &self.frozen, Some(prepared))?;
        self.documents.insert("prepared-topology.json".into(), topology);
        let ledger = self.ledger(prepared, &self.base)?;
        self.documents.insert("lineage.json".into(), ledger);
        self.inputs["prepared_swarm_sha"] = json!(prepared);
        self.inputs["swarm"]["preparation_anchor_sha"] = json!(prepared);
        self.inputs["preparation"] = json!({
            "topology": self.receipt("prepared-topology.json", SWARM_REPOSITORY, prepared),
            "vsix_mapping": null
        });
        self.inputs["lineage"] =
            self.receipt("lineage.json", "EffortlessMetrics/perl-lsp", prepared);
        Ok(())
    }

    fn topology(&self, release: &str, frozen: &str, prepared: Option<&str>) -> TestResult<Value> {
        let subject = prepared.unwrap_or(frozen);
        let mut sources = serde_json::Map::new();
        for path in
            ["Cargo.toml", "Cargo.lock", "fixture/Cargo.toml", "vscode-extension/package.json"]
        {
            let bytes = self.blob(subject, path)?;
            let digest = sha256_digest(&bytes).replacen("sha256:", "", 1);
            sources.insert(path.into(), json!({"path": path, "sha256": digest}));
        }
        Ok(json!({
            "schema": 1, "release": release, "track": "public-beta",
            "frozen_product_sha": frozen, "prepared_swarm_sha": prepared,
            "workspace_version": release,
            "published_crates": [{
                "name": "fixture-crate", "package_path": "fixture", "version": release,
                "publish_order": 1, "internal_dependencies": []
            }],
            "crate_count": 1,
            "binary_targets": [{
                "target": "x86_64-unknown-linux-gnu", "os": "linux", "architecture": "x86_64"
            }],
            "archive_count": 1,
            "vsix": {"version": release, "asset_name": format!("perl-lsp-rs-{release}.vsix")},
            "sources": sources
        }))
    }

    fn blob(&self, commit: &str, path: &str) -> TestResult<Vec<u8>> {
        super::subjects::committed_blob(&self.repository(), commit, path).map_err(text)
    }

    fn ledger(&self, source: &str, target: &str) -> TestResult<Value> {
        let output = self.directory.path().join("scaffold.json");
        drop(fs::remove_file(&output));
        scaffold(ScaffoldConfig {
            source: source.into(),
            boundary: self.base.clone(),
            target: target.into(),
            ledger: output.clone(),
            working_directory: Some(self.repository()),
        })
        .map_err(text)?;
        serde_json::from_slice(&fs::read(output).map_err(text)?).map_err(text)
    }

    /// Write the evidence with honest digests and load the inputs.
    fn load(&self) -> TestResult<ReleaseScopeInputs> {
        for (name, value) in &self.documents {
            fs::write(self.directory.path().join(name), encode(value)?).map_err(text)?;
        }
        let mut inputs = self.inputs.clone();
        self.bind_digests(&mut inputs)?;
        let path = self.directory.path().join("inputs.json");
        fs::write(&path, encode(&inputs)?).map_err(text)?;
        ReleaseScopeInputs::load(&path).map_err(text)
    }

    fn bind_digests(&self, value: &mut Value) -> TestResult {
        if value["evidence"]["digest"] == "computed" {
            let name = value["path"].as_str().unwrap_or_default().to_string();
            if let Some(document) = self.documents.get(&name) {
                value["evidence"]["digest"] = json!(sha256_digest(&encode(document)?));
            }
        }
        match value {
            Value::Object(object) => {
                object.values_mut().try_for_each(|item| self.bind_digests(item))
            }
            Value::Array(items) => items.iter_mut().try_for_each(|item| self.bind_digests(item)),
            _ => Ok(()),
        }
    }

    fn evaluate<A: Authorities, T>(
        &self,
        authorities: &A,
        operation: impl FnOnce(&Evaluation<'_, A>) -> Result<T, Refusal>,
    ) -> TestResult<Result<T, Refusal>> {
        let inputs = self.load()?;
        let verifier_root = project_root().map_err(text)?;
        Ok(operation(&Evaluation {
            inputs: &inputs,
            base: self.directory.path(),
            verifier_root: &verifier_root,
            authorities,
        }))
    }

    fn emit(&self) -> TestResult<Result<String, Refusal>> {
        self.evaluate(&SyntheticAuthorities, emit)
    }

    fn verify(&self, packet: &str) -> TestResult<Result<ReleaseScopeV2, Refusal>> {
        self.evaluate(&SyntheticAuthorities, |evaluation| verify(evaluation, packet.as_bytes()))
    }

    fn accepted(&self) -> TestResult<String> {
        self.emit()?.map_err(|refusal| format!("control must emit: {refusal}"))
    }
}

fn encode(value: &Value) -> TestResult<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(text)
}

fn version_files(version: &str) -> Vec<(&'static str, String)> {
    vec![
        (
            "Cargo.toml",
            format!(
                "[workspace.package]\nversion = '{version}'\n\n[workspace.dependencies]\n\
                 fixture-crate = {{ path = 'fixture', version = '{version}' }}\n"
            ),
        ),
        ("Cargo.lock", format!("[[package]]\nname = 'fixture-crate'\nversion = '{version}'\n")),
        (
            "fixture/Cargo.toml",
            format!("[package]\nname = 'fixture-crate'\nversion = '{version}'\n"),
        ),
        (
            "vscode-extension/package.json",
            format!("{{\"name\": \"perl-lsp-rs\", \"version\": \"{version}\"}}\n"),
        ),
    ]
}

fn observation(landed: &str, observed: &str) -> Value {
    let row = |number: u64, state: &str, disposition: &str, landed: Option<&str>| {
        json!({
            "number": number, "head_sha": format!("{number:040x}"), "state": state,
            "is_draft": number == 90002, "disposition": disposition,
            "controlling_issue": number - 10000, "landed_sha": landed
        })
    };
    json!({
        "schema_version": "perl_lsp.release_pull_request_observation.v1",
        "repository": SWARM_REPOSITORY,
        "observation_sha": observed,
        "observed_count": 3,
        // Deliberately unsorted: output order must not depend on listing order.
        "pull_requests": [
            row(90003, "merged", "already-included", Some(landed)),
            row(90001, "closed", "superseded", None),
            row(90002, "open", "post-0.18", None)
        ]
    })
}

/// A packet the landed `blocker_closeout.v1` validator accepts.
fn closeout(id: &str, issue: u64, sha: &str, bounded: bool) -> Value {
    let claim = format!("{id}.product");
    let evidence = |kind: &str, reference: String| json!({"kind": kind, "ref": reference, "digest": sha256_digest(reference.as_bytes())});
    let project = "https://github.com/EffortlessMetrics/perl-lsp-swarm";
    let landed = |pr: u64| {
        evidence("repository_receipt", format!("repo:receipts/integration/pr-{pr}@{sha}"))
    };
    let pr = issue + 10;
    let head = "a".repeat(40);
    let (preserves, narrows, limitations) = if bounded {
        (json!([]), json!([claim]), json!(["Only full-document sync is claimed."]))
    } else {
        (json!([claim]), json!([]), json!([]))
    };
    json!({
        "schema_version": "blocker_closeout.v1",
        "release": "0.18.0",
        "blocker_id": id,
        "controller_issue": issue,
        "semantic_controller": {
            "issue": issue,
            "claims": [
                {"id": claim, "proof_class": "product_test", "claim_scope": "product_behavior"}
            ],
            "evidence": evidence("github_issue", format!("{project}/issues/{issue}"))
        },
        "status": if bounded { "bounded_limitation" } else { "resolved" },
        "observed_main_sha": sha,
        "implementation_prs": [pr],
        "merged_shas": [sha],
        "implementation_contributions": [{
            "implementation_pr": pr, "candidate_head_sha": head, "merged_sha": sha,
            "claim_ids": [claim], "relation": "implements",
            "evidence": evidence("github_pull", format!("{project}/pull/{pr}"))
        }],
        "landed_integrations": [{
            "implementation_pr": pr, "candidate_head_sha": head, "landed_sha": sha,
            "kind": "squash", "evidence": landed(pr)
        }],
        "reviews": [{
            "authority_kind": "implementation_pr", "authority_number": pr,
            "current_head_synthesis":
                evidence("github_review", format!("{project}/pull/{pr}#pullrequestreview-1")),
            "reviewed_head": head, "status": "current",
            "unresolved_material_findings": 0, "finding_refs": []
        }],
        "proof": {
            "required": ["behavior"], "passed": ["behavior"], "not_proven": [],
            "observations": [{
                "id": "behavior", "claim_ids": [claim], "subject_sha": sha, "status": "passed",
                "proof_class": "product_test", "claim_scope": "product_behavior",
                "evidence": evidence("github_check", format!("{project}/actions/runs/1/job/1")),
                "evidence_subject_sha": sha
            }]
        },
        "claim_effect": {
            "preserves": preserves, "narrows": narrows, "limitations": limitations,
            "unchanged_claims": []
        },
        "follow_ups": [],
        "invalidation_paths": ["Any load-bearing identity changes."],
        "shared_implementation_relations": []
    })
}

fn expect_refusal<T>(
    result: Result<T, Refusal>,
    code: RefusalCode,
    case: &str,
) -> TestResult<Refusal> {
    match result {
        Ok(_) => Err(format!("{case}: accepted, expected {}", code.as_str())),
        Err(refusal) if refusal.code == code => Ok(refusal),
        Err(refusal) => Err(format!("{case}: expected {}, got {refusal}", code.as_str())),
    }
}

/// Apply `edit`, prove it changed something, and return the prior value.
fn mutate(value: &mut Value, case: &str, edit: Edit) -> TestResult<Value> {
    let before = value.clone();
    edit(value)?;
    require(*value != before, format!("{case}: the mutation changed nothing"))?;
    Ok(before)
}

fn array<'a>(value: &'a mut Value, name: &str) -> TestResult<&'a mut Vec<Value>> {
    value[name].as_array_mut().ok_or_else(|| format!("{name} is not an array"))
}

#[test]
fn valid_unprepared_freeze_emits_and_verifies_deterministically() -> TestResult {
    let mut world = World::new()?;
    let packet = world.accepted()?;
    let receipt = world.verify(&packet)?.map_err(text)?;
    require(receipt.prepared_swarm_sha.is_none(), "a preparation was invented")?;
    require(receipt.blockers.len() == 2, "a blocker was dropped")?;
    require(
        receipt.product_claims.iter().any(|claim| {
            claim.id == "text-sync.product" && claim.strength == ClaimStrength::Bounded
        }),
        "the bounded limitation lost its narrowed claim",
    )?;
    require(world.accepted()? == packet, "identical inputs produced different bytes")?;

    // Collection order is presentation, so it cannot reach the canonical bytes.
    for name in ["blockers", "product_claims"] {
        array(&mut world.inputs, name)?.reverse();
    }
    require(world.accepted()? == packet, "input order changed the canonical bytes")
}

#[test]
fn valid_version_only_preparation_emits_and_verifies() -> TestResult {
    let mut world = World::new()?;
    let prepared = world.prepare(&version_files("0.18.0"))?;
    let packet = world.accepted()?;
    let receipt = world.verify(&packet)?.map_err(text)?;
    require(receipt.prepared_swarm_sha == Some(prepared.clone()), "prepared subject was lost")?;
    require(receipt.lineage.subject_sha == prepared, "final lineage kept the frozen source")?;
    require(receipt.topology.subject_sha == world.frozen, "topology left the frozen product")
}

#[test]
fn landed_authorities_cannot_authorize_a_freeze_yet() -> TestResult {
    let world = World::new()?;
    let landed = LandedAuthorities { verifier_root: project_root().map_err(text)? };
    let facts = landed.release_integrity(b"{\"status\":\"passed\"}", "a", "b").map_err(text)?;
    require(facts.gap.is_some(), "an arbitrary pass wrapper became integrity proof")?;
    // The synthetic topology is shape-valid for the engine, not for the landed checker.
    expect_refusal(
        world.evaluate(&landed, emit)?,
        RefusalCode::TopologyInvalid,
        "landed topology checker",
    )?;
    Ok(())
}

/// The strongest bundle the installed validator accepts: complete and all-pass.
fn complete_installed_bundle() -> (Value, Value) {
    let subject = json!({
        "candidate_id": "synthetic", "repository_sha": "a".repeat(40),
        "topology_digest": format!("sha256:{}", "b".repeat(64)), "artifact_set_id": "synthetic"
    });
    let platforms = ["linux", "windows"];
    let ids = |platform: &str| ["perllsp", "perl_dap", "vsix"].map(|r| format!("{platform}-{r}"));
    let evidence = |id: &str, row: Option<&str>, artifacts: &[String]| {
        json!({
            "id": id, "locator": format!("synthetic/{id}"), "sha256": "e".repeat(64),
            "subject": subject, "row_id": row, "artifact_ids": artifacts
        })
    };
    let everything: Vec<String> = platforms.iter().flat_map(|platform| ids(platform)).collect();
    let mut artifacts = Vec::new();
    for (platform, digit) in platforms.into_iter().zip(["c", "d"]) {
        for role in ["perllsp", "perl_dap", "vsix"] {
            artifacts.push(json!({
                "id": format!("{platform}-{role}"), "role": role, "target": platform,
                "path": format!("synthetic/{platform}-{role}"), "subject": subject,
                "sha256": digit.repeat(64), "provenance": "release_shaped"
            }));
        }
    }
    let journeys = [
        ("linux_x64_minimum_supported", "linux", "minimum_supported"),
        ("linux_x64_current_stable", "linux", "current_stable"),
        ("windows_x64_current_stable", "windows", "current_stable"),
    ];
    let rows = journeys.map(|(id, platform, host_role)| {
        let artifacts = ids(platform);
        let cells = CELLS.map(|cell| {
            json!({
                "id": cell, "status": "pass", "proposition": "executed", "reason": null,
                "evidence": [evidence(cell, Some(id), &artifacts)]
            })
        });
        let [server, dap, vsix] = &artifacts;
        json!({
            "id": id, "platform": platform, "architecture": "x64", "host_role": host_role,
            "vscode_version": "1.100.0", "clean_profile_id": id,
            "host_selection": evidence("host", Some(id), &artifacts),
            "configuration_identity": "synthetic", "subject": subject, "cells": cells.to_vec(),
            "fixtures": [{"id": "synthetic", "content_sha256": "f".repeat(64)}],
            "artifacts": {"perllsp": server, "perl_dap": dap, "vsix": vsix}
        })
    });
    let preparation = platforms.map(|platform| {
        json!({
            "target": platform, "status": "pass", "reason": null, "artifact_ids": ids(platform),
            "evidence": [evidence("preparation", None, &ids(platform))]
        })
    });
    let mechanisms = ["#5900", "#5901", "#5902", "#5903"].map(|issue| {
        json!({
            "issue": issue, "status": "pass", "reason": null,
            "evidence": [evidence(issue, None, &everything)]
        })
    });
    let observed = "linux_x64_current_stable";
    let packet = json!({
        "check": "pre-freeze-public-beta-acceptance", "schema_version": SCHEMA,
        "phase": "pre_freeze_product", "subject": subject, "source_version": "0.17.0",
        "target_release": "0.18.0", "artifacts": artifacts, "rows": rows,
        "first_ten_minutes": {
            "status": "pass", "observed_rows": [observed], "reason": null,
            "evidence": [evidence("observation", Some(observed), &ids("linux"))]
        },
        "preparation": preparation, "mechanisms": mechanisms,
        "zero_budget_counts": ZeroBudgetCounts::default(),
        "product_blockers": [], "expected_beta_limitations": [], "friction_findings": [],
        "freeze_recommendation": "ready", "claim_boundary": "synthetic only"
    });
    let requirements = json!({
        "subject": subject, "required_preparation_targets": platforms,
        "rows": journeys.map(|(id, platform, _)| json!({
            "row_id": id, "perllsp": [platform], "perl_dap": [platform], "vsix": [platform]
        }))
    });
    (packet, requirements)
}

#[test]
fn a_ready_installed_bundle_is_consistent_but_still_unproven() -> TestResult {
    let landed = LandedAuthorities { verifier_root: project_root().map_err(text)? };
    let (packet, requirements) = complete_installed_bundle();
    let topology = |targets: &[&str]| -> TestResult<TopologyManifest> {
        let targets: Vec<Value> = targets
            .iter()
            .map(|name| json!({"target": name, "os": name, "architecture": "x86_64"}))
            .collect();
        serde_json::from_value(json!({
            "schema": 1, "release": "0.17.0", "frozen_product_sha": "a".repeat(40),
            "binary_targets": targets, "sources": {}
        }))
        .map_err(text)
    };
    let judge = |packet: &Value, topology: &TopologyManifest| -> TestResult<_> {
        Ok(landed.installed_acceptance(&encode(packet)?, &encode(&requirements)?, topology))
    };
    let shipped = topology(&["linux", "windows"])?;
    let facts = judge(&packet, &shipped)?.map_err(text)?;
    require(facts.subject_sha == "a".repeat(40), "the installed subject was lost")?;
    require(
        facts.failure.is_none() && facts.gap.is_some(),
        "a self-declared ready bundle became executed proof",
    )?;

    expect_refusal(
        judge(&packet, &topology(&["linux", "macos", "windows"])?)?,
        RefusalCode::TopologyMismatch,
        "shipped target without installed coverage",
    )?;
    let mut three_targets = requirements.clone();
    three_targets["required_preparation_targets"] = json!(["linux", "macos", "windows"]);
    for role in ["perllsp", "perl_dap"] {
        // The macOS target is prepared, but only with the other artifacts.
        let mut partial = packet.clone();
        let subject = partial["subject"].clone();
        let mut ids = Vec::new();
        for kept in ["perllsp", "perl_dap", "vsix"].into_iter().filter(|kept| *kept != role) {
            let id = format!("macos-{kept}");
            array(&mut partial, "artifacts")?.push(json!({
                "id": id, "role": kept, "target": "macos", "path": format!("synthetic/{id}"),
                "subject": subject, "sha256": "9".repeat(64), "provenance": "release_shaped"
            }));
            ids.push(id);
        }
        let mut row = partial["preparation"][0].clone();
        row["target"] = json!("macos");
        row["artifact_ids"] = json!(ids);
        row["evidence"][0]["artifact_ids"] = json!(ids);
        array(&mut partial, "preparation")?.push(row);
        for mechanism in array(&mut partial, "mechanisms")? {
            array(&mut mechanism["evidence"][0], "artifact_ids")?
                .extend(ids.iter().map(|id| json!(id)));
        }
        let refusal = expect_refusal(
            landed.installed_acceptance(
                &encode(&partial)?,
                &encode(&three_targets)?,
                &topology(&["linux", "macos", "windows"])?,
            ),
            RefusalCode::TopologyMismatch,
            "shipped target without a server or debugger",
        )?;
        let named = role.replace('_', "-");
        require(refusal.detail.starts_with(&format!("installed {named} covers")), refusal.detail)?;
    }
    let mut other_architecture = shipped.clone();
    for target in &mut other_architecture.binary_targets {
        target.architecture = "aarch64".to_string();
    }
    expect_refusal(
        judge(&packet, &other_architecture)?,
        RefusalCode::TopologyMismatch,
        "Arm build presented as an x64 journey",
    )?;
    let mut mislabelled = shipped.clone();
    for target in &mut mislabelled.binary_targets {
        target.os = "linux".to_string();
    }
    expect_refusal(
        judge(&packet, &mislabelled)?,
        RefusalCode::TopologyMismatch,
        "Linux build presented as the Windows journey",
    )?;
    let mut other_version = packet.clone();
    other_version["source_version"] = json!("9.9.9");
    expect_refusal(
        judge(&other_version, &shipped)?,
        RefusalCode::EvidenceSubjectMismatch,
        "installed run of another version",
    )?;
    let mut blocked = packet.clone();
    blocked["zero_budget_counts"]["unsafe_edit"] = json!(1);
    blocked["freeze_recommendation"] = json!("blocked");
    let facts = judge(&blocked, &shipped)?.map_err(text)?;
    require(facts.failure.is_some(), "a blocked installed bundle was not a failure")?;
    let mut incomplete = packet;
    array(&mut incomplete["rows"][0], "cells")?.pop();
    expect_refusal(
        judge(&incomplete, &shipped)?,
        RefusalCode::EvidenceFailed,
        "missing installed cell",
    )?;
    Ok(())
}

#[test]
fn a_topology_checker_refusal_is_not_a_product_change() -> TestResult {
    let mut world = World::new()?;
    world.prepare(&version_files("0.18.0"))?;
    world.accepted()?;
    let document =
        world.documents.get_mut("prepared-topology.json").ok_or("no prepared topology")?;
    document["sources"]["Cargo.toml"]["sha256"] = json!("0".repeat(64));
    let refusal = expect_refusal(world.emit()?, RefusalCode::TopologyInvalid, "stale inventory")?;
    require(refusal.invalidates().is_empty(), "a stale inventory invalidated the freeze")
}

#[test]
fn packet_mutations_refuse_for_the_intended_reason() -> TestResult {
    let world = World::new()?;
    let packet = world.accepted()?;
    let cases: &[(&str, RefusalCode, Edit)] = &[
        ("omitted PR", RefusalCode::PullRequestOmitted, |packet| {
            array(packet, "observed_pull_requests")?.remove(0);
            Ok(())
        }),
        ("duplicate PR", RefusalCode::PullRequestDuplicate, |packet| {
            let rows = array(packet, "observed_pull_requests")?;
            let mut twin = rows.first().cloned().ok_or("no PR row")?;
            twin["disposition"] = json!("post-0.18");
            rows.insert(1, twin);
            Ok(())
        }),
        ("unobserved PR", RefusalCode::PullRequestUnobserved, |packet| {
            let rows = array(packet, "observed_pull_requests")?;
            let mut extra = rows.last().cloned().ok_or("no PR row")?;
            extra["number"] = json!(99999);
            rows.push(extra);
            Ok(())
        }),
        ("wrong PR head", RefusalCode::PullRequestIdentity, |packet| {
            packet["observed_pull_requests"][1]["head_sha"] = json!("f".repeat(40));
            Ok(())
        }),
        ("wrong PR state", RefusalCode::PullRequestIdentity, |packet| {
            packet["observed_pull_requests"][1]["state"] = json!("closed");
            Ok(())
        }),
        ("wrong PR draft flag", RefusalCode::PullRequestIdentity, |packet| {
            packet["observed_pull_requests"][1]["is_draft"] = json!(false);
            Ok(())
        }),
        ("merged PR kept as candidate", RefusalCode::MergedNotIncluded, |packet| {
            packet["observed_pull_requests"][2]["disposition"] = json!("0.18-candidate");
            Ok(())
        }),
        ("omitted blocker", RefusalCode::BlockerMissing, |packet| {
            array(packet, "blockers")?.remove(0);
            Ok(())
        }),
        ("duplicate blocker", RefusalCode::BlockerDuplicate, |packet| {
            let rows = array(packet, "blockers")?;
            let twin = rows.first().cloned().ok_or("no blocker")?;
            rows.insert(0, twin);
            Ok(())
        }),
        ("extra historical blocker", RefusalCode::BlockerExtra, |packet| {
            let rows = array(packet, "blockers")?;
            let mut extra = rows.last().cloned().ok_or("no blocker")?;
            extra["blocker_id"] = json!("zzz-historical");
            rows.push(extra);
            Ok(())
        }),
        ("bounded shown as resolved", RefusalCode::BlockerStatusMismatch, |packet| {
            packet["blockers"][1]["status"] = json!("resolved");
            Ok(())
        }),
        ("dropped limitation", RefusalCode::PacketMismatch, |packet| {
            array(packet, "known_limitations")?.clear();
            Ok(())
        }),
        ("strengthened claim", RefusalCode::PacketMismatch, |packet| {
            packet["product_claims"][1]["strength"] = json!("full");
            Ok(())
        }),
        ("stale topology digest", RefusalCode::TopologyMismatch, |packet| {
            packet["topology"]["digest"] = json!(format!("sha256:{}", "0".repeat(64)));
            Ok(())
        }),
        ("cross-candidate installed", RefusalCode::EvidenceSubjectMismatch, |packet| {
            packet["installed_acceptance"]["subject_sha"] = json!("e".repeat(40));
            Ok(())
        }),
        ("cross-candidate integrity", RefusalCode::EvidenceSubjectMismatch, |packet| {
            packet["release_integrity"]["subject_sha"] = json!("e".repeat(40));
            Ok(())
        }),
        ("cross-candidate lineage", RefusalCode::EvidenceSubjectMismatch, |packet| {
            packet["lineage"]["subject_sha"] = json!("e".repeat(40));
            Ok(())
        }),
    ];
    for (case, code, edit) in cases {
        let mut value: Value = serde_json::from_str(&packet).map_err(text)?;
        mutate(&mut value, case, *edit)?;
        let mutated = format!("{}\n", serde_json::to_string_pretty(&value).map_err(text)?);
        expect_refusal(world.verify(&mutated)?, *code, case)?;
    }

    let reflowed: ReleaseScopeV2 = serde_json::from_str(&packet).map_err(text)?;
    let reflowed = serde_json::to_string(&reflowed).map_err(text)?;
    expect_refusal(world.verify(&reflowed)?, RefusalCode::NonCanonicalBytes, "reflowed bytes")?;
    let v1 = r#"{"schema": 1, "release": "0.18.0", "phase": "admission-frozen"}"#;
    expect_refusal(world.verify(v1)?, RefusalCode::AuthorityV1, "v1 admission receipt")?;
    Ok(())
}

#[test]
fn evidence_mutations_refuse_for_the_intended_reason() -> TestResult {
    let mut world = World::new()?;
    world.accepted()?;
    let cases: &[(&str, &str, RefusalCode, Edit)] = &[
        ("duplicate observation", "observation.json", RefusalCode::PullRequestDuplicate, |doc| {
            let rows = array(doc, "pull_requests")?;
            let twin = rows.first().cloned().ok_or("no row")?;
            rows.push(twin);
            doc["observed_count"] = json!(4);
            Ok(())
        }),
        ("truncated observation", "observation.json", RefusalCode::PullRequestOmitted, |doc| {
            array(doc, "pull_requests")?.pop();
            Ok(())
        }),
        ("other observation", "observation.json", RefusalCode::EvidenceSubjectMismatch, |doc| {
            doc["observation_sha"] = json!("e".repeat(40));
            Ok(())
        }),
        ("merged as candidate", "observation.json", RefusalCode::MergedNotIncluded, |doc| {
            doc["pull_requests"][0]["disposition"] = json!("0.18-candidate");
            Ok(())
        }),
        ("open as included", "observation.json", RefusalCode::PullRequestDisposition, |doc| {
            doc["pull_requests"][2]["disposition"] = json!("already-included");
            Ok(())
        }),
        ("closed as candidate", "observation.json", RefusalCode::PullRequestDisposition, |doc| {
            doc["pull_requests"][1]["disposition"] = json!("0.18-candidate");
            Ok(())
        }),
        ("merged without landing", "observation.json", RefusalCode::PullRequestIdentity, |doc| {
            doc["pull_requests"][0]["landed_sha"] = Value::Null;
            Ok(())
        }),
        ("open intake", "denominator.json", RefusalCode::IntakeOpen, |doc| {
            doc["feature_intake_closed"] = json!(false);
            Ok(())
        }),
        ("uncovered blocker", "denominator.json", RefusalCode::BlockerMissing, |doc| {
            array(doc, "blockers")?.push(json!({"blocker_id": "new", "controller_issue": 80003}));
            Ok(())
        }),
        ("obsolete packet", "denominator.json", RefusalCode::BlockerExtra, |doc| {
            array(doc, "blockers")?.pop();
            Ok(())
        }),
        (
            "denominator for another freeze",
            "denominator.json",
            RefusalCode::EvidenceSubjectMismatch,
            |doc| {
                doc["frozen_product_sha"] = json!("e".repeat(40));
                Ok(())
            },
        ),
        (
            "observation of another repository",
            "observation.json",
            RefusalCode::MalformedInput,
            |doc| {
                doc["repository"] = json!("EffortlessMetrics/perl-lsp");
                Ok(())
            },
        ),
        (
            "closeout for another release",
            "critic.json",
            RefusalCode::EvidenceSubjectMismatch,
            |doc| {
                doc["release"] = json!("0.17.0");
                Ok(())
            },
        ),
        ("other controller", "denominator.json", RefusalCode::EvidenceSubjectMismatch, |doc| {
            doc["blockers"][0]["controller_issue"] = json!(1);
            Ok(())
        }),
        ("unproven blocker", "critic.json", RefusalCode::BlockerNotTerminal, |doc| {
            doc["status"] = json!("not_proven");
            doc["proof"]["observations"][0]["status"] = json!("timed_out");
            doc["proof"]["passed"] = json!([]);
            doc["proof"]["not_proven"] = json!(["behavior"]);
            Ok(())
        }),
        ("failed blocker", "critic.json", RefusalCode::BlockerNotTerminal, |doc| {
            doc["status"] = json!("blocked");
            doc["proof"]["observations"][0]["status"] = json!("failed");
            doc["proof"]["passed"] = json!([]);
            Ok(())
        }),
        ("unproven shown resolved", "critic.json", RefusalCode::BlockerInvalid, |doc| {
            doc["proof"]["observations"][0]["status"] = json!("skipped");
            doc["proof"]["passed"] = json!([]);
            doc["proof"]["not_proven"] = json!(["behavior"]);
            Ok(())
        }),
        ("unstated limitation", "text-sync.json", RefusalCode::LimitationWithoutNarrowing, |doc| {
            doc["claim_effect"]["limitations"] = json!(["Another limitation."]);
            Ok(())
        }),
        ("cross-topology installed", "installed.json", RefusalCode::TopologyMismatch, |doc| {
            doc["topology_digest"] = json!(format!("sha256:{}", "0".repeat(64)));
            Ok(())
        }),
        ("other installed", "installed.json", RefusalCode::EvidenceSubjectMismatch, |doc| {
            doc["subject_sha"] = json!("e".repeat(40));
            Ok(())
        }),
        ("other integrity", "integrity.json", RefusalCode::EvidenceSubjectMismatch, |doc| {
            doc["subject_sha"] = json!("e".repeat(40));
            Ok(())
        }),
        ("failed integrity", "integrity.json", RefusalCode::EvidenceFailed, |doc| {
            doc["status"] = json!("failed");
            Ok(())
        }),
        ("prepared topology", "topology.json", RefusalCode::TopologyMismatch, |doc| {
            doc["prepared_swarm_sha"] = json!("e".repeat(40));
            Ok(())
        }),
        ("stale lineage", "lineage.json", RefusalCode::NotProven, |doc| {
            doc["population_digest"] = json!("0".repeat(64));
            Ok(())
        }),
    ];
    for (case, document, code, edit) in cases {
        let Some(value) = world.documents.get_mut(*document) else {
            return Err(format!("{case}: no document {document}"));
        };
        let before = mutate(value, case, *edit)?;
        expect_refusal(world.emit()?, *code, case)?;
        world.documents.insert((*document).into(), before);
    }
    world.accepted()?;
    Ok(())
}

#[test]
fn input_mutations_refuse_for_the_intended_reason() -> TestResult {
    let mut world = World::new()?;
    world.accepted()?;
    let cases: &[(&str, RefusalCode, Edit)] = &[
        ("altered bytes", RefusalCode::EvidenceBytesMismatch, |inputs| {
            inputs["topology"]["evidence"]["digest"] = json!(sha256_digest(b"other"));
            Ok(())
        }),
        ("absent bytes", RefusalCode::EvidenceMissing, |inputs| {
            inputs["release_integrity"]["path"] = json!("absent.json");
            inputs["release_integrity"]["evidence"]["digest"] = json!(sha256_digest(b""));
            Ok(())
        }),
        ("receipt for another commit", RefusalCode::EvidenceSubjectMismatch, |inputs| {
            inputs["installed_acceptance"]["packet"]["evidence"]["ref"] = json!(format!(
                "repo:EffortlessMetrics/perl-lsp-swarm:receipts/installed.json@{}",
                "e".repeat(40)
            ));
            Ok(())
        }),
        ("lineage from the wrong repository", RefusalCode::EvidenceSubjectMismatch, |inputs| {
            let reference = inputs["lineage"]["evidence"]["ref"]
                .as_str()
                .ok_or("no lineage ref")?
                .replace("/perl-lsp:", "/perl-lsp-swarm:");
            inputs["lineage"]["evidence"]["ref"] = json!(reference);
            Ok(())
        }),
        ("one ref with two digests", RefusalCode::EvidenceContradiction, |inputs| {
            inputs["known_limitations"][0]["proof"]["evidence"]["ref"] =
                inputs["product_claims"][0]["proof"]["evidence"]["ref"].clone();
            inputs["known_limitations"][0]["proof"]["path"] = json!("critic.json");
            Ok(())
        }),
        ("uncommitted blob", RefusalCode::NotProven, |inputs| {
            inputs["topology"]["evidence"]["kind"] = json!("repository_blob");
            Ok(())
        }),
        ("narrowed claim kept full", RefusalCode::LimitationWithoutNarrowing, |inputs| {
            inputs["product_claims"][1]["strength"] = json!("full");
            Ok(())
        }),
        ("narrowed claim omitted", RefusalCode::LimitationWithoutNarrowing, |inputs| {
            array(inputs, "product_claims")?.pop();
            Ok(())
        }),
        ("full claim nobody proved", RefusalCode::ClaimUnsupported, |inputs| {
            inputs["product_claims"][0]["id"] = json!("invented");
            Ok(())
        }),
        ("unknown anchor", RefusalCode::SubjectUnreachable, |inputs| {
            inputs["swarm"]["main_anchor_sha"] = json!("e".repeat(40));
            Ok(())
        }),
        ("observation beyond its anchor", RefusalCode::SubjectUnreachable, |inputs| {
            inputs["swarm"]["main_anchor_sha"] = inputs["frozen_product_sha"].clone();
            Ok(())
        }),
    ];
    for (case, code, edit) in cases {
        let before = mutate(&mut world.inputs, case, *edit)?;
        expect_refusal(world.emit()?, *code, case)?;
        world.inputs = before;
    }
    world.accepted()?;
    Ok(())
}

#[test]
fn unproven_leaves_never_become_a_pass() -> TestResult {
    let mut world = World::new()?;
    let packet = world.accepted()?;
    for status in
        ["not_proven", "stale", "skipped", "cancelled", "timed_out", "malformed", "missing", ""]
    {
        for document in ["installed.json", "integrity.json"] {
            let before = world.documents.get(document).cloned().ok_or("no document")?;
            let mut changed = before.clone();
            changed["status"] = json!(status);
            world.documents.insert(document.into(), changed);
            let case = format!("{document} is {status:?}");
            expect_refusal(world.emit()?, RefusalCode::NotProven, &case)?;
            world.documents.insert(document.into(), before);
        }
    }
    world.verify(&packet)?.map_err(text)?;
    Ok(())
}

#[test]
fn work_merged_after_the_frozen_commit_is_recorded_but_not_included() -> TestResult {
    let mut world = World::new()?;
    let observed = json!(world.observed);
    let row = &mut world.documents.get_mut("observation.json").ok_or("no observation")?["pull_requests"]
        [0];
    require(row["landed_sha"] != observed, "premise: the control landed before the freeze")?;
    row["landed_sha"] = observed;
    let case = "landed after freeze";
    expect_refusal(world.emit()?, RefusalCode::MergedNotIncluded, case)?;
    let row = &mut world.documents.get_mut("observation.json").ok_or("no observation")?["pull_requests"]
        [0];
    row["disposition"] = json!("post-0.18");
    world.accepted()?;
    Ok(())
}

#[test]
fn rewritten_history_proves_nothing() -> TestResult {
    let mut world = World::new()?;
    world.git(&["checkout", "--quiet", "--detach", &world.base])?;
    let sibling = world.commit(&version_files("0.18.0"), "chore: sibling")?;
    world.select_prepared(&sibling)?;
    expect_refusal(world.emit()?, RefusalCode::SubjectUnreachable, "sibling preparation")?;
    world.git(&["replace", "--graft", &sibling, &world.frozen])?;
    let grafted = is_ancestor(&world.repository(), &world.frozen, &sibling);
    require(is_ancestor_verdict(&grafted) == Some(true), "premise: the graft fakes the ancestry")?;
    expect_refusal(world.emit()?, RefusalCode::NotProven, "grafted preparation")?;

    // A legacy graft file rewrites the same ancestry without any ref.
    world.git(&["replace", "--delete", &sibling])?;
    let grafts = world.repository().join(".git/info/grafts");
    fs::create_dir_all(grafts.parent().ok_or("no info directory")?).map_err(text)?;
    fs::write(&grafts, format!("{sibling} {}\n", world.frozen)).map_err(text)?;
    let refusal = expect_refusal(world.emit()?, RefusalCode::NotProven, "graft file")?;
    require(refusal.detail.contains("replace refs or grafts"), refusal.detail)
}

#[test]
fn unresolved_lineage_decisions_refuse() -> TestResult {
    let mut world = World::new()?;
    world.git(&["checkout", "--quiet", "--detach", &world.base])?;
    let target = world.commit(&[("src/hotfix.rs", "// fix\n".into())], "fix: public only")?;
    let ledger = world.ledger(&world.frozen, &target)?;
    require(
        ledger["entries"].as_array().is_some_and(|rows| rows.len() == 1),
        "premise: one public-only commit needs a decision",
    )?;
    world.documents.insert("lineage.json".into(), ledger);
    world.inputs["publication"]["target_sha"] = json!(target);
    expect_refusal(world.emit()?, RefusalCode::EvidenceFailed, "undecided public commit")?;

    // Moving the boundary past the commit must not make the decision disappear.
    let output = world.directory.path().join("hidden.json");
    scaffold(ScaffoldConfig {
        source: world.frozen.clone(),
        boundary: target.clone(),
        target: target.clone(),
        ledger: output.clone(),
        working_directory: Some(world.repository()),
    })
    .map_err(text)?;
    let ledger: Value = serde_json::from_slice(&fs::read(output).map_err(text)?).map_err(text)?;
    require(
        ledger["entries"].as_array().is_some_and(Vec::is_empty),
        "premise: the moved boundary hides the commit from the ledger",
    )?;
    world.documents.insert("lineage.json".into(), ledger);
    world.inputs["publication"]["boundary_sha"] = json!(target);
    expect_refusal(world.emit()?, RefusalCode::SubjectUnreachable, "hidden public commit")?;
    Ok(())
}

#[test]
fn preparation_cannot_carry_a_product_change() -> TestResult {
    type Prepare = fn(&mut Vec<(&'static str, String)>);
    let cases: &[(&str, Prepare)] = &[
        ("source edit after an unadmitted note", |files| {
            files.push(("README.md", "0.18.0\n".into()));
            files.push(("src/lib.rs", "pub fn changed() {}\n".into()));
        }),
        ("source edit", |files| files.push(("src/lib.rs", "pub fn changed() {}\n".into()))),
        ("new file", |files| files.push(("src/extra.rs", String::new()))),
        ("dependency hidden in a version file", |files| {
            for (path, contents) in files {
                if *path == "fixture/Cargo.toml" {
                    contents.push_str("\n[dependencies]\nhidden = '1'\n");
                }
            }
        }),
        ("setting hidden in the extension manifest", |files| {
            for (path, contents) in files {
                if *path == "vscode-extension/package.json" {
                    *contents = contents.replace('}', ", \"main\": \"./other.js\"}");
                }
            }
        }),
    ];
    for (case, edit) in cases {
        let mut world = World::new()?;
        let mut files = version_files("0.18.0");
        edit(&mut files);
        world.prepare(&files)?;
        let refusal = expect_refusal(world.emit()?, RefusalCode::PreparationProductChange, case)?;
        require(
            refusal.invalidates() == PRODUCT_INVALIDATIONS,
            format!("{case}: a product change must invalidate the freeze itself"),
        )?;
    }
    Ok(())
}

#[test]
fn unadmitted_metadata_refuses_without_condemning_the_freeze() -> TestResult {
    for path in [
        "README.md",
        "vscode-extension/package-lock.json",
        "other/Cargo.toml",
        "book/src/installation.md",
        "crates/perl-lsp-rs/src/NOTES.md",
    ] {
        let mut world = World::new()?;
        let mut files = version_files("0.18.0");
        files.push((path, "version = '0.18.0'\n".into()));
        world.prepare(&files)?;
        let refusal =
            expect_refusal(world.emit()?, RefusalCode::PreparationOutsideAllowlist, path)?;
        require(refusal.invalidates().is_empty(), format!("{path} invalidated the freeze"))?;
    }
    Ok(())
}

#[test]
fn a_submodule_pointer_cannot_be_hidden_by_worktree_configuration() -> TestResult {
    let mut world = World::new()?;
    world.git(&["checkout", "--quiet", "--detach", &world.frozen])?;
    let pointer = |sha: &str| format!("160000,{sha},vendored");
    world.git(&["update-index", "--add", "--cacheinfo", &pointer(&world.base)])?;
    world.git(&["commit", "--quiet", "--message", "feat: vendored"])?;
    world.frozen = world.git(&["rev-parse", "HEAD"])?;
    world.observed = world.frozen.clone();
    world.describe()?;
    world.accepted()?;
    for (path, contents) in version_files("0.18.0") {
        fs::write(world.repository().join(path), contents).map_err(text)?;
        world.git(&["add", path])?;
    }
    world.git(&["update-index", "--cacheinfo", &pointer(&world.frozen)])?;
    world.git(&["commit", "--quiet", "--message", "chore: prepare"])?;
    let prepared = world.git(&["rev-parse", "HEAD"])?;
    world.select_prepared(&prepared)?;
    fs::write(
        world.repository().join(".gitmodules"),
        "[submodule \"vendored\"]\n\tpath = vendored\n\turl = ./x\n\tignore = all\n",
    )
    .map_err(text)?;
    expect_refusal(world.emit()?, RefusalCode::PreparationOutsideAllowlist, "hidden pointer")?;
    Ok(())
}

#[test]
fn preparation_must_target_this_release() -> TestResult {
    let mut world = World::new()?;
    world.prepare(&version_files("9.9.9"))?;
    let prepared = world.inputs["prepared_swarm_sha"].as_str().unwrap_or_default().to_string();
    let topology = world.topology("9.9.9", &world.frozen, Some(&prepared))?;
    world.documents.insert("prepared-topology.json".into(), topology);
    expect_refusal(world.emit()?, RefusalCode::TopologyMismatch, "another release version")?;

    // The source is right and only the manifest is wrong: no product change to report.
    let mut world = World::new()?;
    let prepared = world.prepare(&version_files("0.18.0"))?;
    let topology = world.topology("0.18.0-rc.1", &world.frozen, Some(&prepared))?;
    world.documents.insert("prepared-topology.json".into(), topology);
    expect_refusal(world.emit()?, RefusalCode::TopologyMismatch, "manifest names a candidate")?;
    Ok(())
}

#[test]
fn preparation_cannot_change_a_version_file_mode() -> TestResult {
    let mut world = World::new()?;
    let prepared = world.prepare(&version_files("0.18.0"))?;
    world.accepted()?;
    world.git(&["update-index", "--chmod=+x", "Cargo.lock"])?;
    world.git(&["commit", "--quiet", "--message", "chore: mode"])?;
    let executable = world.git(&["rev-parse", "HEAD"])?;
    require(executable != prepared, "premise: the mode change is its own commit")?;
    world.select_prepared(&executable)?;
    expect_refusal(world.emit()?, RefusalCode::PreparationOutsideAllowlist, "mode change")?;
    Ok(())
}

#[test]
fn preparation_subject_must_be_a_distinct_descendant() -> TestResult {
    let mut world = World::new()?;
    let frozen = world.frozen.clone();
    world.select_prepared(&frozen)?;
    expect_refusal(world.emit()?, RefusalCode::PreparedEqualsFrozen, "same-SHA preparation")?;

    world.git(&["checkout", "--quiet", "--detach", &world.base])?;
    let sibling = world.commit(&version_files("0.18.0"), "chore: sibling")?;
    world.select_prepared(&sibling)?;
    expect_refusal(world.emit()?, RefusalCode::SubjectUnreachable, "sibling preparation")?;
    Ok(())
}

#[test]
fn declared_subjects_must_be_exact_contained_commits() -> TestResult {
    let mut world = World::new()?;
    world.accepted()?;
    let control = world.inputs.clone();
    world.git(&["tag", "--annotate", "--message", "tag", "anchor", &world.observed])?;
    let tag = world.git(&["rev-parse", "anchor"])?;
    require(tag != world.observed, "premise: an annotated tag is its own object")?;
    world.inputs["swarm"]["main_anchor_sha"] = json!(tag);
    expect_refusal(world.emit()?, RefusalCode::SubjectUnreachable, "tag as a commit")?;

    // An older observation could not have seen work that is in the freeze.
    world.inputs = control;
    let early = json!(world.base);
    world.inputs["observation_sha"] = early.clone();
    world.inputs["pull_request_observation"] =
        world.receipt("observation.json", SWARM_REPOSITORY, &world.base);
    world.documents.get_mut("observation.json").ok_or("no observation")?["observation_sha"] = early;
    expect_refusal(world.emit()?, RefusalCode::SubjectUnreachable, "observed before freeze")?;

    let mut world = World::new()?;
    world.prepare(&version_files("0.18.0"))?;
    world.accepted()?;
    world.inputs["swarm"]["preparation_anchor_sha"] = json!(world.observed);
    expect_refusal(world.emit()?, RefusalCode::SubjectUnreachable, "unanchored preparation")?;
    Ok(())
}

#[test]
fn a_closeout_from_another_commit_does_not_close_the_blocker() -> TestResult {
    let mut world = World::new()?;
    world.documents.insert("critic.json".into(), closeout("critic", 80001, &world.base, false));
    expect_refusal(world.emit()?, RefusalCode::EvidenceSubjectMismatch, "older closeout")?;
    Ok(())
}

#[test]
fn a_refused_command_leaves_no_receipt() -> TestResult {
    let mut world = World::new()?;
    let packet = world.accepted()?;
    let directory = world.directory.path().to_path_buf();
    let (inputs, output) = (directory.join("inputs.json"), directory.join("receipt.json"));
    let Err(refusal) = super::emit(&inputs, &output) else {
        return Err("the landed authorities authorized a synthetic freeze".into());
    };
    require(text(&refusal).contains("release-scope-v2 refused: ["), text(&refusal))?;
    require(!output.exists(), "a refused emit wrote a receipt")?;
    fs::write(&output, packet).map_err(text)?;
    require(super::verify(&output, &inputs).is_err(), "verify skipped the landed authorities")?;

    // The landed checker ran and refused. This fixture has no schema for it to judge by.
    world.prepare(&version_files("0.18.0"))?;
    let frozen: TopologyManifest =
        serde_json::from_value(world.documents["topology.json"].clone()).map_err(text)?;
    let prepared_document = world.documents["prepared-topology.json"].clone();
    let prepared: TopologyManifest =
        serde_json::from_value(prepared_document.clone()).map_err(text)?;
    let prepared_sha = prepared.prepared_swarm_sha.clone().unwrap_or_default();
    let store = world.repository();
    let frozen_checkout = Checkout::materialize(&store, &world.frozen).map_err(text)?;
    let prepared_checkout = Checkout::materialize(&store, &prepared_sha).map_err(text)?;
    let refusal = expect_refusal(
        LandedAuthorities { verifier_root: project_root().map_err(text)? }.prepared_topology(
            &TopologySubject {
                checkout: &frozen_checkout,
                sha: &world.frozen,
                bytes: &encode(&world.documents["topology.json"])?,
                manifest: &frozen,
            },
            &TopologySubject {
                checkout: &prepared_checkout,
                sha: &prepared_sha,
                bytes: &encode(&prepared_document)?,
                manifest: &prepared,
            },
            None,
        ),
        RefusalCode::TopologyInvalid,
        "landed prepared checker",
    )?;
    require(refusal.detail.contains("release-topology: NOT_PROVEN"), refusal.detail)
}

#[test]
fn prepared_phase_does_not_inherit_preliminary_lineage() -> TestResult {
    let mut world = World::new()?;
    let preliminary = (world.documents["lineage.json"].clone(), world.inputs["lineage"].clone());
    world.prepare(&version_files("0.18.0"))?;
    world.accepted()?;
    world.documents.insert("lineage.json".into(), preliminary.0);
    world.inputs["lineage"] = preliminary.1;
    expect_refusal(world.emit()?, RefusalCode::EvidenceSubjectMismatch, "preliminary lineage")?;
    Ok(())
}

#[test]
fn subject_movement_invalidates_only_its_own_downstream() -> TestResult {
    // A new, equally valid preparation leaves the freeze standing.
    let mut world = World::new()?;
    let unprepared = world.accepted()?;
    world.prepare(&version_files("0.18.0"))?;
    let refusal = expect_refusal(
        world.verify(&unprepared)?,
        RefusalCode::StalePreparedSubject,
        "preparation moved",
    )?;
    let prepared = world.accepted()?;
    let mut older = World::new()?;
    older.directory = world.directory;
    older.base = world.base;
    older.frozen = world.frozen;
    older.observed = world.observed;
    older.describe()?;
    let newer = expect_refusal(
        older.verify(&prepared)?,
        RefusalCode::PacketMismatch,
        "inputs older than the packet",
    )?;
    require(newer.invalidates().is_empty(), "stale inputs condemned a newer preparation")?;
    require(
        refusal.invalidates() == RELEASE_METADATA_INVALIDATIONS
            && !refusal.invalidates().contains(&InvalidatedStage::Freeze),
        "metadata movement must not invalidate the freeze",
    )?;

    // Going back to an earlier preparation proves nothing about the later packet.
    let mut world = World::new()?;
    world.prepare(&version_files("0.18.0"))?;
    let earlier = world.inputs["prepared_swarm_sha"].as_str().unwrap_or_default().to_string();
    world.git(&["checkout", "--quiet", "--detach", &earlier])?;
    world.git(&["commit", "--quiet", "--allow-empty", "--message", "chore: prepare again"])?;
    let later = world.git(&["rev-parse", "HEAD"])?;
    world.select_prepared(&later)?;
    let newest = world.accepted()?;
    world.select_prepared(&earlier)?;
    let refusal =
        expect_refusal(world.verify(&newest)?, RefusalCode::PacketMismatch, "older preparation")?;
    require(refusal.invalidates().is_empty(), "older inputs condemned a later preparation")?;

    // A new frozen product invalidates everything, even when it is itself valid.
    let mut moved = World::new()?;
    let stale = moved.accepted()?;
    let before = (moved.frozen.clone(), moved.observed.clone());
    moved.git(&["checkout", "--quiet", "main"])?;
    let product = moved.commit(&[("src/lib.rs", "pub fn fixed() {}\n".into())], "fix: product")?;
    (moved.frozen, moved.observed) = (product.clone(), product);
    moved.describe()?;
    let current = moved.accepted()?;
    let refusal =
        expect_refusal(moved.verify(&stale)?, RefusalCode::StaleFrozenSubject, "product moved")?;
    require(refusal.invalidates() == PRODUCT_INVALIDATIONS, "product movement kept the freeze")?;
    require(
        refusal.to_string().contains("(invalidates: freeze, preparation,"),
        format!("the operator is not told what to redo: {refusal}"),
    )?;

    // The reverse direction, older inputs against the newer packet, condemns nothing.
    (moved.frozen, moved.observed) = before;
    moved.describe()?;
    let refusal =
        expect_refusal(moved.verify(&current)?, RefusalCode::PacketMismatch, "older inputs")?;
    require(refusal.invalidates().is_empty(), "older inputs condemned a newer freeze")
}

#[test]
fn version_paths_match_the_landed_topology_generator() -> TestResult {
    let output = python()
        .arg("-c")
        .arg(
            "import sys; sys.path.insert(0, sys.argv[1]); import generate_release_topology as t; \
             print('\\n'.join(sorted(t.VERSION_DERIVED_SOURCE_PATHS)))",
        )
        .arg(project_root().map_err(text)?.join("scripts"))
        .output()
        .map_err(text)?;
    let listed = String::from_utf8_lossy(&output.stdout).into_owned();
    require(
        listed.lines().collect::<Vec<_>>() == VERSION_DERIVED_PATHS,
        format!("version-bearing paths drifted: {listed}"),
    )
}
