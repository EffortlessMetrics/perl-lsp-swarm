//! Reachable workflow authority graph for a bound release rehearsal (#9416).
//!
//! Parses one dispatch workflow and the local reusable workflows it calls,
//! binds the caller's `workflow_dispatch` inputs, and classifies every job with
//! the closed `MutationAuthority` vocabulary owned by
//! `no_publish_side_effects` (#9414).
//!
//! The classification follows authority, not command spelling. A job that can
//! run and holds a write token scope, a non-default secret, an environment,
//! inherited secrets or an unknown default token has public mutation
//! authority, whatever its scripts do. Recognized mutation commands and
//! actions are reported as evidence and also count as authority, so a helper
//! script cannot hide a mutation from the graph. Artifact and cache uploads
//! stay `candidate_evidence_write`.
//!
//! Reachability is three-valued. Only a condition that evaluates to false
//! under the bound inputs (or a skipped dependency of a job without a status
//! function) makes a job unreachable. Anything the evaluator cannot decide,
//! such as a job output, keeps the job `not_proven` when it holds authority.
//!
//! This is source evidence only. It observes no endpoint, runs no workflow and
//! does not prove the absence of side effects (#8576, #9422).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{Context, Result, bail};
use serde::Serialize;
use serde_yaml_ng::{Mapping, Value};
use sha2::{Digest, Sha256};

use crate::tasks::no_publish_side_effects::MutationAuthority;

pub const SCHEMA: &str = "release_authority_graph.v1";

/// Reusable-workflow nesting allowed before the graph refuses (GitHub's own
/// limit is four levels).
const MAX_CALL_DEPTH: usize = 4;

/// Recognized public mutation commands in `run:` scripts.
const MUTATION_COMMANDS: &[&str] = &[
    "gh release create",
    "gh release upload",
    "gh release edit",
    "gh release delete",
    "gh workflow run",
    "gh api -X POST",
    "gh api -X PUT",
    "gh api -X PATCH",
    "gh api -X DELETE",
    "gh api --method POST",
    "gh api --method PUT",
    "gh api --method PATCH",
    "gh api --method DELETE",
    "git push",
    "cargo publish",
    "vsce publish",
    "ovsx publish",
    "docker push",
    "npm publish",
];

/// Recognized public mutation actions (`uses:` prefix before `@`).
const MUTATION_ACTIONS: &[&str] = &[
    "softprops/action-gh-release",
    "ncipollo/release-action",
    "actions/attest",
    "actions/attest-build-provenance",
    "actions/attest-sbom",
    "docker/build-push-action",
    "docker/login-action",
    "peter-evans/repository-dispatch",
    "actions/create-release",
    "actions/upload-release-asset",
];

/// Candidate evidence writes: run-scoped storage, not public publication.
const EVIDENCE_ACTIONS: &[&str] = &["actions/upload-artifact", "actions/cache"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    Reachable,
    Unreachable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// No job that can run holds public mutation authority.
    NoReachablePublicAuthority,
    /// A job that can run holds public authority, or the graph cannot decide.
    NotGreen,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Node {
    /// `workflow-file#job`, with the caller chain for reusable calls.
    pub id: String,
    pub reach: Reach,
    pub authority: MutationAuthority,
    pub grants: Vec<String>,
    pub mutations: Vec<String>,
    pub evidence_writes: Vec<String>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub schema: &'static str,
    pub workflow: String,
    pub inputs: BTreeMap<String, String>,
    /// SHA-256 of every workflow file the graph read, keyed by path.
    pub workflow_sha256: BTreeMap<String, String>,
    pub verdict: Verdict,
    pub nodes: Vec<Node>,
}

// ---------------------------------------------------------------------------
// Expression evaluation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Val {
    Str(String),
    Bool(bool),
    Num(f64),
    Null,
    Unknown,
}

impl Val {
    /// GitHub truthiness; `None` when the value is unknown.
    fn truthy(&self) -> Option<bool> {
        match self {
            Val::Str(s) => Some(!s.is_empty()),
            Val::Bool(b) => Some(*b),
            Val::Num(n) => Some(*n != 0.0 && !n.is_nan()),
            Val::Null => Some(false),
            Val::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Num(f64),
    Op(&'static str),
    LParen,
    RParen,
    Comma,
}

fn tokenize(src: &str) -> Result<Vec<Tok>> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '\'' {
            let mut s = String::new();
            i += 1;
            loop {
                match chars.get(i) {
                    None => bail!("unterminated string in expression `{src}`"),
                    Some('\'') if chars.get(i + 1) == Some(&'\'') => {
                        s.push('\'');
                        i += 2;
                    }
                    Some('\'') => {
                        i += 1;
                        break;
                    }
                    Some(ch) => {
                        s.push(*ch);
                        i += 1;
                    }
                }
            }
            out.push(Tok::Str(s));
        } else if c.is_ascii_digit() {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            match text.parse::<f64>() {
                Ok(n) => out.push(Tok::Num(n)),
                Err(_) => bail!("unsupported number `{text}` in expression `{src}`"),
            }
        } else if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() {
                let ch = chars[i];
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '*') {
                    i += 1;
                } else if ch == '[' {
                    // Index access such as secrets['X'] or matrix[...] keeps the
                    // whole path in one identifier; it is never resolved.
                    while i < chars.len() && chars[i] != ']' {
                        i += 1;
                    }
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(Tok::Ident(chars[start..i.min(chars.len())].iter().collect()));
        } else {
            let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
            let op = match two.as_str() {
                "==" => Some("=="),
                "!=" => Some("!="),
                "&&" => Some("&&"),
                "||" => Some("||"),
                "<=" => Some("<="),
                ">=" => Some(">="),
                _ => None,
            };
            if let Some(op) = op {
                out.push(Tok::Op(op));
                i += 2;
                continue;
            }
            out.push(match c {
                '!' => Tok::Op("!"),
                '<' => Tok::Op("<"),
                '>' => Tok::Op(">"),
                '(' => Tok::LParen,
                ')' => Tok::RParen,
                ',' => Tok::Comma,
                other => bail!("unsupported character `{other}` in expression `{src}`"),
            });
            i += 1;
        }
    }
    Ok(out)
}

struct Eval<'a> {
    toks: Vec<Tok>,
    pos: usize,
    inputs: &'a BTreeMap<String, Val>,
    event_inputs: &'a BTreeMap<String, Val>,
    status_function: bool,
}

impl Eval<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<Tok> {
        let tok = self.toks.get(self.pos).cloned();
        self.pos += 1;
        tok
    }

    fn or(&mut self) -> Result<Val> {
        let mut left = self.and()?;
        while self.peek() == Some(&Tok::Op("||")) {
            self.pos += 1;
            let right = self.and()?;
            left = match (left.truthy(), right.truthy()) {
                (Some(true), _) => left,
                (Some(false), _) => right,
                (None, Some(true)) => Val::Unknown,
                (None, _) => Val::Unknown,
            };
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Val> {
        let mut left = self.cmp()?;
        while self.peek() == Some(&Tok::Op("&&")) {
            self.pos += 1;
            let right = self.cmp()?;
            left = match (left.truthy(), right.truthy()) {
                (Some(false), _) => left,
                (Some(true), _) => right,
                (None, Some(false)) => Val::Bool(false),
                (None, _) => Val::Unknown,
            };
        }
        Ok(left)
    }

    fn cmp(&mut self) -> Result<Val> {
        let left = self.unary()?;
        let op = match self.peek() {
            Some(Tok::Op(op)) if matches!(*op, "==" | "!=" | "<" | ">" | "<=" | ">=") => *op,
            _ => return Ok(left),
        };
        self.pos += 1;
        let right = self.unary()?;
        if !matches!(op, "==" | "!=") {
            return Ok(Val::Unknown);
        }
        let equal = match (&left, &right) {
            (Val::Unknown, _) | (_, Val::Unknown) => return Ok(Val::Unknown),
            (Val::Str(a), Val::Str(b)) => a.eq_ignore_ascii_case(b),
            (Val::Bool(a), Val::Bool(b)) => a == b,
            (Val::Num(a), Val::Num(b)) => a == b,
            (Val::Null, Val::Null) => true,
            // GitHub coerces mixed types to numbers; keep that undecided
            // rather than reimplement the coercion table.
            _ => return Ok(Val::Unknown),
        };
        Ok(Val::Bool(if op == "==" { equal } else { !equal }))
    }

    fn unary(&mut self) -> Result<Val> {
        if self.peek() == Some(&Tok::Op("!")) {
            self.pos += 1;
            let value = self.unary()?;
            return Ok(match value.truthy() {
                Some(b) => Val::Bool(!b),
                None => Val::Unknown,
            });
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Val> {
        match self.next() {
            Some(Tok::LParen) => {
                let value = self.or()?;
                match self.next() {
                    Some(Tok::RParen) => Ok(value),
                    _ => bail!("unbalanced parenthesis"),
                }
            }
            Some(Tok::Str(s)) => Ok(Val::Str(s)),
            Some(Tok::Num(n)) => Ok(Val::Num(n)),
            Some(Tok::Ident(name)) => {
                if self.peek() == Some(&Tok::LParen) {
                    self.pos += 1;
                    let mut depth = 1;
                    while depth > 0 {
                        match self.next() {
                            Some(Tok::LParen) => depth += 1,
                            Some(Tok::RParen) => depth -= 1,
                            Some(_) => {}
                            None => bail!("unterminated call to `{name}`"),
                        }
                    }
                    let lower = name.to_ascii_lowercase();
                    return Ok(match lower.as_str() {
                        "always" => {
                            self.status_function = true;
                            Val::Bool(true)
                        }
                        "success" | "failure" | "cancelled" => {
                            self.status_function = true;
                            Val::Unknown
                        }
                        _ => Val::Unknown,
                    });
                }
                Ok(self.resolve(&name))
            }
            other => bail!("unexpected token {other:?}"),
        }
    }

    fn resolve(&self, name: &str) -> Val {
        match name.to_ascii_lowercase().as_str() {
            "true" => return Val::Bool(true),
            "false" => return Val::Bool(false),
            "null" => return Val::Null,
            _ => {}
        }
        if let Some(input) = name.strip_prefix("inputs.") {
            return self.inputs.get(input).cloned().unwrap_or(Val::Unknown);
        }
        if let Some(input) = name.strip_prefix("github.event.inputs.") {
            return self.event_inputs.get(input).cloned().unwrap_or(Val::Unknown);
        }
        Val::Unknown
    }
}

/// Evaluate one `if:` value. Returns the truth value (if decided) and whether
/// a status function appeared.
fn evaluate_condition(
    raw: Option<&Value>,
    inputs: &BTreeMap<String, Val>,
    event_inputs: &BTreeMap<String, Val>,
) -> Result<(Option<bool>, bool)> {
    let raw_text = match raw {
        // An absent, null or blank `if:` is no condition: GitHub's implicit
        // `success()` applies.
        None | Some(Value::Null) => return Ok((Some(true), false)),
        Some(Value::String(s)) if s.trim().is_empty() => return Ok((Some(true), false)),
        Some(Value::Bool(b)) => return Ok((Some(*b), false)),
        Some(Value::String(s)) => s.as_str(),
        Some(other) => bail!("unsupported condition value {other:?}"),
    };
    let inner = if raw_text.contains("${{") {
        // GitHub evaluates exactly one `${{ ... }}` spanning the whole value.
        // Anything else, even a trailing newline from a block scalar, makes
        // the value a non-empty string, which is always true. GitHub still
        // adds `success() &&` unless a status function appears in it.
        match raw_text.strip_prefix("${{").and_then(|rest| rest.strip_suffix("}}")) {
            Some(body) if !body.contains("${{") && !body.contains("}}") => body.trim().to_string(),
            _ => {
                let lower = raw_text.to_ascii_lowercase();
                let status = ["always(", "success(", "failure(", "cancelled("]
                    .iter()
                    .any(|f| lower.contains(f));
                return Ok((Some(true), status));
            }
        }
    } else {
        raw_text.trim().to_string()
    };
    let mut eval =
        Eval { toks: tokenize(&inner)?, pos: 0, inputs, event_inputs, status_function: false };
    let value = eval.or()?;
    if eval.pos != eval.toks.len() {
        bail!("trailing tokens in condition `{inner}`");
    }
    Ok((value.truthy(), eval.status_function))
}

// ---------------------------------------------------------------------------
// Graph construction
// ---------------------------------------------------------------------------

fn get<'a>(map: &'a Mapping, key: &str) -> Option<&'a Value> {
    map.get(Value::String(key.to_string()))
}

fn triggers(workflow: &Mapping) -> Option<&Value> {
    // YAML 1.1 readers turn a bare `on` key into `true`.
    get(workflow, "on").or_else(|| workflow.get(Value::Bool(true)))
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Every string scalar inside a value, depth first.
fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Sequence(seq) => seq.iter().for_each(|v| strings(v, out)),
        Value::Mapping(map) => map.iter().for_each(|(k, v)| {
            strings(k, out);
            strings(v, out);
        }),
        Value::Tagged(tagged) => strings(&tagged.value, out),
        _ => {}
    }
}

/// Non-default secrets referenced in `text`; `dynamic` is set for an index
/// expression the graph cannot name.
fn secret_refs(text: &str, out: &mut BTreeSet<String>, dynamic: &mut bool) {
    // Secrets resolve only inside `${{ ... }}`; context names are
    // case-insensitive. Any use other than `secrets.NAME`, such as
    // `secrets[...]`, `secrets.*` or the bare context in `toJSON(secrets)`,
    // can reach every secret and is undecidable. Single-quoted literals
    // (with `''` as the escape) neither end the expression nor name a
    // secret, so `format('{{x}}', secrets.T)` is still seen.
    let mut rest = text;
    while let Some(open) = rest.find("${{") {
        let body = &rest[open + 3..];
        let mut code = String::new();
        let mut in_string = false;
        let mut end = body.len();
        let bytes = body.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'\'' {
                in_string = !in_string;
                code.push(' ');
            } else if !in_string && b == b'}' && bytes.get(i + 1) == Some(&b'}') {
                end = i + 2;
                break;
            } else {
                code.push(if in_string { ' ' } else { char::from(b) });
            }
            i += 1;
        }
        rest = &body[end.min(body.len())..];
        secrets_in_code(&code, out, dynamic);
    }
}

fn secrets_in_code(code: &str, out: &mut BTreeSet<String>, dynamic: &mut bool) {
    let lower = code.to_ascii_lowercase();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut from = 0;
    while let Some(found) = lower[from..].find("secrets") {
        let at = from + found;
        from = at + "secrets".len();
        let before = lower[..at].chars().next_back();
        let after = lower[from..].chars().next();
        if before.is_some_and(|c| word(c) || c == '.') || after.is_some_and(word) {
            continue;
        }
        let name: String = code[from..]
            .trim_start()
            .strip_prefix('.')
            .map(|t| {
                t.trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect()
            })
            .unwrap_or_default();
        if name.is_empty() {
            *dynamic = true;
        } else if !name.eq_ignore_ascii_case("GITHUB_TOKEN") {
            out.insert(name);
        }
    }
}

fn action_name(uses: &str) -> &str {
    uses.split('@').next().unwrap_or(uses)
}

fn matches_action(uses: &str, list: &[&str]) -> bool {
    let name = action_name(uses).to_ascii_lowercase();
    list.iter().any(|candidate| name == *candidate || name.starts_with(&format!("{candidate}/")))
}

fn mutation_commands(script: &str) -> Vec<String> {
    let normalized: String = script.split_whitespace().collect::<Vec<_>>().join(" ");
    MUTATION_COMMANDS
        .iter()
        .filter(|command| {
            normalized.match_indices(*command).any(|(at, _)| {
                **command != "cargo publish"
                    || !normalized[at + command.len()..].starts_with(" --dry-run")
            })
        })
        .map(|command| format!("run: {command}"))
        .collect()
}

struct GraphCtx<'a> {
    root: &'a Path,
    sha: BTreeMap<String, String>,
    nodes: Vec<Node>,
}

struct Scope {
    file: String,
    prefix: String,
    inputs: BTreeMap<String, Val>,
    event_inputs: BTreeMap<String, Val>,
    /// Workflow-level permissions, or the caller job's for a reusable call.
    inherited_permissions: Option<Value>,
    /// Reachability imposed by the caller job of a reusable workflow.
    caller_reach: Reach,
    /// Workflow-level `env:`, which every job of the file receives.
    workflow_env: Option<Value>,
    depth: usize,
}

fn load(ctx: &mut GraphCtx<'_>, rel: &str) -> Result<Mapping> {
    let path = ctx.root.join(rel);
    let raw = fs::read(&path).with_context(|| format!("reading workflow {}", path.display()))?;
    let digest: String = Sha256::digest(&raw).iter().map(|b| format!("{b:02x}")).collect();
    ctx.sha.insert(rel.to_string(), digest);
    let text = String::from_utf8(raw).with_context(|| format!("{rel} is not UTF-8"))?;
    match serde_yaml_ng::from_str::<Value>(&text)
        .with_context(|| format!("parsing workflow YAML {rel}"))?
    {
        Value::Mapping(map) => Ok(map),
        _ => bail!("{rel} is not a YAML mapping"),
    }
}

/// Declared inputs of a trigger (`workflow_dispatch` or `workflow_call`) as
/// `(name, type, default)`.
fn declared_inputs(
    workflow: &Mapping,
    trigger: &str,
) -> Option<Vec<(String, String, Option<String>)>> {
    let on = triggers(workflow)?;
    let spec = match on {
        Value::Mapping(map) => get(map, trigger)?,
        Value::String(s) if s == trigger => return Some(Vec::new()),
        Value::Sequence(seq) if seq.iter().any(|v| v.as_str() == Some(trigger)) => {
            return Some(Vec::new());
        }
        _ => return None,
    };
    let Some(Value::Mapping(inputs)) = spec.as_mapping().and_then(|m| get(m, "inputs")) else {
        return Some(Vec::new());
    };
    Some(
        inputs
            .iter()
            .filter_map(|(k, v)| {
                let name = k.as_str()?.to_string();
                let spec = v.as_mapping();
                let kind = spec
                    .and_then(|m| get(m, "type"))
                    .and_then(Value::as_str)
                    .unwrap_or("string")
                    .to_string();
                let default = spec.and_then(|m| get(m, "default")).and_then(scalar_text);
                Some((name, kind, default))
            })
            .collect(),
    )
}

fn typed(kind: &str, text: &str) -> Val {
    match kind {
        "boolean" => match text {
            "true" => Val::Bool(true),
            "false" => Val::Bool(false),
            _ => Val::Unknown,
        },
        "number" => text.parse().map(Val::Num).unwrap_or(Val::Unknown),
        _ => Val::Str(text.to_string()),
    }
}

/// Record write grants; returns false for a permissions value the graph
/// cannot read (anything but a mapping, `read-all` or `write-all`).
fn permission_grants(permissions: &Value, grants: &mut BTreeSet<String>) -> bool {
    match permissions {
        Value::String(s) if s == "write-all" => {
            grants.insert("permissions: write-all".to_string());
            true
        }
        Value::String(s) if s == "read-all" => true,
        Value::Mapping(map) => {
            for (scope, level) in map {
                match level.as_str() {
                    Some("write") => {
                        grants.insert(format!(
                            "permissions.{}: write",
                            scope.as_str().unwrap_or("?")
                        ));
                    }
                    Some("read" | "none") => {}
                    _ => return false,
                }
            }
            true
        }
        _ => false,
    }
}

fn walk_workflow(ctx: &mut GraphCtx<'_>, workflow: &Mapping, scope: &Scope) -> Result<()> {
    let Some(Value::Mapping(jobs)) = get(workflow, "jobs") else {
        bail!("{} has no jobs mapping", scope.file);
    };
    let mut reach: BTreeMap<String, Reach> = BTreeMap::new();
    if let Some(key) = jobs.keys().find(|k| k.as_str().is_none()) {
        bail!("{}: job id {key:?} is not a string", scope.file);
    }
    let names: Vec<String> = jobs.keys().filter_map(|k| k.as_str().map(str::to_string)).collect();
    // Resolve in dependency order; `needs` cycles are rejected by GitHub, and
    // a job whose needs never resolve is reported as unknown.
    let mut pending: Vec<String> = names.clone();
    let mut guard = 0;
    while !pending.is_empty() {
        guard += 1;
        if guard > names.len() + 1 {
            bail!("{}: unresolvable `needs` graph for {pending:?}", scope.file);
        }
        let mut next = Vec::new();
        for name in pending {
            let job = jobs.get(Value::String(name.clone())).and_then(Value::as_mapping);
            let Some(job) = job else { bail!("{}: job {name} is not a mapping", scope.file) };
            let needs: Vec<String> = match get(job, "needs") {
                None => Vec::new(),
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Sequence(seq)) => {
                    seq.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
                }
                Some(other) => bail!("{}: job {name} has unsupported needs {other:?}", scope.file),
            };
            if needs.iter().any(|n| !names.contains(n)) {
                bail!("{}: job {name} needs an undeclared job", scope.file);
            }
            if needs.iter().any(|n| !reach.contains_key(n)) {
                next.push(name);
                continue;
            }
            let job_reach = classify_job(ctx, scope, &name, job, &needs, &reach)?;
            reach.insert(name, job_reach);
        }
        pending = next;
    }
    Ok(())
}

fn classify_job(
    ctx: &mut GraphCtx<'_>,
    scope: &Scope,
    name: &str,
    job: &Mapping,
    needs: &[String],
    reach: &BTreeMap<String, Reach>,
) -> Result<Reach> {
    let id = format!("{}{}#{name}", scope.prefix, scope.file);
    let mut reasons = Vec::new();
    let (cond, status) = evaluate_condition(get(job, "if"), &scope.inputs, &scope.event_inputs)
        .with_context(|| format!("{id}: job condition"))?;
    let needs_reach = if status {
        Reach::Reachable
    } else if needs.iter().any(|n| reach.get(n) == Some(&Reach::Unreachable)) {
        reasons.push("a needed job cannot run and no status function overrides it".to_string());
        Reach::Unreachable
    } else if needs.iter().any(|n| reach.get(n) == Some(&Reach::Unknown)) {
        Reach::Unknown
    } else {
        Reach::Reachable
    };
    let mut job_reach = match (cond, needs_reach) {
        (Some(false), _) => {
            reasons.push("job condition is false under the bound inputs".to_string());
            Reach::Unreachable
        }
        (_, Reach::Unreachable) => Reach::Unreachable,
        (Some(true), Reach::Reachable) => Reach::Reachable,
        _ => {
            reasons.push("job condition or a dependency is undecided".to_string());
            Reach::Unknown
        }
    };
    job_reach = match (scope.caller_reach, job_reach) {
        (Reach::Unreachable, _) | (_, Reach::Unreachable) => Reach::Unreachable,
        (Reach::Unknown, _) | (_, Reach::Unknown) => Reach::Unknown,
        _ => Reach::Reachable,
    };

    let mut grants = BTreeSet::new();
    let mut mutations = BTreeSet::new();
    let mut evidence = BTreeSet::new();
    let mut undecidable = Vec::new();

    let permissions =
        get(job, "permissions").cloned().or_else(|| scope.inherited_permissions.clone());
    match &permissions {
        Some(p) => {
            if !permission_grants(p, &mut grants) {
                undecidable.push(format!("unreadable permissions value {p:?}"));
            }
        }
        None => undecidable
            .push("no permissions block: the default token is repository-configured".to_string()),
    }
    if let Some(environment) = get(job, "environment") {
        let label = match environment {
            Value::Mapping(map) => get(map, "name").and_then(scalar_text).unwrap_or_default(),
            other => scalar_text(other).unwrap_or_default(),
        };
        grants.insert(format!("environment: {label}"));
    }

    let mut secrets = BTreeSet::new();
    let mut dynamic_secret = false;
    let mut scan = |value: &Value| {
        let mut texts = Vec::new();
        strings(value, &mut texts);
        texts.iter().for_each(|t| secret_refs(t, &mut secrets, &mut dynamic_secret));
    };
    // Every job key but `steps` (scanned per reachable step below) can carry
    // a secret: env, container and services credentials, with, outputs and
    // so on. Workflow-level env reaches every job.
    if let Some(env) = &scope.workflow_env {
        scan(env);
    }
    for (key, value) in job {
        if key.as_str() != Some("steps") {
            scan(value);
        }
    }

    if let Some(uses) = get(job, "uses").and_then(Value::as_str) {
        // Reusable workflow call.
        if let Some(Value::String(s)) = get(job, "secrets") {
            if s == "inherit" {
                grants.insert("secrets: inherit".to_string());
            }
        }
        if let Some(local) = uses.strip_prefix("./") {
            if scope.depth >= MAX_CALL_DEPTH {
                bail!("{id}: reusable workflow nesting exceeds {MAX_CALL_DEPTH}");
            }
            let called = load(ctx, local)?;
            let Some(declared) = declared_inputs(&called, "workflow_call") else {
                bail!("{id}: {local} has no workflow_call trigger");
            };
            let with = get(job, "with").and_then(Value::as_mapping);
            let mut inputs = BTreeMap::new();
            for (input, kind, default) in declared {
                let supplied = with.and_then(|w| get(w, &input));
                let value = match supplied {
                    None => default.map(|d| typed(&kind, &d)).unwrap_or(Val::Unknown),
                    Some(Value::Bool(b)) => Val::Bool(*b),
                    Some(Value::Number(n)) => n.as_f64().map(Val::Num).unwrap_or(Val::Unknown),
                    Some(Value::String(s)) if !s.contains("${{") => typed(&kind, s),
                    Some(_) => Val::Unknown,
                };
                inputs.insert(input, value);
            }
            let child = Scope {
                file: local.to_string(),
                prefix: format!("{id} -> "),
                inputs,
                event_inputs: BTreeMap::new(),
                inherited_permissions: get(&called, "permissions").cloned().or(permissions.clone()),
                workflow_env: get(&called, "env").cloned(),
                caller_reach: job_reach,
                depth: scope.depth + 1,
            };
            walk_workflow(ctx, &called, &child)?;
        } else {
            undecidable.push(format!("remote reusable workflow `{uses}` is not inspected"));
        }
    }

    if let Some(Value::Sequence(steps)) = get(job, "steps") {
        for step in steps.iter().filter_map(Value::as_mapping) {
            let (step_cond, _) =
                evaluate_condition(get(step, "if"), &scope.inputs, &scope.event_inputs)
                    .with_context(|| format!("{id}: step condition"))?;
            if step_cond == Some(false) {
                continue;
            }
            // Any step key can carry a secret (shell, working-directory, ...).
            for (key, value) in step {
                if key.as_str() != Some("if") {
                    scan(value);
                }
            }
            if let Some(run) = get(step, "run").and_then(Value::as_str) {
                mutations.extend(mutation_commands(run));
            }
            if let Some(uses) = get(step, "uses").and_then(Value::as_str) {
                if matches_action(uses, MUTATION_ACTIONS) {
                    mutations.insert(format!("uses: {}", action_name(uses)));
                } else if matches_action(uses, EVIDENCE_ACTIONS) {
                    evidence.insert(format!("uses: {}", action_name(uses)));
                }
            }
        }
    }

    grants.extend(secrets.into_iter().map(|s| format!("secret: {s}")));
    if dynamic_secret {
        undecidable.push("dynamic secrets[...] index".to_string());
    }

    let holds_authority = !grants.is_empty() || !mutations.is_empty();
    let authority = match job_reach {
        Reach::Unreachable if holds_authority || !undecidable.is_empty() => {
            MutationAuthority::PublicMutationUnreachable
        }
        Reach::Unreachable => MutationAuthority::ReadOnly,
        _ if !undecidable.is_empty() => MutationAuthority::NotProven,
        Reach::Reachable if holds_authority => MutationAuthority::PublicMutationAuthorized,
        Reach::Unknown if holds_authority => MutationAuthority::NotProven,
        _ if !evidence.is_empty() => MutationAuthority::CandidateEvidenceWrite,
        _ => MutationAuthority::ReadOnly,
    };
    reasons.extend(undecidable);
    ctx.nodes.push(Node {
        id,
        reach: job_reach,
        authority,
        grants: grants.into_iter().collect(),
        mutations: mutations.into_iter().collect(),
        evidence_writes: evidence.into_iter().collect(),
        reasons,
    });
    Ok(job_reach)
}

/// Build the graph for one dispatch workflow under `bound` inputs. Paths are
/// relative to `root`. Every bound input must be declared.
pub fn build(root: &Path, workflow: &str, bound: &BTreeMap<String, String>) -> Result<Report> {
    let mut ctx = GraphCtx { root, sha: BTreeMap::new(), nodes: Vec::new() };
    let document = load(&mut ctx, workflow)?;
    let Some(declared) = declared_inputs(&document, "workflow_dispatch") else {
        bail!("{workflow} has no workflow_dispatch trigger to bind");
    };
    let trigger_names: Vec<String> = match triggers(&document) {
        Some(Value::Mapping(on)) => on.keys().map(|k| scalar_text(k).unwrap_or_default()).collect(),
        Some(Value::Sequence(on)) => {
            on.iter().map(|k| scalar_text(k).unwrap_or_default()).collect()
        }
        Some(other) => vec![scalar_text(other).unwrap_or_default()],
        None => Vec::new(),
    };
    let others: Vec<String> =
        trigger_names.into_iter().filter(|k| k != "workflow_dispatch").collect();
    if !others.is_empty() {
        bail!("{workflow} has other triggers {others:?}; their inputs cannot be bound");
    }
    let known: BTreeSet<&str> = declared.iter().map(|(n, _, _)| n.as_str()).collect();
    if let Some(unknown) = bound.keys().find(|k| !known.contains(k.as_str())) {
        bail!("input `{unknown}` is not declared by {workflow}");
    }
    let mut inputs = BTreeMap::new();
    let mut event_inputs = BTreeMap::new();
    for (name, kind, default) in &declared {
        // GitHub supplies the default, or an empty string, for an omitted input.
        let text = bound.get(name).cloned().or_else(|| default.clone()).unwrap_or_default();
        if kind == "boolean" && !matches!(text.as_str(), "true" | "false") {
            bail!("boolean input `{name}` must be true or false, got `{text}`");
        }
        inputs.insert(name.clone(), typed(kind, &text));
        event_inputs.insert(name.clone(), Val::Str(text));
    }
    let scope = Scope {
        file: workflow.to_string(),
        prefix: String::new(),
        inputs,
        event_inputs,
        inherited_permissions: get(&document, "permissions").cloned(),
        workflow_env: get(&document, "env").cloned(),
        caller_reach: Reach::Reachable,
        depth: 0,
    };
    walk_workflow(&mut ctx, &document, &scope)?;
    ctx.nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let green = ctx.nodes.iter().all(|node| {
        !matches!(
            node.authority,
            MutationAuthority::PublicMutationAuthorized | MutationAuthority::NotProven
        )
    });
    Ok(Report {
        schema: SCHEMA,
        workflow: workflow.to_string(),
        inputs: bound.clone(),
        workflow_sha256: ctx.sha,
        verdict: if green { Verdict::NoReachablePublicAuthority } else { Verdict::NotGreen },
        nodes: ctx.nodes,
    })
}

/// CLI entry: print the report and fail unless no reachable job holds public
/// authority.
pub fn run(workflow: PathBuf, input: Vec<String>, output: Option<PathBuf>) -> Result<()> {
    let root = crate::utils::project_root()?;
    let mut bound = BTreeMap::new();
    for pair in input {
        let Some((name, value)) = pair.split_once('=') else {
            bail!("--input expects name=value, got `{pair}`");
        };
        if bound.insert(name.to_string(), value.to_string()).is_some() {
            bail!("input `{name}` bound twice");
        }
    }
    let rel =
        workflow.strip_prefix(&root).unwrap_or(&workflow).to_string_lossy().replace('\\', "/");
    let report = build(&root, &rel, &bound)?;
    let json = serde_json::to_string_pretty(&report)?;
    match output {
        Some(path) => fs::write(&path, format!("{json}\n"))
            .with_context(|| format!("writing {}", path.display()))?,
        None => println!("{json}"),
    }
    if report.verdict != Verdict::NoReachablePublicAuthority {
        let open: Vec<&str> = report
            .nodes
            .iter()
            .filter(|n| {
                matches!(
                    n.authority,
                    MutationAuthority::PublicMutationAuthorized | MutationAuthority::NotProven
                )
            })
            .map(|n| n.id.as_str())
            .collect();
        bail!("NOT_GREEN: reachable or undecided public authority in {open:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new(files: &[(&str, &str)]) -> Result<Self> {
            let dir = tempfile::tempdir()?;
            for (name, body) in files {
                let path = dir.path().join(".github/workflows").join(name);
                fs::create_dir_all(
                    path.parent().ok_or_else(|| color_eyre::eyre::eyre!("parent"))?,
                )?;
                fs::write(path, body)?;
            }
            Ok(Self { dir })
        }

        fn graph(&self, inputs: &[(&str, &str)]) -> Result<Report> {
            let bound = inputs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            build(self.dir.path(), ".github/workflows/release.yml", &bound)
        }
    }

    fn node<'a>(report: &'a Report, suffix: &str) -> Result<&'a Node> {
        report
            .nodes
            .iter()
            .find(|n| n.id.ends_with(suffix))
            .ok_or_else(|| color_eyre::eyre::eyre!("no node ending in {suffix}: {report:#?}"))
    }

    /// The #14479 shape: a typed `no_publish` input gates the publishing jobs,
    /// and the candidate job uploads evidence with read-only permissions.
    const GATED: &str = r#"
name: Release
on:
  workflow_dispatch:
    inputs:
      no_publish:
        type: boolean
        default: true
      tag:
        type: string
permissions:
  contents: read
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - run: cargo build --release
      - uses: actions/upload-artifact@v4
        with:
          name: dist
          path: dist
  candidate:
    needs: build
    runs-on: ubuntu-latest
    permissions:
      actions: read
      contents: read
    steps:
      - run: test -s dist/sbom.json
  eligibility:
    needs: candidate
    if: ${{ always() }}
    runs-on: ubuntu-latest
    outputs:
      qualification: ${{ steps.bind.outputs.qualification }}
    steps:
      - id: bind
        run: echo qualification=not_proven >> "$GITHUB_OUTPUT"
  publish-release:
    needs: [candidate, eligibility]
    if: ${{ inputs.no_publish == false && needs.eligibility.outputs.qualification == 'satisfied' }}
    runs-on: ubuntu-latest
    permissions:
      contents: write
      id-token: write
      attestations: write
    steps:
      - uses: actions/attest-build-provenance@v2
      - uses: softprops/action-gh-release@v2
  dispatch-publishers:
    needs: publish-release
    if: ${{ inputs.no_publish == false && needs.eligibility.outputs.qualification == 'satisfied' }}
    runs-on: ubuntu-latest
    permissions:
      actions: write
    steps:
      - run: gh workflow run publish-crates.yml -f dry_run=false
"#;

    #[test]
    fn gated_rehearsal_has_no_reachable_public_authority() -> Result<()> {
        let fixture = Fixture::new(&[("release.yml", GATED)])?;
        let report = fixture.graph(&[("no_publish", "true")])?;
        assert_eq!(report.verdict, Verdict::NoReachablePublicAuthority, "{report:#?}");
        assert_eq!(node(&report, "#build")?.authority, MutationAuthority::CandidateEvidenceWrite);
        assert_eq!(node(&report, "#candidate")?.authority, MutationAuthority::ReadOnly);
        let publish = node(&report, "#publish-release")?;
        assert_eq!(publish.reach, Reach::Unreachable);
        assert_eq!(publish.authority, MutationAuthority::PublicMutationUnreachable);
        assert!(publish.mutations.contains(&"uses: softprops/action-gh-release".to_string()));
        assert_eq!(
            node(&report, "#dispatch-publishers")?.authority,
            MutationAuthority::PublicMutationUnreachable
        );
        assert_eq!(report.workflow_sha256.len(), 1);
        Ok(())
    }

    #[test]
    fn publishing_inputs_leave_the_gate_undecided_not_green() -> Result<()> {
        // With no_publish=false the job output decides, which source cannot.
        let fixture = Fixture::new(&[("release.yml", GATED)])?;
        let report = fixture.graph(&[("no_publish", "false")])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        assert_eq!(node(&report, "#publish-release")?.authority, MutationAuthority::NotProven);
        Ok(())
    }

    #[test]
    fn ungated_publisher_is_reachable_authority() -> Result<()> {
        // Main's pre-#14479 shape: no gate on publish-release, and the
        // candidate job itself mints attestations.
        let ungated = GATED
            .replace(
                "    if: ${{ inputs.no_publish == false && needs.eligibility.outputs.qualification == 'satisfied' }}\n    runs-on: ubuntu-latest\n    permissions:\n      contents: write",
                "    runs-on: ubuntu-latest\n    permissions:\n      contents: write",
            )
            .replace("      actions: read\n      contents: read\n", "      contents: read\n      id-token: write\n");
        assert_ne!(ungated, GATED);
        let fixture = Fixture::new(&[("release.yml", &ungated)])?;
        let report = fixture.graph(&[("no_publish", "true")])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        assert_eq!(
            node(&report, "#publish-release")?.authority,
            MutationAuthority::PublicMutationAuthorized
        );
        let candidate = node(&report, "#candidate")?;
        assert_eq!(candidate.authority, MutationAuthority::PublicMutationAuthorized);
        assert!(candidate.grants.contains(&"permissions.id-token: write".to_string()));
        Ok(())
    }

    #[test]
    fn write_scope_on_a_reachable_job_is_rejected() -> Result<()> {
        let widened = GATED.replace(
            "      actions: read\n      contents: read\n",
            "      actions: read\n      contents: write\n",
        );
        assert_ne!(widened, GATED);
        let report =
            Fixture::new(&[("release.yml", &widened)])?.graph(&[("no_publish", "true")])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        assert_eq!(
            node(&report, "#candidate")?.authority,
            MutationAuthority::PublicMutationAuthorized
        );
        Ok(())
    }

    #[test]
    fn mutation_behind_a_helper_script_is_still_authority() -> Result<()> {
        // The command is hidden in a script, but the secret is not.
        let hidden = GATED.replace(
            "      - run: test -s dist/sbom.json\n",
            "      - run: ./scripts/finish.sh\n        env:\n          NODE_AUTH_TOKEN: ${{ secrets.NPM_TOKEN }}\n",
        );
        assert_ne!(hidden, GATED);
        let report = Fixture::new(&[("release.yml", &hidden)])?.graph(&[("no_publish", "true")])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        let candidate = node(&report, "#candidate")?;
        assert_eq!(candidate.authority, MutationAuthority::PublicMutationAuthorized);
        assert!(candidate.grants.contains(&"secret: NPM_TOKEN".to_string()));
        Ok(())
    }

    #[test]
    fn unconditional_dispatch_is_rejected() -> Result<()> {
        let unconditional = GATED.replace(
            "  dispatch-publishers:\n    needs: publish-release\n    if: ${{ inputs.no_publish == false && needs.eligibility.outputs.qualification == 'satisfied' }}\n",
            "  dispatch-publishers:\n",
        );
        assert_ne!(unconditional, GATED);
        let report =
            Fixture::new(&[("release.yml", &unconditional)])?.graph(&[("no_publish", "true")])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        let dispatch = node(&report, "#dispatch-publishers")?;
        assert_eq!(dispatch.authority, MutationAuthority::PublicMutationAuthorized);
        assert!(dispatch.mutations.contains(&"run: gh workflow run".to_string()));
        Ok(())
    }

    #[test]
    fn undecidable_condition_with_authority_is_not_proven() -> Result<()> {
        let dynamic = GATED.replace(
            "    if: ${{ inputs.no_publish == false && needs.eligibility.outputs.qualification == 'satisfied' }}\n    runs-on: ubuntu-latest\n    permissions:\n      contents: write",
            "    if: ${{ needs.eligibility.outputs.qualification == 'satisfied' }}\n    runs-on: ubuntu-latest\n    permissions:\n      contents: write",
        );
        assert_ne!(dynamic, GATED);
        let report =
            Fixture::new(&[("release.yml", &dynamic)])?.graph(&[("no_publish", "true")])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        assert_eq!(node(&report, "#publish-release")?.authority, MutationAuthority::NotProven);
        Ok(())
    }

    #[test]
    fn inherited_secrets_in_a_reusable_call_are_rejected() -> Result<()> {
        let caller = r#"
on:
  workflow_dispatch:
    inputs:
      no_publish:
        type: boolean
        default: true
permissions:
  contents: read
jobs:
  package:
    uses: ./.github/workflows/package.yml
    secrets: inherit
    with:
      push: false
"#;
        let called = r#"
on:
  workflow_call:
    inputs:
      push:
        type: boolean
        default: false
jobs:
  image:
    if: ${{ inputs.push }}
    runs-on: ubuntu-latest
    steps:
      - run: docker push example/image
  stage:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/upload-artifact@v4
"#;
        let fixture = Fixture::new(&[("release.yml", caller), ("package.yml", called)])?;
        let report = fixture.graph(&[])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        assert!(node(&report, "#package")?.grants.contains(&"secrets: inherit".to_string()));
        // The called workflow is walked with the caller's bound inputs.
        let image = node(&report, "package.yml#image")?;
        assert_eq!(image.reach, Reach::Unreachable);
        assert_eq!(image.authority, MutationAuthority::PublicMutationUnreachable);
        assert_eq!(
            node(&report, "package.yml#stage")?.authority,
            MutationAuthority::CandidateEvidenceWrite
        );
        assert_eq!(report.workflow_sha256.len(), 2);

        // Without `secrets: inherit` the same graph is green.
        let named = caller.replace("    secrets: inherit\n", "");
        let fixture = Fixture::new(&[("release.yml", &named), ("package.yml", called)])?;
        assert_eq!(fixture.graph(&[])?.verdict, Verdict::NoReachablePublicAuthority);
        Ok(())
    }

    #[test]
    fn artifact_upload_is_evidence_not_publication() -> Result<()> {
        let report = Fixture::new(&[("release.yml", GATED)])?.graph(&[("no_publish", "true")])?;
        let build = node(&report, "#build")?;
        assert!(build.grants.is_empty() && build.mutations.is_empty());
        assert_eq!(build.evidence_writes, vec!["uses: actions/upload-artifact".to_string()]);
        Ok(())
    }

    #[test]
    fn missing_permissions_and_bad_bindings_fail_closed() -> Result<()> {
        let no_perms = GATED.replace("permissions:\n  contents: read\njobs:", "jobs:");
        assert_ne!(no_perms, GATED);
        let report =
            Fixture::new(&[("release.yml", &no_perms)])?.graph(&[("no_publish", "true")])?;
        assert_eq!(report.verdict, Verdict::NotGreen);
        assert_eq!(node(&report, "#build")?.authority, MutationAuthority::NotProven);

        let fixture = Fixture::new(&[("release.yml", GATED)])?;
        assert!(fixture.graph(&[("no_pubish", "true")]).is_err(), "typo must not bind");
        assert!(fixture.graph(&[("no_publish", "yes")]).is_err(), "boolean must be exact");
        Ok(())
    }

    const HEADER: &str = "name: Release
on:
  workflow_dispatch:
    inputs:
      no_publish:
        type: boolean
        default: true
permissions:
  contents: read
";

    fn rehearsal(body: &str) -> Result<Report> {
        let fixture = Fixture::new(&[("release.yml", &format!("{HEADER}{body}"))])?;
        fixture.graph(&[("no_publish", "true")])
    }

    /// Each body hides publication authority in a form the graph must see.
    /// Any of them coming back green is a false green.
    #[test]
    fn hidden_authority_is_never_green() -> Result<()> {
        let cases: &[(&str, &str)] = &[
            (
                "workflow-level env secret",
                "env:\n  NPM_TOKEN: ${{ secrets.NPM_TOKEN }}\njobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh}]\n",
            ),
            (
                "container credentials",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    container:\n      image: ghcr.io/o/i\n      credentials: {username: u, password: '${{ secrets.GHCR }}'}\n    steps: [{run: ./finish.sh}]\n",
            ),
            (
                "service env secret",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    services:\n      s: {image: redis, env: {T: '${{ secrets.T }}'}}\n    steps: [{run: ./finish.sh}]\n",
            ),
            (
                "upper-case secrets context",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, env: {T: '${{ SECRETS.NPM_TOKEN }}'}}]\n",
            ),
            (
                "whole secrets context",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, env: {ALL: '${{ toJSON(secrets) }}'}}]\n",
            ),
            (
                "secrets wildcard",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, env: {ALL: \"${{ join(secrets.*, ',') }}\"}}]\n",
            ),
            (
                "block-scalar if is a non-empty string",
                "jobs:\n  p:\n    if: |\n      ${{ inputs.no_publish == false }}\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n",
            ),
            (
                "mixed if keeps its status function",
                "jobs:\n  a:\n    if: ${{ false }}\n    runs-on: ubuntu-latest\n    steps: [{run: 'true'}]\n  p:\n    needs: a\n    if: ${{ always() }} && ${{ true }}\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n",
            ),
            (
                "write-all",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    permissions: write-all\n    steps: [{run: ./finish.sh}]\n",
            ),
            (
                "unreadable permissions",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    permissions:\n    steps: [{run: ./finish.sh}]\n",
            ),
            (
                "publisher environment",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    environment: crates-io\n    steps: [{run: ./finish.sh}]\n",
            ),
            (
                "dynamic secret index",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, env: {T: \"${{ secrets[format('{0}', 'NPM')] }}\"}}]\n",
            ),
            (
                "brace escape in a format string",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, env: {T: \"${{ format('{{\\\"t\\\":\\\"{0}\\\"}}', secrets.NPM_TOKEN) }}\"}}]\n",
            ),
            (
                "brace escape around the whole secrets context",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, env: {T: \"${{ format('{{{0}}}', toJSON(secrets)) }}\"}}]\n",
            ),
            (
                "secret in a step shell",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, shell: 'env T=${{ secrets.NPM_TOKEN }} bash {0}'}]\n",
            ),
            (
                "dry run then real publish",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: cargo publish --dry-run && cargo publish}]\n",
            ),
            (
                "always() overrides a skipped need",
                "jobs:\n  a:\n    if: ${{ inputs.no_publish == false }}\n    runs-on: ubuntu-latest\n    steps: [{run: 'true'}]\n  p:\n    needs: a\n    if: ${{ always() }}\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n",
            ),
            (
                "remote reusable workflow",
                "jobs:\n  p:\n    uses: other/repo/.github/workflows/publish.yml@v1\n",
            ),
        ];
        for (name, body) in cases {
            let report = rehearsal(body)?;
            assert_eq!(report.verdict, Verdict::NotGreen, "{name}: {report:#?}");
        }
        Ok(())
    }

    /// Controls: the same shapes, gated or skipped correctly, stay green, so
    /// the cases above fail for the hidden authority and not the shape.
    #[test]
    fn gated_or_skipped_authority_stays_green() -> Result<()> {
        let cases: &[(&str, &str)] = &[
            (
                "skipped need without a status function",
                "jobs:\n  a:\n    if: ${{ inputs.no_publish == false }}\n    runs-on: ubuntu-latest\n    steps: [{run: 'true'}]\n  p:\n    needs: a\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n",
            ),
            (
                "skipped step holds the secret",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps:\n      - run: ./finish.sh\n      - if: ${{ inputs.no_publish == false }}\n        run: ./publish.sh\n        env: {T: '${{ secrets.NPM_TOKEN }}'}\n",
            ),
            (
                "exact whole-value if",
                "jobs:\n  p:\n    if: ${{ inputs.no_publish == false }}\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n",
            ),
            (
                "block-scalar if without a status function after a skipped need",
                "jobs:\n  a:\n    if: ${{ false }}\n    runs-on: ubuntu-latest\n    steps: [{run: 'true'}]\n  p:\n    needs: a\n    if: |\n      ${{ true }}\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n",
            ),
            (
                "the word secrets inside a string literal",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: ./finish.sh, env: {H: \"${{ hashFiles('docs/secrets/**') }}\"}}]\n",
            ),
            (
                "blank and null if after a skipped need",
                "jobs:\n  a:\n    if: ${{ false }}\n    runs-on: ubuntu-latest\n    steps: [{run: 'true'}]\n  p:\n    needs: a\n    if: ''\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n  q:\n    needs: a\n    if:\n    runs-on: ubuntu-latest\n    permissions: {contents: write}\n    steps: [{run: gh release create v1}]\n",
            ),
            (
                "dry run only",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{run: cargo publish --dry-run}]\n",
            ),
            (
                "read-all and GITHUB_TOKEN",
                "jobs:\n  p:\n    runs-on: ubuntu-latest\n    permissions: read-all\n    steps: [{run: ./finish.sh, env: {T: '${{ secrets.GITHUB_TOKEN }}'}}]\n",
            ),
        ];
        for (name, body) in cases {
            let report = rehearsal(body)?;
            assert_eq!(report.verdict, Verdict::NoReachablePublicAuthority, "{name}: {report:#?}");
        }
        Ok(())
    }

    #[test]
    fn other_triggers_in_any_form_are_refused() -> Result<()> {
        for on in ["on: [push, workflow_dispatch]\n", "on:\n  push:\n  workflow_dispatch:\n"] {
            let body = format!(
                "name: R\n{on}permissions: {{}}\njobs:\n  p:\n    runs-on: ubuntu-latest\n    steps: [{{run: 'true'}}]\n"
            );
            let fixture = Fixture::new(&[("release.yml", &body)])?;
            assert!(fixture.graph(&[]).is_err(), "{on}");
        }
        let fixture = Fixture::new(&[(
            "release.yml",
            &format!(
                "{HEADER}jobs:\n  true:\n    runs-on: ubuntu-latest\n    permissions: write-all\n    steps: [{{run: 'true'}}]\n"
            ),
        )])?;
        assert!(fixture.graph(&[("no_publish", "true")]).is_err(), "non-string job id");
        Ok(())
    }

    #[test]
    fn expression_evaluator_is_three_valued() -> Result<()> {
        let inputs: BTreeMap<String, Val> =
            [("flag".to_string(), Val::Bool(true)), ("tag".to_string(), Val::Str("V1".into()))]
                .into();
        let event: BTreeMap<String, Val> = [("flag".to_string(), Val::Str("true".into()))].into();
        let eval = |s: &str| -> Result<(Option<bool>, bool)> {
            evaluate_condition(Some(&Value::String(s.to_string())), &inputs, &event)
        };
        assert_eq!(eval("${{ inputs.flag }}")?, (Some(true), false));
        assert_eq!(eval("!inputs.flag")?, (Some(false), false));
        assert_eq!(eval("github.event.inputs.flag == 'true'")?, (Some(true), false));
        assert_eq!(eval("inputs.tag == 'v1'")?, (Some(true), false), "case-insensitive");
        assert_eq!(eval("needs.a.outputs.b == 'x' && !inputs.flag")?, (Some(false), false));
        assert_eq!(eval("needs.a.outputs.b == 'x' || inputs.flag")?, (None, false));
        assert_eq!(eval("always() && inputs.flag")?, (Some(true), true));
        assert_eq!(eval("SUCCESS() || true")?, (None, true), "status functions are found");
        assert_eq!(eval("contains(inputs.tag, '-')")?, (None, false));
        assert!(eval("inputs.flag ==").is_err());
        Ok(())
    }

    #[test]
    fn actual_release_workflow_graph_is_deterministic() -> Result<()> {
        // The verdict on the real workflow is recorded by the release owners
        // (#9420); here the graph must build and be stable.
        let root = crate::utils::project_root()?;
        let bound: BTreeMap<String, String> = BTreeMap::new();
        let first = build(&root, ".github/workflows/release.yml", &bound)?;
        let second = build(&root, ".github/workflows/release.yml", &bound)?;
        assert!(!first.nodes.is_empty());
        assert_eq!(serde_json::to_string(&first)?, serde_json::to_string(&second)?);
        Ok(())
    }
}
