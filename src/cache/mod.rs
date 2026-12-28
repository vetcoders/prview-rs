//! Cache mechanism for expensive checks
//!
//! Stores check results keyed by git HEAD + source files hash.

use crate::Config;
use crate::owned_output::fs;
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Legacy sidecar holding the check's captured output, next to its status entry.
/// Only read now — see [`CacheEntry`].
const LOG_SUFFIX: &str = ".log";

/// Legacy sidecar holding the check's serialized provenance. Only read now, so
/// entries written by an older prview keep replaying instead of failing.
const PROVENANCE_SUFFIX: &str = ".prov.json";

/// Marker for a half-written entry. Named so [`Cache::cleanup`] can tell it from
/// a real entry: counting one as live would evict a good entry in its place.
const TMP_MARKER: &str = ".tmp-";

/// One cache entry — verdict, output and provenance in a SINGLE file.
///
/// They used to be three files written one after another, so two prview
/// processes populating the same key could interleave: one wrote its status
/// while the other overwrote the provenance, leaving a hit that paired a verdict
/// with another execution's command, timestamps and substrate. Provenance exists
/// to prove what produced a result, so a mismatched pair is worse than none.
/// Writing one file and publishing it with a single `rename` makes a torn entry
/// unrepresentable: a reader sees the previous entry whole, or the new one whole.
#[derive(serde::Serialize, serde::Deserialize)]
struct CacheEntry {
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provenance: Option<String>,
}

/// Cache store
pub struct Cache {
    dir: PathBuf,
    enabled: bool,
}

impl Cache {
    pub fn new(config: &Config) -> Self {
        Self {
            dir: config.cache_dir(),
            enabled: config.use_cache,
        }
    }

    /// Construct a cache rooted at an explicit directory (test-only), so cross-
    /// module tests can drive `set`/`get` without depending on `PRVIEW_HOME`.
    #[cfg(test)]
    pub(crate) fn with_dir(dir: PathBuf, enabled: bool) -> Self {
        Self { dir, enabled }
    }

    /// The on-disk path of one entry (test-only), so a test can age it.
    #[cfg(test)]
    pub(crate) fn entry_path(&self, check_name: &str, key: &str) -> PathBuf {
        self.dir.join(check_name).join(key)
    }

    /// Check if cached result exists
    pub fn get(&self, check_name: &str, key: &str) -> Option<CachedResult> {
        if !self.enabled {
            return None;
        }

        let cache_dir = self.dir.join(check_name);
        let entry_path = cache_dir.join(key);
        // One open handle for bytes and mtime: a rename between `read_to_string`
        // and a later `stat` of the same path would otherwise pair one entry's
        // contents with another entry's age.
        let mut file = fs::File::open(&entry_path).ok()?;
        let mut raw = String::new();
        file.read_to_string(&mut raw).ok()?;
        let age_secs = file.metadata().ok().and_then(|meta| age_from_mtime(&meta));

        // An entry written by this prview is one self-contained JSON document.
        if let Ok(entry) = serde_json::from_str::<CacheEntry>(&raw) {
            return Some(CachedResult {
                status: entry.status.trim().to_string(),
                output: entry.output,
                provenance: entry.provenance,
                age_secs,
            });
        }

        // Legacy layout: a bare status line with the output and provenance in
        // sidecars. Kept readable so an upgrade does not throw away a warm
        // cache; either sidecar may be missing, which replays as unknown rather
        // than a hard failure.
        Some(CachedResult {
            status: raw.trim().to_string(),
            output: fs::read_to_string(sidecar(&cache_dir, key, LOG_SUFFIX)).ok(),
            provenance: fs::read_to_string(sidecar(&cache_dir, key, PROVENANCE_SUFFIX)).ok(),
            age_secs,
        })
    }

    /// Store result in cache.
    ///
    /// `provenance` is an opaque serialized blob the caller round-trips: the
    /// cache stores bytes and never interprets them, so the provenance schema
    /// stays owned by `checks`.
    ///
    /// The verdict, output and provenance are published together by a single
    /// `rename`, so a concurrent prview can never read a verdict paired with
    /// another run's provenance (see [`CacheEntry`]).
    pub fn set(
        &self,
        check_name: &str,
        key: &str,
        status: &str,
        output: Option<&str>,
        provenance: Option<&str>,
    ) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }

        let cache_dir = self.dir.join(check_name);
        fs::create_dir_all(&cache_dir)?;

        let destination = cache_dir.join(key);
        if crate::owned_output::active_guard().is_some() {
            if let Ok(metadata) = fs::symlink_metadata(&destination) {
                anyhow::ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "unrecognized cache entry object; no write"
                );
                let raw = fs::read_to_string(&destination)?;
                let known = serde_json::from_str::<CacheEntry>(&raw).is_ok()
                    || matches!(
                        raw.trim(),
                        "passed" | "failed" | "warning" | "skipped" | "error"
                    );
                anyhow::ensure!(known, "unrecognized cache entry; no write");
            }
            crate::owned_output::admit_validated_mutable(&destination)?;
        }

        // Clean old entries (keep last 5)
        self.cleanup(&cache_dir, 5, &destination)?;

        let entry = serde_json::to_string(&CacheEntry {
            status: status.to_string(),
            output: output.map(str::to_string),
            provenance: provenance.map(str::to_string),
        })?;

        // Stage the complete entry beside its destination — same directory, so
        // the rename stays within one filesystem and is therefore atomic — then
        // publish it in one step.
        let staged = cache_dir.join(format!(
            "{key}{TMP_MARKER}{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        drop(crate::owned_output::create_shared_new(&staged)?);
        fs::write(&staged, entry)?;
        if let Err(err) = fs::rename(&staged, cache_dir.join(key)) {
            let _ = fs::remove_file(&staged);
            return Err(err.into());
        }

        // Drop the legacy sidecars for this key: the published entry is now the
        // whole truth, and leaving them behind would keep a previous run's
        // output and provenance on disk under a live key.
        let legacy = sidecar(&cache_dir, key, LOG_SUFFIX);
        if crate::owned_output::is_owned(&legacy) {
            let _ = fs::remove_file(legacy);
        } else if !crate::owned_output::namespace_source_visible(&cache_dir)? {
            let _ = std::fs::remove_file(legacy);
        }
        let legacy = sidecar(&cache_dir, key, PROVENANCE_SUFFIX);
        if crate::owned_output::is_owned(&legacy) {
            let _ = fs::remove_file(legacy);
        } else if !crate::owned_output::namespace_source_visible(&cache_dir)? {
            let _ = std::fs::remove_file(legacy);
        }

        Ok(())
    }

    fn cleanup(&self, dir: &Path, keep: usize, destination: &Path) -> Result<()> {
        if crate::owned_output::namespace_source_visible(dir)? {
            // A prior run's files have no exact current-run ownership proof.
            return Ok(());
        }
        let mut entries: Vec<_> = crate::paths::read_dir_within(dir, Path::new("."))?
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                // Legacy sidecars and a concurrent writer's staged entry are not
                // entries: counting them would evict live results in their place.
                !name.ends_with(LOG_SUFFIX)
                    && !name.ends_with(PROVENANCE_SUFFIX)
                    && !name.contains(TMP_MARKER)
            })
            .collect();

        entries.sort_by_key(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
        });

        if entries.len() > keep {
            for entry in entries
                .iter()
                .filter(|entry| entry.path() != destination)
                .take(entries.len() - keep)
            {
                let _ = remove_accounted_cache_leaf(&entry.path());
                // Suffix-append, not `with_extension`: a key carrying a dot
                // (`audit-<lock>-2026-08-22` style keys are dot-free today, but
                // nothing enforces it) would otherwise have its own tail
                // replaced and leave the sidecars orphaned.
                let key = entry.file_name().to_string_lossy().to_string();
                let _ = remove_accounted_cache_leaf(&sidecar(dir, &key, LOG_SUFFIX));
                let _ = remove_accounted_cache_leaf(&sidecar(dir, &key, PROVENANCE_SUFFIX));
            }
        }

        Ok(())
    }
}

// Called only in the validated non-source maintenance namespace. New/current
// owned leaves still require their recorded preimage and absence transition.
fn remove_accounted_cache_leaf(path: &Path) -> std::io::Result<()> {
    if crate::owned_output::is_owned(path) {
        fs::remove_file(path)
    } else {
        std::fs::remove_file(path)
    }
}

fn sidecar(cache_dir: &Path, key: &str, suffix: &str) -> PathBuf {
    cache_dir.join(format!("{key}{suffix}"))
}

pub struct CachedResult {
    pub status: String,
    pub output: Option<String>,
    /// Serialized provenance of the run that populated this entry, verbatim as
    /// the caller stored it. `None` for entries written before the sidecar
    /// existed, or for a check that produced no provenance.
    pub provenance: Option<String>,
    /// How long ago this entry was published, in whole seconds — see
    /// [`age_from_mtime`]. `None` when the age cannot be established.
    pub age_secs: Option<u64>,
}

/// Move an entry's mtime `by` into the past (test-only), so the age a replay
/// reports can be asserted without waiting for wall-clock time to pass.
///
/// Only the timestamp moves — the entry's bytes are exactly what `set` wrote,
/// which is what makes this a test of the real published-at reading rather than
/// of a fixture format.
#[cfg(test)]
pub(crate) fn backdate(path: &Path, by: std::time::Duration) {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("cache entry must exist to be aged");
    let modified = file
        .metadata()
        .expect("metadata")
        .modified()
        .expect("mtime");
    file.set_modified(modified - by).expect("set mtime");
}

/// How old the entry file at `path` is, in whole seconds.
///
/// Read from the file's mtime rather than from anything inside it: an entry is
/// published by a single `rename`, so its mtime IS the moment the result became
/// readable, and taking the age this way costs one `stat` and keeps the on-disk
/// format untouched — every entry a previous prview wrote already carries it.
///
/// `None` rather than a guess when the age is unknowable: no metadata to read,
/// a filesystem that does not report mtime, or a timestamp in the future (a
/// clock that moved backwards, a copied tree). A replay of unknown age is a fact
/// a reviewer can act on; a fabricated zero is not.
#[cfg(test)]
fn entry_age_secs(path: &Path) -> Option<u64> {
    age_from_mtime(&fs::metadata(path).ok()?)
}

fn age_from_mtime(meta: &fs::Metadata) -> Option<u64> {
    let modified = meta.modified().ok()?;
    Some(
        std::time::SystemTime::now()
            .duration_since(modified)
            .ok()?
            .as_secs(),
    )
}

/// Legacy TypeScript content fingerprint.
///
/// This deliberately omits tool, dependency, and configuration state and is
/// therefore not safe as a persistent replay key for TypeScript-family checks.
pub fn ts_hash(repo_root: &Path) -> String {
    hash_files(repo_root, &["*.ts", "*.tsx", "**/*.ts", "**/*.tsx"])
}

/// Legacy Stylelint content fingerprint.
///
/// This is retained for compatibility, but is incomplete and must not be used
/// as a persistent replay key.
pub fn stylelint_hash(repo_root: &Path) -> String {
    let style_hash = hash_files(
        repo_root,
        &[
            "*.css",
            "*.scss",
            "*.less",
            "*.sass",
            "**/*.css",
            "**/*.scss",
            "**/*.less",
            "**/*.sass",
        ],
    );
    let config_hash = hash_files(
        repo_root,
        &[".stylelintrc*", "stylelint.config.*", "**/.stylelintrc*"],
    );
    format!("{}-{}", style_hash, config_hash)
}

/// A finite regular-file read for a fingerprint or manifest inspection.
/// The final path component must not be a symlink, and a replaced FIFO must
/// never block the dispatcher before a governed child command exists.
pub(crate) fn read_regular_file(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a bounded regular file",
        ));
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a bounded regular file",
        ));
    }
    // Bind this read to the opened file's size as well as the caller's
    // limit. A concurrent writer cannot turn it into a growing stream.
    let expected = metadata.len();
    let mut content = Vec::with_capacity(expected.min(64 * 1024) as usize);
    file.take(expected.saturating_add(1))
        .read_to_end(&mut content)?;
    if content.len() as u64 != expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file size changed during the read",
        ));
    }
    Ok(content)
}

/// Skip caching an unusually large input. This optimization must not impose
/// a manifest size limit on a review.
pub(crate) const MAX_CARGO_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Generate a best-effort content fingerprint for public callers. An unreadable
/// input contributes its path and error to the digest. Persistent check replay
/// uses the checked variant, which declines to produce a key on uncertainty.
pub fn rust_hash(repo_root: &Path) -> String {
    rust_fingerprint(repo_root, false, |_, _| Some(()))
        .expect("best-effort fingerprint cannot be declined")
}

/// Read every candidate exactly once. A caller can additionally validate each
/// manifest's local paths against the fingerprinted tree before trusting it.
pub(crate) fn checked_rust_hash(
    repo_root: &Path,
    validate_manifest: impl FnMut(&Path, &[u8]) -> Option<()>,
) -> Option<String> {
    rust_fingerprint(repo_root, true, validate_manifest)
}

fn rust_fingerprint(
    repo_root: &Path,
    strict: bool,
    mut validate_manifest: impl FnMut(&Path, &[u8]) -> Option<()>,
) -> Option<String> {
    let mut manifests = Sha256::new();
    let mut sources = Sha256::new();
    manifests.update(b"cargo-files-v3");
    sources.update(b"cargo-files-v3");
    let root = match repo_root.canonicalize() {
        Ok(root) => root,
        Err(error) => {
            hash_fingerprint_error(&mut manifests, Path::new(""), repo_root, &error, strict)?;
            return Some(format!(
                "{}-{}",
                hex::encode(&manifests.finalize()[..16]),
                hex::encode(&sources.finalize()[..16])
            ));
        }
    };
    let walk = walkdir::WalkDir::new(&root)
        .follow_links(false)
        .sort_by_file_name();
    for result in walk {
        let entry = match result {
            Ok(entry) => entry,
            Err(error) => {
                hash_fingerprint_error(
                    &mut manifests,
                    &root,
                    error.path().unwrap_or(&root),
                    &error,
                    strict,
                )?;
                continue;
            }
        };
        let path = entry.path();
        let manifest = entry.file_name() == "Cargo.toml";
        let lockfile = entry.file_name() == "Cargo.lock";
        let source = path.extension().is_some_and(|extension| extension == "rs");
        let candidate = manifest || lockfile || source;
        let hasher = if source { &mut sources } else { &mut manifests };
        let readable = if entry.file_type().is_symlink() {
            let resolved = match path.canonicalize() {
                Ok(resolved) => resolved,
                Err(error) => {
                    hash_fingerprint_error(hasher, &root, path, &error, strict)?;
                    continue;
                }
            };
            if !candidate && resolved.is_file() {
                // Ordinary build-output links to a non-Rust file need no
                // fingerprint and must not suppress a usable source key.
                continue;
            }
            if !resolved.starts_with(&root) {
                hash_fingerprint_error(
                    hasher,
                    &root,
                    path,
                    &"symlink escapes the fingerprinted tree",
                    strict,
                )?;
                continue;
            }
            // Every in-tree target is walked at its own location. Record the
            // link mapping as well, but never recurse through the alias; even
            // a symlink to its own ancestor cannot create a traversal cycle.
            hash_framed_content(
                hasher,
                &root,
                path,
                resolved
                    .strip_prefix(&root)
                    .ok()?
                    .as_os_str()
                    .as_encoded_bytes(),
                2,
            );
            if !candidate && resolved.is_dir() {
                continue;
            }
            resolved
        } else {
            path.to_path_buf()
        };
        if !candidate {
            continue;
        }
        let content = match read_regular_file(&readable, MAX_CARGO_INPUT_BYTES) {
            Ok(content) => content,
            Err(error) => {
                hash_fingerprint_error(hasher, &root, path, &error, strict)?;
                continue;
            }
        };
        if manifest {
            validate_manifest(path, &content)?;
        }
        hash_framed_content(hasher, &root, path, &content, 1);
    }
    Some(format!(
        "{}-{}",
        hex::encode(&manifests.finalize()[..16]),
        hex::encode(&sources.finalize()[..16])
    ))
}

/// Public best-effort fingerprint of the dependency manifest (Cargo.lock /
/// Cargo.toml). The checked variant is required for persistent replay.
pub fn cargo_lock_hash(repo_root: &Path) -> String {
    cargo_lock_fingerprint(repo_root, false).expect("best-effort fingerprint cannot be declined")
}

pub(crate) fn checked_cargo_lock_hash(repo_root: &Path) -> Option<String> {
    cargo_lock_fingerprint(repo_root, true)
}

fn cargo_lock_fingerprint(repo_root: &Path, strict: bool) -> Option<String> {
    let mut hasher = Sha256::new();
    hasher.update(b"cargo-files-v3");
    for name in ["Cargo.lock", "Cargo.toml"] {
        let path = repo_root.join(name);
        match read_regular_file(&path, MAX_CARGO_INPUT_BYTES) {
            Ok(content) => hash_framed_content(&mut hasher, repo_root, &path, &content, 1),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => hash_fingerprint_error(&mut hasher, repo_root, &path, &error, strict)?,
        }
    }
    Some(hex::encode(&hasher.finalize()[..16]))
}

fn hash_fingerprint_error(
    hasher: &mut Sha256,
    repo_root: &Path,
    path: &Path,
    error: &dyn std::fmt::Display,
    strict: bool,
) -> Option<()> {
    if strict {
        return None;
    }
    hash_framed_content(hasher, repo_root, path, error.to_string().as_bytes(), 0);
    Some(())
}

fn hash_framed_content(
    hasher: &mut Sha256,
    repo_root: &Path,
    path: &Path,
    content: &[u8],
    kind: u8,
) {
    let name = path
        .strip_prefix(repo_root)
        .unwrap_or(path)
        .as_os_str()
        .as_encoded_bytes();
    hasher.update([kind]);
    hasher.update((name.len() as u64).to_le_bytes());
    hasher.update(name);
    hasher.update((content.len() as u64).to_le_bytes());
    hasher.update(content);
}

/// Legacy Python content fingerprint.
///
/// This deliberately omits interpreter, tool, and dependency state and is
/// therefore not safe as a persistent replay key for Python checks.
pub fn python_hash(repo_root: &Path) -> String {
    let config_hash = hash_files(repo_root, &["pyproject.toml", "requirements*.txt"]);
    let src_hash = hash_files(repo_root, &["*.py", "**/*.py"]);
    format!("{}-{}", config_hash, src_hash)
}

/// Encode arbitrary text as ONE file-name-safe cache-key component.
///
/// Cache keys are file names: `Cache::set` writes `<cache_dir>/<check>/<key>`
/// and creates only the check-level directory. A key carrying a path separator
/// therefore names a file in a directory nobody made — the write fails, nothing
/// is ever cached, and the most expensive checks recompute on every run. A colon
/// is legal on unix but illegal on Windows, which would break the same keys
/// there. Hashing sidesteps both without capping how long the source value may
/// be.
pub fn key_token(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex::encode(&hasher.finalize()[..8])
}

fn hash_files(repo_root: &Path, patterns: &[&str]) -> String {
    let mut hasher = Sha256::new();
    // Escape glob metacharacters in the repo root so a path like `repo[old]` is
    // matched literally, not parsed as a glob pattern.
    let escaped_root = glob::Pattern::escape(&repo_root.display().to_string());
    for pattern in patterns {
        if let Ok(entries) = glob::glob(&format!("{escaped_root}/{pattern}")) {
            let mut paths: Vec<_> = entries.filter_map(|entry| entry.ok()).collect();
            paths.sort();
            for path in paths {
                if let Ok(content) = fs::read(&path) {
                    hasher.update(&content);
                }
            }
        }
    }
    hex::encode(&hasher.finalize()[..16])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::git_cmd;
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    fn cargo_fingerprint_public_signatures_remain_string_returning() {
        let _: fn(&Path) -> String = rust_hash;
        let _: fn(&Path) -> String = cargo_lock_hash;
    }

    #[test]
    #[cfg(unix)]
    fn rust_fingerprint_accepts_in_tree_aliases_without_following_cycles() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("member/src")).unwrap();
        fs::create_dir_all(root.join("target/debug/deps")).unwrap();
        fs::write(
            root.join("member/Cargo.toml"),
            "[package]\nname=\"member\"\n",
        )
        .unwrap();
        fs::write(root.join("member/src/lib.rs"), "").unwrap();
        fs::write(
            root.join("target/debug/deps/libmember.rlib"),
            "build output",
        )
        .unwrap();
        std::os::unix::fs::symlink(root.join("member"), root.join("alias")).unwrap();
        std::os::unix::fs::symlink(root, root.join("target/debug/ancestor")).unwrap();
        std::os::unix::fs::symlink(
            root.join("target/debug/deps/libmember.rlib"),
            root.join("target/debug/libmember.rlib"),
        )
        .unwrap();
        let before =
            checked_rust_hash(root, |_, _| Some(())).expect("contained alias must still hash");
        fs::write(root.join("member/src/lib.rs"), "pub fn changed() {}\n").unwrap();
        assert_ne!(before, checked_rust_hash(root, |_, _| Some(())).unwrap());
    }

    #[test]
    fn cargo_fingerprints_frame_file_boundaries_and_paths() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("Cargo.toml"), "# comment\n").unwrap();
        fs::write(root.join("Cargo.lock"), "# comment\n# comment\n").unwrap();
        let before = (rust_hash(root), cargo_lock_hash(root));
        // The concatenation stays identical in either manifest order.
        fs::write(root.join("Cargo.toml"), "# comment\n# comment\n").unwrap();
        fs::write(root.join("Cargo.lock"), "# comment\n").unwrap();
        assert_ne!(before.0, rust_hash(root));
        assert_ne!(before.1, cargo_lock_hash(root));
        fs::write(root.join("old.rs"), "pub fn demo() {}\n").unwrap();
        let before = rust_hash(root);
        fs::rename(root.join("old.rs"), root.join("new.rs")).unwrap();
        assert_ne!(
            before,
            rust_hash(root),
            "a Rust module rename changes compiler inputs"
        );
        assert_eq!(rust_hash(root), rust_hash(root));
    }

    #[test]
    fn test_cached_result_creation() {
        let result = CachedResult {
            status: "passed".to_string(),
            output: Some("test output".to_string()),
            provenance: None,
            age_secs: None,
        };
        assert_eq!(result.status, "passed");
        assert_eq!(result.output, Some("test output".to_string()));
    }

    #[test]
    fn test_cached_result_no_output() {
        let result = CachedResult {
            status: "failed".to_string(),
            output: None,
            provenance: None,
            age_secs: None,
        };
        assert_eq!(result.status, "failed");
        assert!(result.output.is_none());
    }

    #[test]
    fn cache_round_trips_the_provenance_sidecar() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set(
                "check",
                "key",
                "passed",
                Some("out"),
                Some(r#"{"cwd":"/repo"}"#),
            )
            .unwrap();

        let result = cache.get("check", "key").unwrap();
        assert_eq!(result.provenance.as_deref(), Some(r#"{"cwd":"/repo"}"#));
    }

    #[test]
    fn cache_entry_without_provenance_sidecar_reads_back_as_none() {
        // Backwards compatibility: entries written before the sidecar existed
        // have only the status (+ log) files. Reading them must yield an unknown
        // provenance rather than failing the lookup.
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        let legacy_dir = temp_dir.path().join("check");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(legacy_dir.join("legacy-key"), "passed").unwrap();
        fs::write(legacy_dir.join("legacy-key.log"), "out").unwrap();

        let result = cache.get("check", "legacy-key").unwrap();
        assert_eq!(result.status, "passed");
        assert_eq!(result.output.as_deref(), Some("out"));
        assert!(result.provenance.is_none());
    }

    /// A replay is only as good as the answer it replays, and until now the
    /// pack could not say how old that answer was. The age comes from the entry
    /// file's mtime — the moment the single `rename` published it — so no entry
    /// on disk had to change format to carry it.
    #[test]
    fn a_cache_hit_reports_how_old_the_entry_is() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set("check", "key", "passed", Some("out"), None)
            .unwrap();
        let fresh_age = cache
            .get("check", "key")
            .unwrap()
            .age_secs
            .expect("a fresh entry has an age");
        assert!(
            fresh_age <= 2,
            "mtime and observation may straddle a second boundary, got {fresh_age}s"
        );

        backdate(&cache.entry_path("check", "key"), Duration::from_secs(7200));

        let aged = cache.get("check", "key").unwrap();
        let age = aged.age_secs.expect("an entry on disk has an age");
        assert!(
            (7199..7261).contains(&age),
            "an entry backdated two hours replays as two hours old, got {age}s",
        );
        assert_eq!(
            aged.status, "passed",
            "reading the age must not disturb the entry itself",
        );
        assert_eq!(aged.output.as_deref(), Some("out"));
    }

    #[test]
    fn a_future_dated_cache_entry_has_unknown_age() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("future-entry");
        fs::write(&path, "entry").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
            .unwrap();

        assert_eq!(entry_age_secs(&path), None);
    }

    /// The legacy layout keeps its status file as the entry, so the same mtime
    /// answers for it — a warm cache from an older prview is not ageless.
    #[test]
    fn a_legacy_cache_hit_also_reports_an_age() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        let legacy_dir = temp_dir.path().join("check");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(legacy_dir.join("legacy-key"), "passed").unwrap();
        backdate(&legacy_dir.join("legacy-key"), Duration::from_secs(60));

        let age = cache
            .get("check", "legacy-key")
            .unwrap()
            .age_secs
            .expect("a legacy entry has an mtime like any other file");
        assert!((60..120).contains(&age), "got {age}s");
    }

    #[test]
    fn cache_set_without_provenance_drops_a_stale_sidecar() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set(
                "check",
                "key",
                "passed",
                Some("out"),
                Some(r#"{"cwd":"/old"}"#),
            )
            .unwrap();
        cache
            .set("check", "key", "passed", Some("out"), None)
            .unwrap();

        assert!(cache.get("check", "key").unwrap().provenance.is_none());
    }

    /// The verdict, its output and its provenance must reach disk as ONE
    /// published unit. While they were three independent writes, two prview
    /// processes populating the same key could interleave and leave a hit
    /// pairing one run's verdict with another run's provenance.
    #[test]
    fn cache_entry_is_published_as_one_file() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set(
                "check",
                "key",
                "passed",
                Some("out"),
                Some(r#"{"cwd":"/repo"}"#),
            )
            .unwrap();

        let dir = temp_dir.path().join("check");
        assert!(
            !dir.join("key.log").exists() && !dir.join("key.prov.json").exists(),
            "the entry must not be spread across separately written sidecars",
        );
        let files: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(
            files,
            vec!["key".to_string()],
            "one key must leave exactly one file — no staged remnants",
        );

        let entry = cache.get("check", "key").expect("entry");
        assert_eq!(entry.status, "passed");
        assert_eq!(entry.output.as_deref(), Some("out"));
        assert_eq!(entry.provenance.as_deref(), Some(r#"{"cwd":"/repo"}"#));
    }

    /// A warm cache written by an older prview keeps replaying: the bare status
    /// file with its sidecars is still understood.
    #[test]
    fn legacy_sidecar_entries_are_still_readable() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };
        let dir = temp_dir.path().join("check");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("key"), "warnings\n").unwrap();
        fs::write(dir.join("key.log"), "legacy out").unwrap();
        fs::write(dir.join("key.prov.json"), r#"{"cwd":"/legacy"}"#).unwrap();

        let entry = cache.get("check", "key").expect("legacy entry");
        assert_eq!(entry.status, "warnings");
        assert_eq!(entry.output.as_deref(), Some("legacy out"));
        assert_eq!(entry.provenance.as_deref(), Some(r#"{"cwd":"/legacy"}"#));

        // Overwriting a legacy entry must not leave its sidecars behind to be
        // paired with the new verdict.
        cache
            .set("check", "key", "passed", Some("fresh"), None)
            .unwrap();
        let entry = cache.get("check", "key").expect("rewritten entry");
        assert_eq!(entry.status, "passed");
        assert_eq!(entry.output.as_deref(), Some("fresh"));
        assert!(
            entry.provenance.is_none(),
            "a run without provenance must never replay the previous run's",
        );
    }

    /// A staged entry from a crashed or concurrent writer is not an entry: it
    /// must neither be served nor counted as one during eviction.
    #[test]
    fn staged_writes_are_not_mistaken_for_entries() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };
        let dir = temp_dir.path().join("check");

        for i in 0..5 {
            cache
                .set("check", &format!("key{i}"), "passed", Some("out"), None)
                .unwrap();
        }
        fs::write(dir.join(format!("key0{TMP_MARKER}999-1")), "half written").unwrap();

        // One more entry triggers cleanup; a counted leftover would evict a live
        // entry in its place.
        cache
            .set("check", "key5", "passed", Some("out"), None)
            .unwrap();

        for i in 1..=5 {
            assert!(
                cache.get("check", &format!("key{i}")).is_some(),
                "key{i} must survive cleanup",
            );
        }
    }

    #[test]
    fn cleanup_does_not_count_sidecars_as_cache_entries() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        // 5 entries, each with a log + provenance sidecar. Counting sidecars as
        // entries would push the total past `keep` and evict live entries.
        for i in 0..5 {
            cache
                .set(
                    "check",
                    &format!("key{i}"),
                    "passed",
                    Some("out"),
                    Some(r#"{"cwd":"/repo"}"#),
                )
                .unwrap();
        }

        for i in 0..5 {
            let entry = cache
                .get("check", &format!("key{i}"))
                .unwrap_or_else(|| panic!("key{i} must survive cleanup"));
            assert_eq!(entry.provenance.as_deref(), Some(r#"{"cwd":"/repo"}"#));
        }
    }

    #[test]
    fn test_cache_disabled_returns_none() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: false,
        };

        assert!(cache.get("test", "key").is_none());
    }

    #[test]
    fn test_cache_get_nonexistent() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        assert!(cache.get("nonexistent", "key").is_none());
    }

    #[test]
    fn test_cache_set_and_get() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set("test_check", "key123", "passed", Some("output text"), None)
            .unwrap();

        let result = cache.get("test_check", "key123").unwrap();
        assert_eq!(result.status, "passed");
        assert_eq!(result.output, Some("output text".to_string()));
    }

    #[test]
    fn test_cache_set_without_output() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set("test_check", "key456", "failed", None, None)
            .unwrap();

        let result = cache.get("test_check", "key456").unwrap();
        assert_eq!(result.status, "failed");
        assert!(result.output.is_none());
    }

    #[test]
    fn test_cache_disabled_set_does_nothing() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: false,
        };

        let result = cache.set("test", "key", "passed", Some("output"), None);
        assert!(result.is_ok());

        // Enable cache to verify nothing was written
        let cache_enabled = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };
        assert!(cache_enabled.get("test", "key").is_none());
    }

    #[test]
    fn test_cache_multiple_checks() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set("check1", "key1", "passed", Some("out1"), None)
            .unwrap();
        cache
            .set("check2", "key2", "failed", Some("out2"), None)
            .unwrap();
        cache
            .set("check3", "key3", "warnings", Some("out3"), None)
            .unwrap();

        assert_eq!(cache.get("check1", "key1").unwrap().status, "passed");
        assert_eq!(cache.get("check2", "key2").unwrap().status, "failed");
        assert_eq!(cache.get("check3", "key3").unwrap().status, "warnings");
    }

    #[test]
    fn test_cache_overwrite() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set("check", "key", "passed", Some("old"), None)
            .unwrap();
        cache
            .set("check", "key", "failed", Some("new"), None)
            .unwrap();

        let result = cache.get("check", "key").unwrap();
        assert_eq!(result.status, "failed");
        assert_eq!(result.output, Some("new".to_string()));
    }

    #[test]
    fn test_ts_hash_format() {
        let temp_dir = TempDir::new().unwrap();
        let hash = ts_hash(temp_dir.path());
        let parts: Vec<_> = hash.split('-').collect();
        assert_eq!(parts.len(), 1);
    }

    #[test]
    fn test_rust_hash_format() {
        let temp_dir = TempDir::new().unwrap();
        let hash = rust_hash(temp_dir.path());
        // Format: cargo_hash-src_hash
        let parts: Vec<_> = hash.split('-').collect();
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn test_hash_functions_use_16_byte_digest_segments() {
        let temp_dir = TempDir::new().unwrap();
        let ts_hash = ts_hash(temp_dir.path());
        assert_eq!(ts_hash.len(), 32);

        let rust_hash = rust_hash(temp_dir.path());
        let parts: Vec<_> = rust_hash.split('-').collect();
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|part| part.len() == 32));
    }

    #[test]
    fn test_python_hash_format() {
        let temp_dir = TempDir::new().unwrap();
        let hash = python_hash(temp_dir.path());
        // Format: config_hash-src_hash
        let parts: Vec<_> = hash.split('-').collect();
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn test_hash_functions_deterministic() {
        let temp_dir = TempDir::new().unwrap();

        let hash1 = ts_hash(temp_dir.path());
        let hash2 = ts_hash(temp_dir.path());
        assert_eq!(hash1, hash2);

        let hash1 = rust_hash(temp_dir.path());
        let hash2 = rust_hash(temp_dir.path());
        assert_eq!(hash1, hash2);

        let hash1 = python_hash(temp_dir.path());
        let hash2 = python_hash(temp_dir.path());
        assert_eq!(hash1, hash2);
    }

    #[test]
    fn test_cache_cleanup_runs() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        // Add more than 5 entries - cleanup should run without error
        for i in 0..8 {
            let result = cache.set(
                "check",
                &format!("key{}", i),
                "passed",
                Some("output"),
                None,
            );
            assert!(result.is_ok());
        }

        // Verify at least some entries exist
        let check_dir = temp_dir.path().join("check");
        let count = fs::read_dir(&check_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .count();

        assert!(count > 0, "Cache should have some entries");
    }

    #[test]
    fn test_hash_with_actual_files() {
        let temp_dir = TempDir::new().unwrap();

        // Create some TypeScript files
        fs::write(temp_dir.path().join("test.ts"), "const x = 1;").unwrap();

        let hash1 = ts_hash(temp_dir.path());

        // Modify the file
        fs::write(temp_dir.path().join("test.ts"), "const x = 2;").unwrap();

        let hash2 = ts_hash(temp_dir.path());

        // Hashes should be different (though git hash might be same if no git repo)
        // At minimum, the file hash part should differ
        assert!(!hash1.is_empty());
        assert!(!hash2.is_empty());
    }

    /// A workspace member's manifest is an input of the workspace build: a
    /// change to it alone, at any depth, changes the key.
    #[test]
    fn rust_hash_covers_every_member_manifest() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a/b/c/*\"]\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("a/b/c/member/src")).unwrap();
        fs::write(root.join("a/b/c/member/src/lib.rs"), "").unwrap();
        let manifest = root.join("a/b/c/member/Cargo.toml");
        fs::write(&manifest, "[package]\nname = \"member\"\n").unwrap();
        let before = rust_hash(root);
        fs::write(
            &manifest,
            "[package]\nname = \"member\"\n[features]\ndefault = [\"broken\"]\nbroken = []\n",
        )
        .unwrap();
        assert_ne!(before, rust_hash(root));
    }

    #[test]
    fn test_hash_files_escapes_repo_root_glob_metacharacters() {
        let temp_dir = tempfile::Builder::new()
            .prefix("repo[old]")
            .tempdir()
            .unwrap();

        fs::write(
            temp_dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();
        let first = rust_hash(temp_dir.path());

        fs::write(
            temp_dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let second = rust_hash(temp_dir.path());

        assert_ne!(
            first, second,
            "repo roots with glob metacharacters must still hash matched files"
        );
    }

    fn init_git_repo_with_commit() -> TempDir {
        let temp_dir = TempDir::new().unwrap();
        git_cmd()
            .args(["init", "-q"])
            .current_dir(temp_dir.path())
            .status()
            .unwrap();
        git_cmd()
            .args(["config", "user.email", "test@example.com"])
            .current_dir(temp_dir.path())
            .status()
            .unwrap();
        git_cmd()
            .args(["config", "user.name", "Test User"])
            .current_dir(temp_dir.path())
            .status()
            .unwrap();
        temp_dir
    }

    fn commit_all(repo_root: &Path, message: &str) {
        git_cmd()
            .args(["add", "."])
            .current_dir(repo_root)
            .status()
            .unwrap();
        git_cmd()
            .args(["commit", "-q", "-m", message])
            .current_dir(repo_root)
            .status()
            .unwrap();
    }

    #[test]
    fn rust_hash_ignores_head_changes_when_rust_inputs_do_not_change() {
        let repo = init_git_repo_with_commit();
        fs::write(
            repo.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::create_dir_all(repo.path().join("src")).unwrap();
        fs::write(repo.path().join("src/lib.rs"), "pub fn demo() {}\n").unwrap();
        fs::write(repo.path().join("README.md"), "first\n").unwrap();
        commit_all(repo.path(), "initial");

        let first = rust_hash(repo.path());

        fs::write(repo.path().join("README.md"), "second\n").unwrap();
        commit_all(repo.path(), "docs");

        let second = rust_hash(repo.path());
        assert_eq!(first, second);
    }

    #[test]
    fn ts_hash_ignores_head_changes_when_ts_inputs_do_not_change() {
        let repo = init_git_repo_with_commit();
        fs::write(repo.path().join("index.ts"), "export const x = 1;\n").unwrap();
        fs::write(repo.path().join("README.md"), "first\n").unwrap();
        commit_all(repo.path(), "initial");

        let first = ts_hash(repo.path());

        fs::write(repo.path().join("README.md"), "second\n").unwrap();
        commit_all(repo.path(), "docs");

        let second = ts_hash(repo.path());
        assert_eq!(first, second);
    }

    #[test]
    fn python_hash_ignores_head_changes_when_python_inputs_do_not_change() {
        let repo = init_git_repo_with_commit();
        fs::write(
            repo.path().join("pyproject.toml"),
            "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(repo.path().join("main.py"), "print('demo')\n").unwrap();
        fs::write(repo.path().join("README.md"), "first\n").unwrap();
        commit_all(repo.path(), "initial");

        let first = python_hash(repo.path());

        fs::write(repo.path().join("README.md"), "second\n").unwrap();
        commit_all(repo.path(), "docs");

        let second = python_hash(repo.path());
        assert_eq!(first, second);
    }

    #[test]
    fn test_cache_different_keys_same_check() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };

        cache
            .set("check", "key1", "passed", Some("out1"), None)
            .unwrap();
        cache
            .set("check", "key2", "failed", Some("out2"), None)
            .unwrap();

        let result1 = cache.get("check", "key1").unwrap();
        let result2 = cache.get("check", "key2").unwrap();

        assert_eq!(result1.status, "passed");
        assert_eq!(result2.status, "failed");
    }

    #[test]
    fn test_cache_struct_creation() {
        let temp_dir = TempDir::new().unwrap();
        let cache = Cache {
            dir: temp_dir.path().to_path_buf(),
            enabled: true,
        };
        assert!(cache.enabled);
        assert_eq!(cache.dir, temp_dir.path().to_path_buf());
    }
}
