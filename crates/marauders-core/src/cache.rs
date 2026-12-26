//! Response cache (PLAN 4.15, 4.5 steps 2 and 10).
//!
//! Two stores implement [`Cache`]: [`MemoryCache`] (LRU, bounded by entries
//! and bytes) and [`DiskCache`] (one file per key, atomic writes, user-only
//! permissions on Unix, size cap). The fetch pipeline reads through [`lookup`]
//! and writes through [`store`]. Every cache error is a warning and a miss;
//! none reaches the caller (G46).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use url::Url;

use crate::config::Config;
use crate::types::{Cache, CacheEntry, CacheError, CacheKey};

#[cfg(test)]
mod tests;

/// Fixed bytes charged per entry on top of its body and headers.
const OVERHEAD: u64 = 64;
/// Version of the on-disk layout (4.15).
const FILE_VERSION: u32 = 1;
/// Extra bytes allowed for the header line when a file is read back.
const HEADER_ALLOWANCE: u64 = 1024 * 1024;
/// Extension of entry files.
const ENTRY_EXT: &str = "entry";
/// Prefix of temp files written before a rename. A temp file older than this
/// is left by a crashed write and is removed.
const TEMP_PREFIX: &str = ".tmp-";
const STALE_TEMP: Duration = Duration::from_secs(600);

/// Cache key for a request (4.15). SHA-256 over the method, the normalized URL
/// and every setting that changes the stored result: `Accept`, `User-Agent`,
/// body and DOM caps, cookies and proxy. Fields are joined with newlines;
/// none can contain one, since the URL is normalized and the header values
/// are printable ASCII.
pub(crate) fn key_for(url: &Url, cfg: &Config) -> CacheKey {
    let proxy = cfg
        .proxy
        .as_ref()
        .map_or_else(String::new, |p| p.as_str().to_owned());
    let material = [
        "GET".to_owned(),
        url.as_str().to_owned(),
        cfg.accept.clone(),
        cfg.user_agent.clone(),
        format!("max_body_bytes={}", cfg.max_body_bytes),
        format!("max_dom_nodes={}", cfg.max_dom_nodes),
        format!("cookies={}", cfg.cookies),
        format!("proxy={proxy}"),
    ]
    .join("\n");
    let digest = Sha256::digest(material.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    CacheKey(hex)
}

/// `true` when `entry` is at most `ttl` old at `now`. An entry stored in the
/// future is not fresh (conservative).
pub(crate) fn is_fresh(entry: &CacheEntry, ttl: Duration, now: OffsetDateTime) -> bool {
    let age = now - entry.stored_at;
    let ttl_secs = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX);
    age >= time::Duration::ZERO && age <= time::Duration::seconds(ttl_secs)
}

/// Reads a fresh entry for `url`, or `None` on a miss, a stale entry, or any
/// cache error (warned). Runs the store on the blocking pool.
pub(crate) async fn lookup(cfg: &Config, url: &Url) -> Option<CacheEntry> {
    if cfg.cache_ttl.is_zero() {
        return None;
    }
    let cache = cfg.cache.clone()?;
    let key = key_for(url, cfg);
    let found = tokio::task::spawn_blocking(move || cache.get(&key)).await;
    match found {
        Ok(Ok(Some(entry))) if is_fresh(&entry, cfg.cache_ttl, OffsetDateTime::now_utc()) => {
            Some(entry)
        }
        Ok(Ok(_)) => None,
        Ok(Err(error)) => {
            tracing::warn!(%error, "cache read failed; treated as a miss");
            None
        }
        Err(_) => {
            tracing::warn!("cache read task failed; treated as a miss");
            None
        }
    }
}

/// Writes `entry` for `url` (4.15). A failure is a warning; the fetch goes on.
pub(crate) async fn store(cfg: &Config, url: &Url, entry: CacheEntry) {
    if cfg.cache_ttl.is_zero() {
        return;
    }
    let Some(cache) = cfg.cache.clone() else {
        return;
    };
    let key = key_for(url, cfg);
    match tokio::task::spawn_blocking(move || cache.put(&key, entry)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "cache write failed; result not stored"),
        Err(_) => tracing::warn!("cache write task failed; result not stored"),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Bytes charged for an entry: body, headers and a fixed overhead.
fn entry_size(entry: &CacheEntry) -> u64 {
    let headers: usize = entry.headers.iter().map(|(k, v)| k.len() + v.len()).sum();
    let total = entry.body.len().saturating_add(headers);
    u64::try_from(total)
        .unwrap_or(u64::MAX)
        .saturating_add(OVERHEAD)
}

/// In-memory LRU cache, bounded by entry count and by bytes (4.15).
/// Least recently used entries go first. An entry larger than the byte cap
/// is not stored.
pub struct MemoryCache {
    max_entries: usize,
    max_bytes: u64,
    state: Mutex<MemState>,
}

#[derive(Default)]
struct MemState {
    slots: HashMap<String, Slot>,
    /// Recency tick to key. The smallest tick is the least recently used.
    order: BTreeMap<u64, String>,
    bytes: u64,
    tick: u64,
}

struct Slot {
    entry: CacheEntry,
    size: u64,
    tick: u64,
}

impl MemState {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn remove(&mut self, key: &str) {
        if let Some(slot) = self.slots.remove(key) {
            self.order.remove(&slot.tick);
            self.bytes = self.bytes.saturating_sub(slot.size);
        }
    }
}

impl MemoryCache {
    /// Creates a cache holding at most `max_entries` entries and `max_bytes`
    /// bytes. Zero entries stores nothing.
    #[must_use]
    pub fn new(max_entries: usize, max_bytes: u64) -> Self {
        Self {
            max_entries,
            max_bytes,
            state: Mutex::new(MemState::default()),
        }
    }
}

impl Cache for MemoryCache {
    fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>, CacheError> {
        let mut state = lock(&self.state);
        let Some(slot) = state.slots.get(&key.0) else {
            return Ok(None);
        };
        let entry = slot.entry.clone();
        let old_tick = slot.tick;
        let tick = state.next_tick();
        state.order.remove(&old_tick);
        state.order.insert(tick, key.0.clone());
        if let Some(slot) = state.slots.get_mut(&key.0) {
            slot.tick = tick;
        }
        Ok(Some(entry))
    }

    fn put(&self, key: &CacheKey, entry: CacheEntry) -> Result<(), CacheError> {
        let mut state = lock(&self.state);
        state.remove(&key.0);
        let size = entry_size(&entry);
        if self.max_entries == 0 || size > self.max_bytes {
            return Ok(());
        }
        while state.bytes.saturating_add(size) > self.max_bytes
            || state.slots.len() >= self.max_entries
        {
            let Some((_, oldest)) = state.order.pop_first() else {
                break;
            };
            if let Some(slot) = state.slots.remove(&oldest) {
                state.bytes = state.bytes.saturating_sub(slot.size);
            }
        }
        let tick = state.next_tick();
        state.order.insert(tick, key.0.clone());
        state.bytes = state.bytes.saturating_add(size);
        state
            .slots
            .insert(key.0.clone(), Slot { entry, size, tick });
        Ok(())
    }
}

/// On-disk store (4.15): one file per key under a configured directory.
///
/// File layout: a JSON header line (`version`, `key`, `stored_at`, `status`,
/// `headers`), then the body. Files are written to a temp file and renamed.
/// Names are the key (64 hex digits), so a key can never name a path outside
/// the directory. Symlinks are never followed. The directory and files are
/// user-only on Unix (0700 and 0600). When the total size would pass
/// `max_bytes`, the oldest files go first.
pub struct DiskCache {
    dir: PathBuf,
    max_bytes: u64,
    fail_next_put: AtomicBool,
}

#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    key: String,
    stored_at: String,
    status: u16,
    headers: Vec<(String, String)>,
}

impl DiskCache {
    /// Opens (and creates, if needed) the store in `dir`.
    ///
    /// # Errors
    /// [`CacheError::Io`] if the directory cannot be created, or if `dir` is a
    /// symlink or not a directory.
    pub fn open(dir: impl Into<PathBuf>, max_bytes: u64) -> Result<Self, CacheError> {
        let dir = dir.into();
        create_private_dir(&dir)?;
        Ok(Self {
            dir,
            max_bytes,
            fail_next_put: AtomicBool::new(false),
        })
    }

    /// Test hook: the next `put` fails after its temp file is written.
    #[cfg(test)]
    pub(crate) fn fail_next_put(&self) {
        self.fail_next_put.store(true, Ordering::SeqCst);
    }

    fn take_injected_failure(&self) -> bool {
        #[cfg(test)]
        {
            self.fail_next_put.swap(false, Ordering::SeqCst)
        }
        #[cfg(not(test))]
        {
            let _ = &self.fail_next_put;
            false
        }
    }
}

fn io_error(error: &std::io::Error) -> CacheError {
    CacheError::Io(error.kind().to_string())
}

fn create_private_dir(dir: &Path) -> Result<(), CacheError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(CacheError::Io("cache path is not a directory".to_owned()));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder.create(dir).map_err(|e| io_error(&e))?;
        }
        Err(error) => return Err(io_error(&error)),
    }
    // A directory that already exists keeps its permissions: it is not chmod-ed.
    Ok(())
}

/// `true` for a 64-digit lowercase hex key (a SHA-256 digest).
fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Path of the file for `key` under `dir`, or an error for a key that is not
/// a digest (so it can never name a path outside `dir`).
fn checked_path(dir: &Path, key: &CacheKey) -> Result<PathBuf, CacheError> {
    if !valid_key(&key.0) {
        return Err(CacheError::Io("cache key is not a digest".to_owned()));
    }
    Ok(entry_path(dir, key))
}

/// File name for `key` under `dir`.
pub(crate) fn entry_path(dir: &Path, key: &CacheKey) -> PathBuf {
    dir.join(format!("{}.{ENTRY_EXT}", key.0))
}

fn remove_quietly(path: &Path) {
    let _ = fs::remove_file(path);
}

impl Cache for DiskCache {
    fn get(&self, key: &CacheKey) -> Result<Option<CacheEntry>, CacheError> {
        let path = checked_path(&self.dir, key)?;
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(&error)),
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            remove_quietly(&path);
            tracing::warn!("cache entry is not a plain file; removed");
            return Ok(None);
        }
        if meta.len() > self.max_bytes.saturating_add(HEADER_ALLOWANCE) {
            remove_quietly(&path);
            tracing::warn!("cache entry is over the size limit; removed");
            return Ok(None);
        }
        let bytes = fs::read(&path).map_err(|e| io_error(&e))?;
        match decode(&bytes, key) {
            Ok(entry) => Ok(Some(entry)),
            Err(reason) => {
                remove_quietly(&path);
                tracing::warn!(reason, "corrupt cache entry deleted; treated as a miss");
                Ok(None)
            }
        }
    }

    fn put(&self, key: &CacheKey, entry: CacheEntry) -> Result<(), CacheError> {
        let path = checked_path(&self.dir, key)?;
        let header = Header {
            version: FILE_VERSION,
            key: key.0.clone(),
            stored_at: entry
                .stored_at
                .format(&Rfc3339)
                .map_err(|_| CacheError::Io("bad timestamp".to_owned()))?,
            status: entry.status,
            headers: entry.headers,
        };
        let mut bytes = serde_json::to_vec(&header)
            .map_err(|_| CacheError::Io("header encoding failed".to_owned()))?;
        bytes.push(b'\n');
        bytes.extend_from_slice(entry.body.as_bytes());
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if size > self.max_bytes {
            return Ok(());
        }
        if !self.make_room(&path, size)? {
            tracing::debug!("cache is full of in-progress writes; result not stored");
            return Ok(());
        }
        write_atomic(&self.dir, &path, &bytes, self.take_injected_failure())
    }
}

impl DiskCache {
    /// Makes room for `incoming` bytes. Temp files older than `STALE_TEMP` are
    /// removed; fresh temp files are counted but not removed. The oldest entry
    /// files go first. `false` when the bytes still do not fit.
    fn make_room(&self, target: &Path, incoming: u64) -> Result<bool, CacheError> {
        let read = fs::read_dir(&self.dir).map_err(|e| io_error(&e))?;
        let now = SystemTime::now();
        let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut temp_bytes: u64 = 0;
        for item in read.flatten() {
            let path = item.path();
            if path == target {
                continue;
            }
            let name = item.file_name();
            let name = name.to_string_lossy();
            let is_temp = name.starts_with(TEMP_PREFIX);
            let is_entry = path.extension().and_then(|e| e.to_str()) == Some(ENTRY_EXT);
            if !is_temp && !is_entry {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if is_temp {
                if now.duration_since(modified).unwrap_or_default() >= STALE_TEMP {
                    remove_quietly(&path);
                } else {
                    temp_bytes = temp_bytes.saturating_add(meta.len());
                }
                continue;
            }
            entries.push((modified, meta.len(), path));
        }
        let mut total: u64 =
            temp_bytes.saturating_add(entries.iter().map(|(_, len, _)| *len).sum::<u64>());
        entries.sort();
        for (_, len, path) in entries {
            if total.saturating_add(incoming) <= self.max_bytes {
                break;
            }
            remove_quietly(&path);
            total = total.saturating_sub(len);
        }
        Ok(total.saturating_add(incoming) <= self.max_bytes)
    }
}

/// Process-wide counter for temp file names.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `bytes` to a new temp file in `dir` and renames it over `path`. A
/// reader sees the old file or the new one, never a partial write. The temp
/// file is user-only from creation (0600 on Unix) and is removed on failure.
fn write_atomic(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    inject_failure: bool,
) -> Result<(), CacheError> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(
        "{TEMP_PREFIX}{}-{count}-{nanos}",
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).map_err(|e| io_error(&e))?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written {
        remove_quietly(&temp);
        return Err(io_error(&error));
    }
    if inject_failure {
        remove_quietly(&temp);
        return Err(CacheError::Io("injected write failure".to_owned()));
    }
    fs::rename(&temp, path).map_err(|error| {
        remove_quietly(&temp);
        io_error(&error)
    })
}

/// Parses a stored file. The reason is a fixed string, never file content.
fn decode(bytes: &[u8], key: &CacheKey) -> Result<CacheEntry, &'static str> {
    let split = bytes
        .iter()
        .position(|b| *b == b'\n')
        .ok_or("no header line")?;
    let (head, rest) = bytes.split_at(split);
    let body_bytes = rest.get(1..).unwrap_or(&[]);
    let header: Header = serde_json::from_slice(head).map_err(|_| "header is not JSON")?;
    if header.version != FILE_VERSION || header.key != key.0 {
        return Err("version or key mismatch");
    }
    let stored_at =
        OffsetDateTime::parse(&header.stored_at, &Rfc3339).map_err(|_| "bad timestamp")?;
    let body = std::str::from_utf8(body_bytes)
        .map_err(|_| "body is not UTF-8")?
        .to_owned();
    Ok(CacheEntry {
        status: header.status,
        headers: header.headers,
        body,
        stored_at,
    })
}
