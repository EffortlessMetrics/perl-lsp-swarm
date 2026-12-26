//! Schema and structural validation for the committed activation inventory
//! artifact and its hand-maintained override ledger (#9204).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde_json::Value;

use super::derive;
use super::model::{
    ActivationClass, ActivationError, ActivationInventory, ActivationRow, INVENTORY_PATH,
    RegistrationState, SCHEMA_PATH,
};
use super::overrides;

/// Load, schema-validate, and structurally check the committed inventory,
/// then structurally check the override ledger against a fresh derivation.
pub fn validate(root: &Path) -> Result<ActivationInventory, ActivationError> {
    let bytes = fs::read(root.join(INVENTORY_PATH))
        .map_err(|error| ActivationError::new(format!("{INVENTORY_PATH}: cannot read: {error}")))?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
        ActivationError::new(format!("{INVENTORY_PATH}: invalid JSON: {error}"))
    })?;
    let inventory = validate_inventory_value(root, &value)?;

    let derived = derive::derived_class_index(root)?;
    let overrides_file = overrides::load(root)?;
    let violations = overrides::validate(root, &overrides_file, &derived);
    ActivationError::from_violations(violations)?;

    Ok(inventory)
}

/// Validate an in-memory JSON document against schema plus row-level
/// consistency rules. Does not validate the override ledger; use
/// [`validate`] for the full committed-state check.
pub fn validate_inventory_value(
    root: &Path,
    value: &Value,
) -> Result<ActivationInventory, ActivationError> {
    let schema_text = fs::read_to_string(root.join(SCHEMA_PATH))
        .map_err(|error| ActivationError::new(format!("{SCHEMA_PATH}: cannot read: {error}")))?;
    let schema: Value = serde_json::from_str(&schema_text)
        .map_err(|error| ActivationError::new(format!("{SCHEMA_PATH}: invalid JSON: {error}")))?;

    let mut violations = Vec::new();
    violations.extend(schema_violations(&schema, value)?);
    check_raw_rows(value, &mut violations);

    // Always attempt typed decode so structural checks below can run even
    // when the row above has schema or raw-check defects (e.g. an empty
    // string, or unsorted rows) that decode itself tolerates. Only a
    // genuine decode failure (e.g. an enum string with no matching variant)
    // short-circuits, and even then every violation collected so far is
    // still reported together with the decode failure.
    let inventory: ActivationInventory = match serde_json::from_value(value.clone()) {
        Ok(inventory) => inventory,
        Err(error) => {
            violations.push(format!("{INVENTORY_PATH}: typed decode failed: {error}"));
            return Err(ActivationError::many(&violations));
        }
    };

    validate_rows(root, &inventory, &mut violations);
    ActivationError::from_violations(violations)?;

    Ok(inventory)
}

/// Validate a document against the committed JSON Schema.
fn schema_violations(schema: &Value, value: &Value) -> Result<Vec<String>, ActivationError> {
    let validator = jsonschema::validator_for(schema)
        .map_err(|error| ActivationError::new(format!("{SCHEMA_PATH}: invalid schema: {error}")))?;
    Ok(validator.iter_errors(value).map(|error| format!("schema: {error}")).collect())
}

/// Checks that must run on the raw JSON before typed decode, because an
/// unknown `class` string would otherwise make `serde` decode fail hard
/// before we can report the specific rule violated.
fn check_raw_rows(value: &Value, violations: &mut Vec<String>) {
    let Some(rows) = value.get("rows").and_then(Value::as_array) else {
        violations.push("rows: missing or not an array".to_string());
        return;
    };
    let mut seen = BTreeSet::new();
    let mut previous: Option<&str> = None;
    for row in rows {
        let surface_id = row.get("surface_id").and_then(Value::as_str).unwrap_or("<missing>");
        if !seen.insert(surface_id) {
            violations.push(format!("duplicate surface id `{surface_id}`"));
        }
        let class = row.get("class").and_then(Value::as_str).unwrap_or("<missing>");
        if ActivationClass::from_str(class).is_none() {
            violations.push(format!("row `{surface_id}`: unknown activation class `{class}`"));
        }
        if let Some(previous_id) = previous
            && previous_id > surface_id
        {
            violations.push(format!(
                "rows are not sorted by surface id (`{previous_id}` before `{surface_id}`)"
            ));
        }
        previous = Some(surface_id);
    }
}

/// Keep at most one parsed document per shared authority in a validation.
#[derive(Default)]
struct NamedAuthorities {
    features: Option<ParsedDocument<toml::Value>>,
    gates: Option<ParsedDocument<serde_yaml_ng::Value>>,
}

struct ParsedDocument<T> {
    source: String,
    value: Option<T>,
}

/// The caller rereads the file for each reference. Reuse a parse only for
/// identical bytes, including a failed parse, until the document changes.
fn current_document<T>(
    slot: &mut Option<ParsedDocument<T>>,
    source: String,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Option<&T> {
    if slot.as_ref().is_none_or(|doc| doc.source != source) {
        let value = parse(&source);
        *slot = Some(ParsedDocument { source, value });
    }
    slot.as_ref()?.value.as_ref()
}

/// Check every row's authority, consumer, and proof-reference paths, then
/// its class rules.
///
/// Violations accumulate rather than short-circuiting: a reader fixing a
/// ledger wants every problem at once, not one per run.
fn validate_rows(root: &Path, inventory: &ActivationInventory, violations: &mut Vec<String>) {
    let mut authorities = NamedAuthorities::default();
    for row in &inventory.rows {
        let mut check = |label: &str, value: &str| {
            check_authority_path(root, &row.surface_id, label, value, &mut authorities, violations);
        };
        check("class_authority.authority", &row.class_authority.authority);
        check("semantic_authority", &row.semantic_authority);
        check("publication.authority", &row.publication.authority);
        if let Some(authority) = &row.registration.authority {
            check("registration.authority", authority);
        }
        if let Some(authority) = &row.maturity_authority {
            check("maturity_authority", authority);
        }
        // A consumer or proof reference that names a repository path must
        // resolve. These are the fields a downstream reader would dereference,
        // so a stale one is a false pointer, not a cosmetic defect. Values
        // without a `/` are package or harness names, not paths, and are left
        // to their own authority.
        for consumer in &row.consumers {
            if consumer.contains('/') {
                check("consumers", consumer);
            }
        }
        for proof in &row.proof_references {
            if proof.id.contains('/') {
                check("proof_references", &proof.id);
            }
        }
        validate_class_rules(row, violations);
    }
}

/// The rules a row must satisfy for the class it claims.
///
/// These restate in Rust what the JSON Schema enforces for external
/// consumers, so a failure reads as a named rule instead of a raw schema
/// error path. Neither surface is redundant: proving only one would let the
/// other rot silently.
fn validate_class_rules(row: &ActivationRow, violations: &mut Vec<String>) {
    if row.owner.trim().is_empty() {
        violations.push(format!("row `{}`: requires a non-blank owner", row.surface_id));
    }
    // `established` asserts the surface is actually wired into its consuming
    // mechanism. Without an authority naming where, the claim is unfalsifiable
    // by the reader it exists for. The schema encodes the same rule for
    // external consumers; this restates it so the failure reads as a rule
    // rather than as a raw schema error.
    if row.registration.state == RegistrationState::Established
        && row.registration.authority.as_deref().map(str::trim).unwrap_or("").is_empty()
    {
        violations.push(format!(
            "row `{}`: established registration requires an authority naming where it is registered",
            row.surface_id
        ));
    }
    if row.class == ActivationClass::Product {
        // `unowned` is the closed token a derivation records when its
        // authority declares no owner. A product surface with no owner is a
        // contradiction, so the token is admissible on other classes and not
        // on this one.
        if row.owner == derive::UNOWNED {
            violations.push(format!(
                "row `{}`: product row requires a real owner, not `{}`",
                row.surface_id,
                derive::UNOWNED
            ));
        }
        if row.semantic_authority.trim().is_empty() {
            violations.push(format!(
                "row `{}`: product row requires a semantic authority",
                row.surface_id
            ));
        }
        if row.consumers.is_empty() {
            violations.push(format!(
                "row `{}`: product row requires at least one consumer",
                row.surface_id
            ));
        }
    }
    // Presence is not the requirement here either: a retirement plan needs a
    // nameable owner and a stateable boundary. The schema enforces the same
    // rule with a non-whitespace pattern; this gives the failure a message
    // naming the rule instead of a raw pattern mismatch.
    let retirement_stated = row
        .retirement
        .as_ref()
        .is_some_and(|plan| !plan.owner.trim().is_empty() && !plan.boundary.trim().is_empty());
    if row.class == ActivationClass::CompatibilityShim {
        if !retirement_stated {
            violations.push(format!(
                "row `{}`: compatibility shim requires a retirement owner and boundary",
                row.surface_id
            ));
        }
    } else if row.retirement.is_some() {
        // The model documents retirement as required *iff* the class is
        // compatibility_shim, and only enforcing one direction made the "iff"
        // false: a product or lab row could state a retirement plan that no
        // class contract owns and no reader is required to honour.
        violations.push(format!(
            "row `{}`: only a compatibility shim may carry a retirement plan (class is `{}`)",
            row.surface_id,
            row.class.as_str()
        ));
    }
}

/// Check that an authority reference resolves inside the repository.
///
/// The path is constrained before it is probed, because `Path::join`
/// discards its root for an absolute path and a `..` component climbs out of
/// the tree — either would let the host filesystem answer a question about
/// this repository.
fn check_authority_path(
    root: &Path,
    surface_id: &str,
    label: &str,
    value: &str,
    authorities: &mut NamedAuthorities,
    violations: &mut Vec<String>,
) {
    let mut parts = value.splitn(2, '#');
    let path_part = parts.next().unwrap_or(value);
    let fragment = parts.next();
    if !is_repository_relative(path_part) {
        violations.push(format!(
            "row `{surface_id}`: authority path `{path_part}` referenced by {label} is not \
             repository-relative (`{value}`)"
        ));
        return;
    }
    // An empty path is already rejected above as non-repository-relative, so
    // only existence remains to check here.
    if !root.join(path_part).exists() {
        violations.push(format!(
            "row `{surface_id}`: missing authority path `{path_part}` referenced by {label} (`{value}`)"
        ));
        return;
    }
    if let Some(fragment) = fragment
        && !authority_fragment_exists(root, path_part, fragment, authorities)
    {
        violations.push(format!(
            "row `{surface_id}`: missing authority fragment `{fragment}` in `{path_part}` referenced by {label} (`{value}`)"
        ));
    }
}

/// An authority reference must name a path inside the repository.
///
/// `Path::join` silently discards `root` for an absolute path, and a `..`
/// component climbs out of it, so an unconstrained check would consult the
/// host filesystem: `/etc/hostname` would "exist" and a dangling in-repository
/// reference could be masked by a file outside the tree. Only `Normal`
/// components are admissible.
///
/// This constrains the *reference*, not the resolution: a `Normal`-only path
/// is still resolved through symlinks by `Path::exists`. The repository has
/// one tracked symlink and it points inside the tree, so nothing escapes
/// today; a tracked symlink out of the tree would be the gap, and it is the
/// symlink that would need policing, not this predicate.
pub(crate) fn is_repository_relative(path: &str) -> bool {
    !path.is_empty()
        && std::path::Path::new(path)
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// Whether an `authority#fragment` reference resolves to a real key.
///
/// A path that exists proves the file is there; only the fragment proves the
/// authority actually says the thing the row cites it for.
fn authority_fragment_exists(
    root: &Path,
    path: &str,
    fragment: &str,
    authorities: &mut NamedAuthorities,
) -> bool {
    let Ok(text) = fs::read_to_string(root.join(path)) else {
        return false;
    };
    if path == derive::FEATURES_TOML {
        return current_document(&mut authorities.features, text, |input| {
            toml::from_str(input).ok()
        })
        .and_then(|value| value.get("feature")?.as_array())
        .is_some_and(|rows| {
            rows.iter().any(|row| row.get("id").and_then(toml::Value::as_str) == Some(fragment))
        });
    }
    if path == derive::GATE_POLICY_YAML {
        return current_document(&mut authorities.gates, text, |input| {
            serde_yaml_ng::from_str(input).ok()
        })
        .and_then(|value| value.get("gates")?.as_sequence())
        .is_some_and(|rows| {
            rows.iter()
                .any(|row| row.get("name").and_then(serde_yaml_ng::Value::as_str) == Some(fragment))
        });
    }
    let Ok(document) = toml::from_str::<toml::Value>(&text) else {
        return false;
    };
    if path.ends_with("Cargo.toml")
        && let Some((section, name)) = fragment.split_once('.')
    {
        match section {
            "bench" => {
                return document.get("bench").and_then(toml::Value::as_array).is_some_and(|rows| {
                    rows.iter()
                        .any(|row| row.get("name").and_then(toml::Value::as_str) == Some(name))
                });
            }
            "features" => {
                return document
                    .get("features")
                    .and_then(toml::Value::as_table)
                    .is_some_and(|features| features.contains_key(name));
            }
            _ => {}
        }
    }
    let mut current = &document;
    for component in fragment.split('.') {
        let Some(next) = current.get(component) else {
            return false;
        };
        current = next;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_document_reuses_its_parse() -> Result<(), String> {
        let mut calls = 0;
        let mut slot = None;
        for (input, expected, count) in [
            ("a", Some("a"), 1),
            ("a", Some("a"), 1),
            ("?", None, 2),
            ("?", None, 2),
            ("b", Some("b"), 3),
            ("a", Some("a"), 4),
        ] {
            let value = current_document(&mut slot, input.to_owned(), |s| {
                calls += 1;
                (s != "?").then(|| s.to_owned())
            });
            if value.map(String::as_str) != expected || calls != count {
                return Err(format!("unexpected parse for {input}: {value:?} after {calls} calls"));
            }
        }
        Ok(())
    }

    #[test]
    fn authority_fragments_follow_file_bytes_and_read_errors() -> std::io::Result<()> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join(".ci"))?;
        let mut authorities = NamedAuthorities::default();
        for (path, first, second) in [
            (derive::FEATURES_TOML, "[[feature]]\nid = 'first'\n", "[[feature]]\nid = 'other'\n"),
            (derive::GATE_POLICY_YAML, "gates:\n  - name: first\n", "gates:\n  - name: other\n"),
        ] {
            let file = root.path().join(path);
            let mut exists =
                |key| authority_fragment_exists(root.path(), path, key, &mut authorities);
            fs::write(&file, first)?;
            if !exists("first") || exists("other") || !exists("first") {
                return Err(std::io::Error::other("fragment mismatch on repeated reads"));
            }
            fs::write(&file, second)?;
            if exists("first") || !exists("other") {
                return Err(std::io::Error::other("stale fragment survived a same-length edit"));
            }
            fs::write(&file, "[")?;
            if exists("other") {
                return Err(std::io::Error::other("invalid document supplied a fragment"));
            }
            fs::write(&file, first)?;
            if !exists("first") {
                return Err(std::io::Error::other("repaired document was not recognized"));
            }
            fs::remove_file(&file)?;
            if exists("first") {
                return Err(std::io::Error::other("deleted authority supplied a fragment"));
            }
        }
        Ok(())
    }
}
