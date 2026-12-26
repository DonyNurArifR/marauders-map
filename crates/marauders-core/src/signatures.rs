//! File-backed signature store (PLAN 4.14). Owner: rust-crawl; written for T3.5 by rust-extract.
//!
//! One JSON file per (schema, host) under the configured directory. The file
//! name is the SHA-256 of the length-prefixed schema name and host, so no
//! name from input reaches the path (no traversal, no reserved or over-long
//! names). On Unix the directory is `0700` and files are `0600`. Symlinks are
//! never followed: a symlink at the file's place is ignored on load and
//! replaced, not written through, on save. Writes go to a private temp file
//! that is renamed into place. Loads are capped at [`MAX_FILE_BYTES`]; a file
//! that is too large, does not parse, or names another schema or host is
//! ignored with a `warn` log. Entries never expire.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::extract::fallback::MAX_SIGNATURE_VALUE;
use crate::types::{CacheError, Signature, SignatureStore, Signatures};

/// Largest signature file read or written, in bytes.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;

/// Longest learned text anchor, in characters (4.14).
const MAX_ANCHOR_CHARS: usize = 40;

const FORMAT_VERSION: u32 = 1;

/// Signatures of one schema and host, as stored on disk.
#[derive(Serialize, Deserialize)]
struct OnDisk {
    version: u32,
    schema: String,
    host: String,
    signatures: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize, Default)]
struct Entry {
    #[serde(default)]
    text_anchor: Option<String>,
    #[serde(default)]
    attr_name: Option<String>,
    #[serde(default)]
    attr_value: Option<String>,
}

/// A [`SignatureStore`] that keeps one JSON file per schema and host in `dir`.
#[derive(Debug, Clone)]
pub struct FileSignatureStore {
    dir: PathBuf,
}

impl FileSignatureStore {
    /// A store in `dir`. The directory is created on the first save.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The directory this store writes into.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file_for(&self, schema: &str, host: &str) -> PathBuf {
        self.dir.join(format!("{}.json", digest_hex(schema, host)))
    }
}

impl SignatureStore for FileSignatureStore {
    fn load(&self, schema: &str, host: &str) -> Result<Option<Signatures>, CacheError> {
        let path = self.file_for(schema, host);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(&e)),
        };
        if !meta.is_file() {
            tracing::warn!("signature file is not a regular file; ignored");
            return Ok(None);
        }
        if meta.len() > MAX_FILE_BYTES {
            tracing::warn!("signature file is larger than the size limit; ignored");
            return Ok(None);
        }
        let mut text = String::new();
        let file = fs::File::open(&path).map_err(|e| io_error(&e))?;
        file.take(MAX_FILE_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| io_error(&e))?;
        if text.len() as u64 > MAX_FILE_BYTES {
            tracing::warn!("signature file is larger than the size limit; ignored");
            return Ok(None);
        }
        let Ok(disk) = serde_json::from_str::<OnDisk>(&text) else {
            tracing::warn!("corrupt signature file ignored");
            return Ok(None);
        };
        if disk.version != FORMAT_VERSION || disk.schema != schema || disk.host != host {
            tracing::warn!("signature file does not match its schema and host; ignored");
            return Ok(None);
        }
        let mut map = BTreeMap::new();
        for (field, entry) in disk.signatures {
            if !within_bounds(&entry) {
                tracing::warn!("signature file has an oversize entry; ignored");
                return Ok(None);
            }
            map.insert(
                field,
                Signature {
                    text_anchor: entry.text_anchor,
                    attr_name: entry.attr_name,
                    attr_value: entry.attr_value,
                },
            );
        }
        Ok(Some(Signatures(map)))
    }

    fn save(&self, schema: &str, host: &str, sigs: &Signatures) -> Result<(), CacheError> {
        ensure_private_dir(&self.dir)?;
        let disk = OnDisk {
            version: FORMAT_VERSION,
            schema: schema.to_owned(),
            host: host.to_owned(),
            signatures: sigs
                .0
                .iter()
                .map(|(field, sig)| {
                    (
                        field.clone(),
                        Entry {
                            text_anchor: sig.text_anchor.clone(),
                            attr_name: sig.attr_name.clone(),
                            attr_value: sig.attr_value.clone(),
                        },
                    )
                })
                .collect(),
        };
        let bytes = serde_json::to_vec(&disk).map_err(|e| CacheError::Io(e.to_string()))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(CacheError::Io(
                "signatures exceed the size limit".to_owned(),
            ));
        }
        let target = self.file_for(schema, host);
        let temp = self.dir.join(temp_name());
        write_private(&temp, &bytes)?;
        if let Err(e) = fs::rename(&temp, &target) {
            let _ = fs::remove_file(&temp);
            return Err(io_error(&e));
        }
        Ok(())
    }
}

/// SHA-256 of the schema and host, each length-prefixed, as lowercase hex.
fn digest_hex(schema: &str, host: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [schema, host] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Entries are bounded like the values learned from a page (4.14).
fn within_bounds(entry: &Entry) -> bool {
    let anchor_ok = entry
        .text_anchor
        .as_ref()
        .is_none_or(|a| (1..=MAX_ANCHOR_CHARS).contains(&a.chars().count()));
    let value_ok = entry
        .attr_value
        .as_ref()
        .is_none_or(|v| v.len() <= MAX_SIGNATURE_VALUE);
    anchor_ok && value_ok
}

fn io_error(e: &std::io::Error) -> CacheError {
    CacheError::Io(e.to_string())
}

/// A unique name for a temp file in the store directory.
fn temp_name() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".sig-{}-{n}.tmp", std::process::id())
}

/// Creates the directory user-only if needed. A symlink or a non-directory in
/// its place is refused.
fn ensure_private_dir(dir: &Path) -> Result<(), CacheError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(CacheError::Io(
                "signature directory is not a plain directory".to_owned(),
            ));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir).map_err(|e| io_error(&e))?;
        }
        Err(e) => return Err(io_error(&e)),
    }
    set_mode(dir, 0o700)
}

/// Writes `bytes` to a new file (never an existing one or a symlink).
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), CacheError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = options.open(path).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    if let Err(e) = result {
        let _ = fs::remove_file(path);
        return Err(io_error(&e));
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), CacheError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| io_error(&e))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), CacheError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use super::FileSignatureStore;
    use crate::types::{Signature, SignatureStore, Signatures};

    /// A unique directory under the system temp dir, removed on drop. Never the user data directory.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "marauders-sig-{tag}-{}-{nanos}",
                std::process::id()
            ));
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sigs() -> Signatures {
        let mut map = std::collections::BTreeMap::new();
        map.insert(
            "price".to_owned(),
            Signature {
                text_anchor: Some("Price:".to_owned()),
                attr_name: Some("data-testid".to_owned()),
                attr_value: Some("price".to_owned()),
            },
        );
        Signatures(map)
    }

    #[test]
    fn round_trip() {
        let tmp = TempDir::new("round");
        let store = FileSignatureStore::new(&tmp.0);
        assert_eq!(store.load("product", "shop.example").unwrap(), None);
        store.save("product", "shop.example", &sigs()).unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), Some(sigs()));
        // Another host or schema is a different entry.
        assert_eq!(store.load("product", "other.example").unwrap(), None);
    }

    #[test]
    fn signature_never_expires() {
        let tmp = TempDir::new("expiry");
        let store = FileSignatureStore::new(&tmp.0);
        store.save("product", "shop.example", &sigs()).unwrap();
        let path = std::fs::read_dir(&tmp.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .next()
            .unwrap();
        // Make the file look years old: it must still load.
        let old = SystemTime::now() - Duration::from_hours(10 * 365 * 24);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), Some(sigs()));
    }

    #[cfg(unix)]
    #[test]
    fn signature_file_permissions_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("perms");
        let store = FileSignatureStore::new(tmp.0.join("sigs"));
        store.save("product", "shop.example", &sigs()).unwrap();
        let dir_mode = std::fs::metadata(store.dir()).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700);
        let path = std::fs::read_dir(store.dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .next()
            .unwrap();
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
    }

    #[test]
    fn hostile_names_stay_inside_the_directory() {
        let tmp = TempDir::new("names");
        let dir = tmp.0.join("sigs");
        let store = FileSignatureStore::new(&dir);
        let schema = "../../../escape/CON/".to_owned() + &"x".repeat(900);
        store.save(&schema, "a/../../b\0host", &sigs()).unwrap();
        assert_eq!(
            store.load(&schema, "a/../../b\0host").unwrap(),
            Some(sigs())
        );
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(
            Path::new(&names[0])
                .extension()
                .is_some_and(|e| e == "json")
                && names[0].len() == 69,
            "{names:?}"
        );
        assert!(!tmp.0.join("escape").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_not_followed() {
        let tmp = TempDir::new("link");
        let dir = tmp.0.join("sigs");
        std::fs::create_dir_all(&dir).unwrap();
        let outside = tmp.0.join("outside.txt");
        std::fs::write(&outside, "keep").unwrap();
        let store = FileSignatureStore::new(&dir);
        let link = store.file_for("product", "shop.example");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), None);
        store.save("product", "shop.example", &sigs()).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(store.load("product", "shop.example").unwrap(), Some(sigs()));
    }

    #[test]
    fn corrupt_or_oversize_file_is_ignored() {
        let tmp = TempDir::new("corrupt");
        let store = FileSignatureStore::new(&tmp.0);
        store.save("product", "shop.example", &sigs()).unwrap();
        let path = store.file_for("product", "shop.example");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), None);
        std::fs::write(
            &path,
            vec![b' '; usize::try_from(super::MAX_FILE_BYTES + 1).unwrap()],
        )
        .unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_valid_signature_file_is_not_loaded() {
        // The link points at a valid signature file that belongs to the
        // same schema and host, so only the symlink check can refuse it.
        let tmp = TempDir::new("validlink");
        let source = FileSignatureStore::new(tmp.0.join("source"));
        source.save("product", "shop.example", &sigs()).unwrap();
        let target_path = source.file_for("product", "shop.example");
        let store = FileSignatureStore::new(tmp.0.join("store"));
        std::fs::create_dir_all(store.dir()).unwrap();
        let link = store.file_for("product", "shop.example");
        std::os::unix::fs::symlink(&target_path, &link).unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), None);
    }

    #[test]
    fn file_for_other_schema_or_host_is_ignored() {
        let tmp = TempDir::new("mismatch");
        let store = FileSignatureStore::new(&tmp.0);
        store.save("other", "shop.example", &sigs()).unwrap();
        std::fs::rename(
            store.file_for("other", "shop.example"),
            store.file_for("product", "shop.example"),
        )
        .unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), None);
        store.save("product", "elsewhere.example", &sigs()).unwrap();
        std::fs::rename(
            store.file_for("product", "elsewhere.example"),
            store.file_for("product", "shop.example"),
        )
        .unwrap();
        assert_eq!(store.load("product", "shop.example").unwrap(), None);
    }
}
