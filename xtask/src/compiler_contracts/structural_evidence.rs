//! Admission of independent flat/body HIR expectations under the validated proof policy.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::{ClaimStage, EvidenceRole, ProofPolicyIndex};

pub const POSTFIX_CONCEPT: &str = "control.postfix_modifier";
pub const PACKAGE_PATH: &str = "contracts/compiler/postfix_hir_package.v1.toml";
const PROOF: &str = "crates/perl-parser-core/tests/hir_statement_modifier_proof.rs";
const MODEL: &str = "crates/perl-parser-core/src/hir/model.rs";
const MANIFEST: &str = ".ci/parser-integration-targets.json";
const LOCK: &str = ".ci/parser-integration-targets.lock.json";
const RUNNER: &str = "scripts/ci/run_parser_integration.py";
const OBSERVATION_DIR: &str = "contracts/compiler/evidence/parser.hir.postfix_modifiers";
const GOLD_COMMIT: &str = "3bae6a7276a60576bb87a5342b1124b9cb0b440f";
// Reviewed independent expectations at GOLD_COMMIT. Replacing them is a gold-authority decision.
const GOLD_SHA: &str = "8708d564ba2600fb2c272742fd0437e4abc38dd5a13b9d66f969e1b0743bbae3";
const TESTS: [&str; 4] = [
    "postfix_modifiers_preserve_exact_flat_hir_condition_and_label",
    "postfix_modifiers_preserve_exact_body_hir_topology_and_sources",
    "prefix_control_flow_does_not_mint_postfix_modifier_proof",
    "typed_recovery_admission_rejects_malformed_and_chained_modifiers",
];

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct StructuralClaim {
    pub representation: String,
    pub stage: ClaimStage,
    pub class: String,
    pub role: EvidenceRole,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Execution {
    subject: String,
    run_id: u64,
    job_id: u64,
    artifact_id: u64,
    archive_sha256: String,
    job_conclusion: String,
    instrument_conclusion: String,
    receipt_sha256: String,
    target_log_sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StructuralPackage {
    schema: String,
    pub package_id: String,
    concept: String,
    owner: String,
    producer: String,
    independent_gold: String,
    proof_sha256: String,
    fixture_sha256: String,
    spellings: Vec<String>,
    controls: Vec<String>,
    body_model_version: u32,
    model_sha256: String,
    manifest_sha256: String,
    lock_sha256: String,
    invocation_sha256: String,
    instrument_sha256: String,
    policy_sha256: String,
    pub claims: Vec<StructuralClaim>,
    execution: Option<Execution>,
}

#[derive(Debug, Serialize)]
pub struct StructuralCell {
    pub id: &'static str,
    pub stage: ClaimStage,
    pub disposition: &'static str,
}

#[derive(Debug, Serialize)]
pub struct StructuralAdmission {
    pub package: StructuralPackage,
    pub cells: Vec<StructuralCell>,
    proof_source: &'static str,
    manifest_schema: u32,
    manifest_row: &'static str,
    claim_ceiling: &'static str,
    execution_counts: Option<ExecutionCounts>,
    reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct ExecutionCounts {
    planned_rows: usize,
    executed_rows: usize,
    passed_rows: usize,
    failed_rows: usize,
    passed_libtests: usize,
}

fn check_digest(bytes: &[u8], expected: &str, label: &str) -> Result<()> {
    ensure!(crate::stack_increment::sha256_hex(bytes) == expected, "stale {label} digest");
    Ok(())
}

impl StructuralAdmission {
    /// The execution authority is the separately reviewed #6107 observation
    /// retained on the protected branch. A candidate cannot supply its own witness.
    pub fn load(
        root: &Path,
        policy: &ProofPolicyIndex,
        policy_bytes: &[u8],
        ledger_bytes: &[u8],
        stages: (&str, &str),
    ) -> Result<Self> {
        let mut package: StructuralPackage =
            toml::from_str(&fs::read_to_string(root.join(PACKAGE_PATH))?)
                .context("read typed structural evidence package")?;
        package.claims.sort_by_key(|claim| claim.stage);
        package.check_structure()?;
        let mut current = package.check_currentness(root, policy, policy_bytes, stages);
        let execution_counts = match &package.execution {
            Some(execution) => {
                ensure!(
                    policy_bytes
                        == fs::read(
                            root.join("contracts/compiler/perl_compiler_proof_policy.v1.toml")
                        )?
                        && ledger_bytes
                            == fs::read(
                                root.join("contracts/compiler/perl_compiler_concepts.v1.toml")
                            )?,
                    "executed package requires the canonical policy and concept ledger"
                );
                let rows = execution.verify(root, &package)?;
                current = current.and_then(|()| execution.check_subject_currentness(root));
                Some(ExecutionCounts {
                    planned_rows: rows,
                    executed_rows: rows,
                    passed_rows: rows,
                    failed_rows: 0,
                    passed_libtests: TESTS.len(),
                })
            }
            None => None,
        };
        let (disposition, reason) = match current {
            Err(error) => ("STALE", Some(format!("{error:#}"))),
            Ok(()) if execution_counts.is_some() => ("satisfied", None),
            Ok(()) => ("NOT_PROVEN", Some("Missing retained same-subject execution".into())),
        };
        let cells = package
            .claims
            .iter()
            .map(|claim| StructuralCell {
                id: if claim.stage == ClaimStage::FlatHir {
                    "control.postfix_modifier.flat_hir.statement_modifier_shell"
                } else {
                    "control.postfix_modifier.body_hir.postfix_condition"
                },
                stage: claim.stage,
                disposition,
            })
            .collect();
        Ok(Self {
            package,
            cells,
            proof_source: PROOF,
            manifest_schema: 2,
            manifest_row: "parser.hir.postfix_modifiers",
            execution_counts,
            reason,
            claim_ceiling: "Flat structural shell and body HIR relationship only.",
        })
    }
}

impl StructuralPackage {
    fn check_structure(&self) -> Result<()> {
        ensure!(
            self.schema == "compiler.structural_evidence.v1"
                && self.package_id == "control.postfix_modifier.hir.v1"
                && self.concept == POSTFIX_CONCEPT
                && self.owner == "#13229"
                && self.producer == "perl_parser_core::hir::lower_ast",
            "wrong structural package identity"
        );
        ensure!(
            self.independent_gold == GOLD_COMMIT && self.proof_sha256 == GOLD_SHA,
            "postfix proof must retain reviewed independently authored expectations"
        );
        ensure!(
            self.spellings == ["if", "unless", "while", "until", "for", "foreach"]
                && self.controls
                    == [
                        "prefix_if",
                        "prefix_unless",
                        "prefix_while",
                        "prefix_until",
                        "prefix_for",
                        "prefix_foreach",
                        "missing_condition",
                        "chained_modifiers"
                    ],
            "postfix spelling or negative-control denominator changed"
        );
        for sha in [
            &self.fixture_sha256,
            &self.model_sha256,
            &self.manifest_sha256,
            &self.lock_sha256,
            &self.instrument_sha256,
            &self.policy_sha256,
            &self.invocation_sha256,
        ] {
            ensure!(
                sha.len() == 64
                    && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "malformed package SHA-256"
            );
        }
        let stages: BTreeSet<_> = self.claims.iter().map(|claim| claim.stage).collect();
        ensure!(
            self.claims.len() == 2
                && stages == BTreeSet::from([ClaimStage::FlatHir, ClaimStage::BodyHir]),
            "package requires separate flat/body claims"
        );
        for claim in &self.claims {
            ensure!(
                matches!(
                    (claim.stage, claim.representation.as_str()),
                    (ClaimStage::FlatHir, "StatementModifierShell")
                        | (ClaimStage::BodyHir, "PostfixCondition")
                ) && claim.class == "positive_gold"
                    && claim.role == EvidenceRole::IndependentStructuralExpectation,
                "wrong postfix representation, claim class or authority"
            );
        }
        Ok(())
    }
    fn check_gold(&self, source: &str) -> Result<()> {
        check_digest(source.as_bytes(), &self.proof_sha256, PROOF)?;
        let fixture = source
            .find("const CASES:")
            .and_then(|start| {
                let rest = &source[start..];
                rest.find("\n];\n").map(|end| &rest[..end + 4])
            })
            .context("missing reviewed postfix fixture table")?;
        check_digest(fixture.as_bytes(), &self.fixture_sha256, "postfix fixture table")?;
        Ok(())
    }

    fn check_currentness(
        &self,
        root: &Path,
        policy: &ProofPolicyIndex,
        policy_bytes: &[u8],
        (flat_hir, body_hir): (&str, &str),
    ) -> Result<()> {
        ensure!(
            ["modeled", "executable"].contains(&flat_hir)
                && ["modeled", "executable"].contains(&body_hir),
            "postfix structural proof needs modeled flat and body HIR ledger stages"
        );
        self.check_gold(&fs::read_to_string(root.join(PROOF)).context(PROOF)?)?;
        ensure!(
            self.body_model_version == perl_parser_core::hir::HIR_BODY_MODEL_VERSION,
            "stale body model version"
        );
        for (path, expected) in [
            (MODEL, &self.model_sha256),
            (MANIFEST, &self.manifest_sha256),
            (LOCK, &self.lock_sha256),
            (RUNNER, &self.instrument_sha256),
        ] {
            check_digest(&fs::read(root.join(path)).with_context(|| path)?, expected, path)?;
        }
        check_digest(policy_bytes, &self.policy_sha256, "proof policy")?;
        let lock: serde_json::Value = serde_json::from_slice(&fs::read(root.join(LOCK))?)?;
        let postfix: Vec<_> = lock["proofs"]
            .as_array()
            .context("missing invocation locks")?
            .iter()
            .filter(|row| row["id"] == "parser.hir.postfix_modifiers")
            .collect();
        ensure!(
            postfix.len() == 1
                && postfix[0]["invocation_sha256"].as_str()
                    == Some(self.invocation_sha256.as_str()),
            "wrong or missing postfix invocation lock"
        );
        for claim in &self.claims {
            let ceilings = policy.check_class(&claim.class, claim.stage, claim.role)?;
            ensure!(
                ceilings.disposition.is_none() && ceilings.multi_role.is_none(),
                "unresolved policy ceiling on postfix structural claim"
            );
        }
        Ok(())
    }
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let result = crate::git_environment::isolate(Command::new("git"))
        .current_dir(root)
        .arg("--no-replace-objects")
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "landed execution binding failed: git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(result.stdout)
}

impl Execution {
    fn verify(&self, root: &Path, package: &StructuralPackage) -> Result<usize> {
        ensure!(
            self.subject.len() == 40
                && self.subject.bytes().all(|byte| byte.is_ascii_hexdigit())
                && self.run_id > 0
                && self.job_id > 0
                && self.artifact_id > 0
                && self.archive_sha256.len() == 64
                && self.archive_sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid execution subject or GitHub observation identity"
        );
        ensure!(
            self.job_conclusion == "success" && self.instrument_conclusion == "success",
            "execution job or instrument did not succeed"
        );
        // Offline admission assumes a trusted checkout controller has fetched
        // canonical origin/main. A fork's identically named branch has no authority.
        let url = String::from_utf8(git(root, &["remote", "get-url", "origin"])?)?;
        let remote = crate::branch_deletion_admission::parse_remote_identity(&url)
            .context("unrecognized execution authority remote")?;
        ensure!(
            remote.host == "github.com"
                && matches!(
                    (remote.scheme.as_str(), remote.port),
                    ("https", Some(443)) | ("ssh", Some(22))
                )
                && remote
                    .repository
                    .render()
                    .eq_ignore_ascii_case("EffortlessMetrics/perl-lsp-swarm"),
            "execution authority requires the canonical upstream origin"
        );
        git(root, &["merge-base", "--is-ancestor", GOLD_COMMIT, &self.subject])?;
        check_digest(
            &git(root, &["show", &format!("{GOLD_COMMIT}:{PROOF}")])?,
            GOLD_SHA,
            "landed independent gold",
        )?;
        let protected = String::from_utf8(git(
            root,
            &["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
        )?)?;
        let protected = protected.trim();
        git(root, &["merge-base", "--is-ancestor", &self.subject, protected])?;
        git(root, &["merge-base", "--is-ancestor", &self.subject, "HEAD"])?;
        let retained =
            |name: &str| git(root, &["show", &format!("{protected}:{OBSERVATION_DIR}/{name}")]);
        let witness: Execution =
            toml::from_str(std::str::from_utf8(&retained("observation.toml")?)?)?;
        ensure!(self == &witness, "package differs from protected execution observation");
        let log = retained("postfix-libtest.txt")?;
        check_digest(&log, &self.target_log_sha256, "retained target transcript")?;
        verify_libtest(std::str::from_utf8(&log)?)?;
        let receipt = retained("parser-integration.json")?;
        check_digest(&receipt, &self.receipt_sha256, "retained inner parser receipt")?;

        // Judge the authentic receipt against the instrument and inputs it actually ran.
        // A later input change must withdraw current admission without corrupting history.
        let blob = |path: &str| git(root, &["show", &format!("{}:{path}", self.subject)]);
        package.check_gold(std::str::from_utf8(&blob(PROOF)?)?)?;
        let model = blob(MODEL)?;
        check_digest(&model, &package.model_sha256, "executed body model")?;
        let version =
            format!("pub const HIR_BODY_MODEL_VERSION: u32 = {};", package.body_model_version);
        ensure!(
            std::str::from_utf8(&model)?.lines().any(|line| line == version),
            "executed body model version differs from the package"
        );
        check_digest(
            &blob("contracts/compiler/perl_compiler_proof_policy.v1.toml")?,
            &package.policy_sha256,
            "executed proof policy",
        )?;

        let inputs = tempfile::tempdir()?;
        fs::create_dir_all(inputs.path().join("scripts/ci"))?;
        fs::create_dir_all(inputs.path().join(".ci"))?;
        for (path, expected) in [
            (RUNNER, &package.instrument_sha256),
            (MANIFEST, &package.manifest_sha256),
            (LOCK, &package.lock_sha256),
        ] {
            let bytes = blob(path)?;
            check_digest(&bytes, expected, path)?;
            fs::write(inputs.path().join(path), bytes)?;
        }
        const CHECK: &str = "scripts/ci/validate_structural_receipt.py";
        fs::write(
            inputs.path().join(CHECK),
            include_bytes!("../../../scripts/ci/validate_structural_receipt.py"),
        )?;
        let mut child = Command::new("python3")
            .args(["-I", "-B", "-S", CHECK])
            .current_dir(inputs.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().context("open parser receipt input")?.write_all(&receipt)?;
        let output = child.wait_with_output()?;
        ensure!(output.status.success(), "parser execution receipt did not qualify");
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct VerifiedRow {
            rows: usize,
            invocation_sha256: String,
        }
        let verified: VerifiedRow = serde_json::from_slice(&output.stdout)?;
        ensure!(
            verified.rows > 0 && verified.invocation_sha256 == package.invocation_sha256,
            "wrong postfix execution invocation"
        );
        Ok(verified.rows)
    }
    fn check_subject_currentness(&self, root: &Path) -> Result<()> {
        // Receipt retention postdates execution. Only the exact package metadata,
        // retained evidence and its generated projection may differ from that subject.
        let excluded = format!(":(exclude){OBSERVATION_DIR}/**");
        let package_path = format!(":(exclude){PACKAGE_PATH}");
        let paths = [
            ".",
            &excluded,
            &package_path,
            ":(exclude)docs/project/status/perl_compiler_concept_proof.md",
        ];
        let mut compare = vec!["diff", "--no-ext-diff", "--name-only", &self.subject, "--"];
        compare.extend(paths);
        ensure!(git(root, &compare)?.is_empty(), "current code differs from the executed subject");
        let mut unknown = vec!["ls-files", "--others", "--exclude-standard", "--"];
        unknown.extend(paths);
        ensure!(git(root, &unknown)?.is_empty(), "untracked execution inputs");

        Ok(())
    }
}

fn verify_libtest(log: &str) -> Result<()> {
    // The protected record binds the exact target's unmodified libtest stdout,
    // including its header, every named result and the terminal summary.
    let lines: Vec<_> = log.lines().filter(|line| !line.is_empty()).collect();
    ensure!(
        lines.len() == TESTS.len() + 2 && lines[0] == "running 4 tests",
        "missing or incomplete postfix libtest transcript"
    );
    let expected: BTreeSet<_> = TESTS.iter().map(|name| format!("test {name} ... ok")).collect();
    let observed: BTreeSet<_> = lines[1..=TESTS.len()].iter().map(|s| (*s).to_owned()).collect();
    let duration = lines[TESTS.len()+1].strip_prefix(
        "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in "
    ).and_then(|time| time.strip_suffix('s')).and_then(|time| time.split_once('.'));
    ensure!(
        observed == expected
            && duration.is_some_and(|(whole, fraction)| !whole.is_empty()
                && whole.bytes().all(|b| b.is_ascii_digit())
                && fraction.len() == 2
                && fraction.bytes().all(|b| b.is_ascii_digit())),
        "postfix libtest results or denominator differ from the four required tests"
    );
    Ok(())
}
