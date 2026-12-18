use super::*;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Component, PathBuf};
use zip::ZipArchive;

const MAX_ARCHIVE: usize = 2 * 1024 * 1024;
const MAX_MANIFEST: usize = 16 * 1024;
const MAX_ENTRIES: usize = 8;
const MANIFEST: &str = "manifest.json";

fn bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit {
        return Err("package file too large".into());
    }
    Ok(bytes)
}
fn read_file(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    if !fs::symlink_metadata(path)
        .map_err(|e| e.to_string())?
        .is_file()
    {
        return Err("expected regular file".into());
    }
    bounded(File::open(path).map_err(|e| e.to_string())?, limit)
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
}

impl Manifest {
    pub fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.id)
            || [&self.name, &self.author, &self.description]
                .iter()
                .any(|s| s.trim().is_empty() || s.len() > 4096 || s.chars().any(char::is_control))
        {
            return Err("invalid plugin metadata".into());
        }
        let mut files = BTreeSet::new();
        if self.entries.is_empty()
            || self.entries.len() > MAX_ENTRIES
            || self.entries.iter().any(|name| {
                !valid_name(name)
                    || !name.ends_with(".rhai")
                    || !files.insert(name.to_ascii_lowercase())
            })
        {
            return Err("invalid or duplicate entry filename".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Package {
    pub(super) manifest: Manifest,
    pub(super) sources: BTreeMap<String, String>,
}

impl Package {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub(super) fn validate(&self) -> Result<(), String> {
        self.manifest.validate()?;
        if self.sources.len() != self.manifest.entries.len()
            || self.manifest.entries.iter().any(|name| {
                self.sources
                    .get(name)
                    .is_none_or(|s| s.len() > script::MAX_SOURCE || s.trim().is_empty())
            })
        {
            return Err("missing or invalid entry source".into());
        }
        Ok(())
    }

    fn load(mut file: impl FnMut(&str, usize) -> Result<Vec<u8>, String>) -> Result<Self, String> {
        let manifest: Manifest =
            serde_json::from_slice(&file(MANIFEST, MAX_MANIFEST)?).map_err(|e| e.to_string())?;
        manifest.validate()?;
        let mut sources = BTreeMap::new();
        for name in &manifest.entries {
            let source =
                String::from_utf8(file(name, script::MAX_SOURCE)?).map_err(|e| e.to_string())?;
            sources.insert(name.clone(), source);
        }
        let package = Self { manifest, sources };
        package.validate()?;
        Ok(package)
    }

    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        if fs::symlink_metadata(path)
            .map_err(|e| e.to_string())?
            .is_dir()
        {
            Self::load(|name, max| read_file(&path.join(name), max))
        } else {
            Self::from_zip(&read_file(path, MAX_ARCHIVE)?)
        }
    }

    pub fn from_zip(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_ARCHIVE {
            return Err("archive too large".into());
        }
        let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
        if archive.len() > MAX_ENTRIES + 1 {
            return Err("too many archive entries".into());
        }
        let mut seen = BTreeSet::new();
        for i in 0..archive.len() {
            let file = archive.by_index(i).map_err(|e| e.to_string())?;
            let name = file.name().map_err(|e| e.to_string())?;
            if !valid_name(&name)
                || !file.is_file()
                || file.is_symlink()
                || !seen.insert(name.to_ascii_lowercase())
            {
                return Err("unsafe archive entry".into());
            }
        }
        Self::load(|name, max| {
            let file = archive.by_name(name).map_err(|e| e.to_string())?;
            if file.size() > max as u64 {
                return Err("archive entry too large".into());
            }
            bounded(file, max)
        })
    }

    /// Directory catalogs hash canonical serialized metadata and sorted sources.
    /// ZIP catalogs always hash the original archive bytes.
    pub fn directory_sha256(&self) -> Result<String, String> {
        Ok(hex::encode(Sha256::digest(
            serde_json::to_vec(self).map_err(|e| e.to_string())?,
        )))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub packages: Vec<CatalogEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogEntry {
    pub id: String,
    pub version: Version,
    pub sha256: String,
    pub path: Option<PathBuf>,
    pub url: Option<String>,
}

impl Catalog {
    pub fn from_json(json: &str) -> Result<Self, String> {
        if json.len() > MAX_ARCHIVE {
            return Err("catalog too large".into());
        }
        let catalog: Self = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let mut seen = BTreeSet::new();
        for item in &catalog.packages {
            item.validate()?;
            if !seen.insert((&item.id, &item.version)) {
                return Err("duplicate catalog entry".into());
            }
        }
        Ok(catalog)
    }
}

impl CatalogEntry {
    fn validate(&self) -> Result<(), String> {
        if !valid_name(&self.id)
            || self.sha256.len() != 64
            || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid catalog identity or checksum".into());
        }
        match (&self.path, &self.url) {
            (Some(p), None)
                if !p.as_os_str().is_empty()
                    && p.components()
                        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)) =>
            {
                Ok(())
            }
            (None, Some(s))
                if url::Url::parse(s).is_ok_and(|u| {
                    u.scheme() == "https"
                        && u.host().is_some()
                        && u.username().is_empty()
                        && u.password().is_none()
                }) =>
            {
                Ok(())
            }
            _ => Err("expected one relative path or HTTPS URL".into()),
        }
    }

    fn identity(&self, package: Package) -> Result<Package, String> {
        if self.id != package.manifest.id || self.version != package.manifest.version {
            return Err("catalog identity mismatch".into());
        }
        Ok(package)
    }
    fn check(&self, hash: &str) -> Result<(), String> {
        if !self.sha256.eq_ignore_ascii_case(hash) {
            return Err("catalog SHA-256 mismatch".into());
        }
        Ok(())
    }

    /// For URL entries the host supplies bytes after obtaining network consent.
    /// Verification precedes decompression and registration.
    pub fn verified_zip(&self, bytes: &[u8]) -> Result<Package, String> {
        self.validate()?;
        if bytes.len() > MAX_ARCHIVE {
            return Err("archive too large".into());
        }
        self.check(&hex::encode(Sha256::digest(bytes)))?;
        self.identity(Package::from_zip(bytes)?)
    }

    pub fn verified_path(&self, root: &Path) -> Result<Package, String> {
        self.validate()?;
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        let path = root
            .join(
                self.path
                    .as_ref()
                    .ok_or("catalog entry requires a download")?,
            )
            .canonicalize()
            .map_err(|e| e.to_string())?;
        if !path.starts_with(&root) {
            return Err("catalog path outside root".into());
        }
        if path.is_dir() {
            let package = Package::from_path(path)?;
            self.check(&package.directory_sha256()?)?;
            self.identity(package)
        } else {
            self.verified_zip(&read_file(&path, MAX_ARCHIVE)?)
        }
    }

    pub fn install(&self, manager: &mut PluginManager, root: &Path) -> Result<(), String> {
        manager.install(self.verified_path(root)?)
    }
}
