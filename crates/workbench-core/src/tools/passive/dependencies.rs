//! Offline dependency review for locally supplied npm package inventories.
//! The embedded sample is selective and dated. Each GHSA entry uses stable
//! release intervals [lower, upper), with inclusive patch bounds converted
//! to the next patch. No match is not a security guarantee. Prereleases,
//! missing versions and constraints are explicitly marked unknown.

use super::Severity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

pub type Release = [u32; 3];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Advisory {
    pub package: String,
    pub cve: String,
    pub ghsa: String,
    pub severity: Severity,
    pub summary: String,
    pub ranges: Vec<(Release, Release)>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Catalog {
    pub reviewed: String,
    pub source: String,
    pub entries: Vec<Advisory>,
}

pub static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("advisories.json")).expect("validated advisory catalog")
});

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Assessment {
    UnknownVersion,
    OutsideCatalog,
    NoListedMatch,
    Affected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub package: String,
    pub version: Option<String>,
    pub assessment: Assessment,
    pub advisories: Vec<Advisory>,
}

fn release(version: &str) -> Option<Release> {
    let v = version.strip_prefix('v').unwrap_or(version);
    let mut parts = v.split('.');
    let mut result = [0; 3];
    for component in &mut result {
        let s = parts.next()?;
        if (s.starts_with('0') && s.len() > 1) || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *component = s.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

/// Use the npm package name, e.g. angular for AngularJS, @angular/core
/// for Angular, or react-dom for the React renderer.
pub fn review(package: &str, version: Option<&str>) -> Review {
    let mut advisories = vec![];
    let mut assessment = Assessment::OutsideCatalog;
    let parsed = version.and_then(release);
    for a in CATALOG.entries.iter().filter(|a| a.package == package) {
        let Some(v) = parsed else {
            assessment = Assessment::UnknownVersion;
            break;
        };
        if a.ranges.iter().any(|&(low, high)| (low..high).contains(&v)) {
            advisories.push(a.clone());
            assessment = Assessment::Affected;
        } else if advisories.is_empty() {
            assessment = Assessment::NoListedMatch;
        }
    }
    Review {
        package: package.into(),
        version: version.map(str::to_owned),
        assessment,
        advisories,
    }
}

#[derive(Deserialize)]
struct Lock {
    #[serde(rename = "lockfileVersion")]
    version: u32,
    packages: BTreeMap<String, Package>,
}

#[derive(Deserialize)]
struct Package {
    name: Option<String>,
    version: Option<String>,
}

/// Review an npm v2/v3 lockfile, including nested installations and aliases.
/// Uncatalogued packages are included to make coverage explicit.
pub fn review_lockfile(text: &str) -> Result<Vec<Review>, String> {
    if text.len() > 8 * 1024 * 1024 {
        return Err("lockfile exceeds 8 MiB".into());
    }
    let lock: Lock =
        serde_json::from_str(text).map_err(|e| format!("invalid npm v2/v3 lockfile: {e}"))?;
    if !matches!(lock.version, 2 | 3) {
        return Err("expected npm lockfileVersion 2 or 3".into());
    }
    let mut pairs = BTreeSet::new();
    for (path, p) in lock.packages {
        let Some((_, suffix)) = path.rsplit_once("node_modules/") else {
            continue;
        };
        let name = p.name.unwrap_or_else(|| suffix.to_owned());
        pairs.insert((name, p.version));
    }
    Ok(pairs
        .into_iter()
        .map(|(name, v)| review(&name, v.as_deref()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_and_patch_boundaries() {
        let mut ids = BTreeSet::new();
        let fmt = |[a, b, c]: Release| format!("{a}.{b}.{c}");
        for a in &CATALOG.entries {
            assert!(ids.insert(&a.cve));
            assert!(a.cve.starts_with("CVE-") && a.ghsa.starts_with("GHSA-"));
            for &(low, high) in &a.ranges {
                assert!(low < high);
                assert!(review(&a.package, Some(&fmt(low))).advisories.contains(a));
                assert!(!review(&a.package, Some(&fmt(high))).advisories.contains(a));
            }
        }
        assert_eq!(review("jquery", Some("3.4.1")).advisories.len(), 2);
        assert_eq!(
            review("jquery", Some("3.5.0")).assessment,
            Assessment::NoListedMatch
        );
        assert_eq!(
            review("dompurify", Some("2.5.1")).assessment,
            Assessment::NoListedMatch
        );
        assert_eq!(
            review("react", Some("16.0.0")).assessment,
            Assessment::OutsideCatalog
        );
    }

    #[test]
    fn unpinned_and_unsupported_versions_are_uncertain() {
        for version in [
            None,
            Some("^1.0.0"),
            Some("3.5.0-alpha"),
            Some("3.5"),
            Some("003.1.1"),
        ] {
            let item = review("jquery", version);
            assert_eq!(item.assessment, Assessment::UnknownVersion);
            assert!(item.advisories.is_empty());
        }
    }

    #[test]
    fn nested_and_aliased_local_packages() {
        let rows = review_lockfile(
            r#"{"lockfileVersion":3,"packages":{
            "":{"name":"root"},
            "node_modules/jquery":{"version":"3.5.0"},
            "node_modules/a/node_modules/jquery":{"version":"3.5.0"},
            "node_modules/alias":{"name":"jquery","version":"3.4.1"},
            "node_modules/@angular/core":{}
        }}"#,
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].assessment, Assessment::UnknownVersion);
        assert_eq!(rows[1].assessment, Assessment::Affected);
        assert_eq!(rows[2].assessment, Assessment::NoListedMatch);
    }
}
