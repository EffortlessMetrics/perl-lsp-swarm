//! Keep the product's docs.rs entry on the public package, not the implementation crate.
//!
//! `server.documentation_url` in `policy/product-identity.toml` owns the destination.
//! This module checks the maintained projections of it: the package manifest, the docs.rs
//! badges on the two project front doors, the facade's landing page, and the library's
//! link back to the product. Ordinary links to the library's own API docs are allowed.

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use regex::Regex;
use std::fs;
use std::path::Path;

/// Pages whose docs.rs badge stands for the product as a whole.
const FRONT_DOORS: [&str; 2] = ["README.md", "vscode-extension/README.md"];

/// The include that makes the package README the docs.rs landing page.
const README_INCLUDE: &str = "#![doc = include_str!(\"../README.md\")]";

pub(super) struct DocumentationIdentity<'a> {
    pub(super) documentation_url: &'a str,
    pub(super) cargo_package: &'a str,
    pub(super) package_manifest: &'a Path,
    pub(super) implementation_manifest: &'a Path,
    pub(super) public_repository_url: &'a str,
}

pub(super) fn validate(
    repo_root: &Path,
    identity: &DocumentationIdentity<'_>,
    manifest: &toml::Value,
) -> Result<()> {
    let expected = format!("https://docs.rs/{}", identity.cargo_package);
    if identity.documentation_url != expected {
        bail!(
            "server.documentation_url drifted: found {:?}, expected {expected:?}",
            identity.documentation_url
        );
    }

    validate_manifest(manifest, identity.documentation_url)?;
    for page in FRONT_DOORS {
        validate_badges(page, &read(repo_root, Path::new(page))?, identity.cargo_package)?;
    }

    let package_dir = parent(identity.package_manifest)?;
    let crate_root = read(repo_root, &package_dir.join("src/lib.rs"))?;
    if !crate_root.lines().any(|line| line.trim() == README_INCLUDE) {
        bail!(
            "{}/src/lib.rs must publish the package README as its landing page with `{README_INCLUDE}`",
            package_dir.display()
        );
    }
    let readme_path = package_dir.join("README.md");
    validate_landing_page_links(
        repo_root,
        &readme_path,
        &read(repo_root, &readme_path)?,
        identity.public_repository_url,
    )?;

    let library_root = parent(identity.implementation_manifest)?.join("src/lib.rs");
    let back_link = format!("]({})", identity.documentation_url);
    let links_back = read(repo_root, &library_root)?
        .lines()
        .any(|line| line.starts_with("//!") && line.contains(&back_link));
    if !links_back {
        bail!(
            "{} crate documentation must link to the product documentation at {}",
            library_root.display(),
            identity.documentation_url
        );
    }
    Ok(())
}

fn validate_manifest(manifest: &toml::Value, documentation_url: &str) -> Result<()> {
    let package = manifest.get("package");
    let field = |name: &str| package.and_then(|package| package.get(name));

    let documentation = field("documentation").and_then(toml::Value::as_str);
    if documentation != Some(documentation_url) {
        bail!(
            "primary server package documentation drifted: found {documentation:?}, expected {documentation_url:?}"
        );
    }
    let readme = field("readme").and_then(toml::Value::as_str);
    if readme != Some("README.md") {
        bail!("primary server package readme must be \"README.md\"; found {readme:?}");
    }
    let packages_readme = field("include")
        .and_then(toml::Value::as_array)
        .is_some_and(|include| include.iter().any(|entry| entry.as_str() == Some("README.md")));
    if !packages_readme {
        bail!("primary server package include list must contain \"README.md\"");
    }
    Ok(())
}

/// Every docs.rs badge on a front door must show and open the product package.
fn validate_badges(page: &str, text: &str, package: &str) -> Result<()> {
    let linked_badge = Regex::new(concat!(
        r#"\[!\[[^\]]*\]\(https://docs\.rs/([^/)\s]+)/badge\.svg\)\]\(([^)\s]+)\)"#,
        r#"|<a href="([^"]+)"><img src="https://docs\.rs/([^/"]+)/badge\.svg""#,
    ))
    .wrap_err("compiling the docs.rs badge pattern")?;
    let expected_target = format!("https://docs.rs/{package}");

    let mut linked = 0;
    for captures in linked_badge.captures_iter(text) {
        let group = |markdown: usize, html: usize| {
            captures.get(markdown).or_else(|| captures.get(html)).map_or("", |found| found.as_str())
        };
        let image = group(1, 4);
        let target = group(2, 3);
        if image != package || target.trim_end_matches('/') != expected_target {
            bail!(
                "{page} docs.rs badge must show and open {package:?}; it shows {image:?} and opens {target:?}"
            );
        }
        linked += 1;
    }

    let images = text.match_indices("https://docs.rs/").filter(|(start, prefix)| {
        text[start + prefix.len()..]
            .split_once('/')
            .is_some_and(|(_, rest)| rest.starts_with("badge.svg"))
    });
    if linked == 0 || images.count() != linked {
        bail!("{page} must have a docs.rs badge for {package:?}, and every one must be a link");
    }
    Ok(())
}

/// The landing page renders outside the repository, on docs.rs and crates.io, so links must
/// be absolute, and links into the public repository must name files that this tree ships.
fn validate_landing_page_links(
    repo_root: &Path,
    readme_path: &Path,
    text: &str,
    public_repository_url: &str,
) -> Result<()> {
    let link = Regex::new(r"\]\(([^)\s]+)\)").wrap_err("compiling the Markdown link pattern")?;
    let repository_file = format!("{public_repository_url}/blob/master/");

    for captures in link.captures_iter(text) {
        let target = &captures[1];
        if target.starts_with('#') {
            continue;
        }
        if !target.starts_with("https://") {
            bail!(
                "{} link {target:?} must be absolute to work on docs.rs and crates.io",
                readme_path.display()
            );
        }
        if let Some(file) = target.strip_prefix(&repository_file) {
            let file = file.split('#').next().unwrap_or(file);
            if !repo_root.join(file).is_file() {
                bail!("{} links to missing repository file {file:?}", readme_path.display());
            }
        }
    }
    Ok(())
}

fn parent(manifest: &Path) -> Result<&Path> {
    manifest.parent().ok_or_else(|| eyre!("manifest path {} has no parent", manifest.display()))
}

fn read(repo_root: &Path, relative: &Path) -> Result<String> {
    let path = repo_root.join(relative);
    fs::read_to_string(&path)
        .wrap_err_with(|| format!("reading documentation surface {}", path.display()))
}
