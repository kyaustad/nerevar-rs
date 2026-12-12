use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use rayon::prelude::*;
use sha2::{Digest, Sha256};

use super::progress::{BackgroundOperationPhase, ProgressEmitter};
use super::types::ManifestFileEntry;

pub struct PackageHashResult {
    pub tree_checksum: String,
    pub files: Vec<ManifestFileEntry>,
    pub total_size_bytes: u64,
}

#[derive(Clone)]
struct HashedFile {
    relative: String,
    size: u64,
    content_checksum: String,
    tree_leaf: [u8; 32],
}

#[derive(Clone)]
struct CachedHash {
    size: u64,
    modified: u128,
    content_checksum: String,
    tree_leaf: [u8; 32],
}

/// The hashes of the host's files from earlier manifest builds, reused while a file keeps its size and
/// modification time: rebuilding the manifest after changing a few mods then only reads those mods' files instead
/// of every file of the list. Kept in `.nerevar/hash-cache.tsv`.
pub struct HashCache {
    path: PathBuf,
    entries: Mutex<HashMap<String, CachedHash>>,
    used: Mutex<HashMap<String, CachedHash>>,
    changed: AtomicBool,
}

impl HashCache {
    pub fn load(path: PathBuf) -> Self {
        let mut entries = HashMap::new();
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                let fields: Vec<&str> = line.split('\t').collect();
                let [key, size, modified, checksum, leaf] = fields[..] else { continue };
                let (Ok(size), Ok(modified), Some(leaf)) = (size.parse(), modified.parse(), hex_decode_32(leaf)) else {
                    continue;
                };
                entries.insert(
                    key.to_string(),
                    CachedHash { size, modified, content_checksum: checksum.to_string(), tree_leaf: leaf },
                );
            }
        }
        Self { path, entries: Mutex::new(entries), used: Mutex::new(HashMap::new()), changed: AtomicBool::new(false) }
    }

    fn key(package_dir: &Path, relative: &str) -> String {
        format!("{}\x1f{relative}", package_dir.to_string_lossy())
    }

    fn get(&self, key: &str, size: u64, modified: u128) -> Option<CachedHash> {
        let entries = self.entries.lock().ok()?;
        let hit = entries.get(key).filter(|cached| cached.size == size && cached.modified == modified)?.clone();
        drop(entries);
        if let Ok(mut used) = self.used.lock() {
            used.insert(key.to_string(), hit.clone());
        }
        Some(hit)
    }

    fn put(&self, key: String, hash: CachedHash) {
        self.changed.store(true, Ordering::Relaxed);
        if let Ok(mut used) = self.used.lock() {
            used.insert(key, hash);
        }
    }

    /// Writes the files this build saw (dropping files that are gone), when anything changed
    pub fn save(&self) -> Result<(), String> {
        let used = self.used.lock().map_err(|_| "Hash cache lock poisoned".to_string())?;
        let dropped = self.entries.lock().map(|entries| entries.len() != used.len()).unwrap_or(true);
        if !self.changed.load(Ordering::Relaxed) && !dropped {
            return Ok(());
        }
        let mut text = String::with_capacity(used.len() * 160);
        for (key, hash) in used.iter() {
            let _ = writeln!(
                text,
                "{key}\t{}\t{}\t{}\t{}",
                hash.size,
                hash.modified,
                hash.content_checksum,
                hex_encode(hash.tree_leaf)
            );
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temp = self.path.with_extension("tsv.tmp");
        std::fs::write(&temp, text).map_err(|e| format!("Failed to write the hash cache: {e}"))?;
        std::fs::rename(&temp, &self.path).map_err(|e| format!("Failed to write the hash cache: {e}"))
    }
}

fn hex_decode_32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

fn modified_nanos(metadata: &std::fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

/// Hash every file in a package directory once, producing both the tree fingerprint and
/// per-file manifest entries.
pub fn hash_package_directory(
    package_dir: &Path,
    progress: Option<Arc<Mutex<ProgressEmitter>>>,
    cache: Option<&HashCache>,
) -> Result<PackageHashResult, String> {
    let mut paths = Vec::new();
    collect_files(package_dir, package_dir, &mut paths)?;
    paths.sort_by(|a, b| a.relative.cmp(&b.relative));

    let total = paths.len() as u64;
    let hashed: Result<Vec<HashedFile>, String> = paths
        .par_iter()
        .enumerate()
        .map(|(index, listed)| {
            let (relative, path) = (&listed.relative, &listed.path);
            if let Some(emitter) = progress.as_ref() {
                if let Ok(mut guard) = emitter.lock() {
                    guard.emit(
                        BackgroundOperationPhase::HashingFiles,
                        format!("Hashing files ({}/{})", index + 1, total),
                        index as u64 + 1,
                        total,
                        Some(relative.clone()),
                        false,
                    );
                }
            }
            match cache {
                Some(cache) => {
                    let key = HashCache::key(package_dir, relative);
                    let modified = listed.modified;
                    if let Some(hit) = cache.get(&key, listed.size, modified) {
                        return Ok(HashedFile {
                            relative: relative.clone(),
                            size: hit.size,
                            content_checksum: hit.content_checksum,
                            tree_leaf: hit.tree_leaf,
                        });
                    }
                    let hashed = hash_file_single_pass(relative, path)?;
                    cache.put(
                        key,
                        CachedHash {
                            size: hashed.size,
                            modified,
                            content_checksum: hashed.content_checksum.clone(),
                            tree_leaf: hashed.tree_leaf,
                        },
                    );
                    Ok(hashed)
                }
                None => hash_file_single_pass(relative, path),
            }
        })
        .collect();

    let mut hashed = hashed?;
    hashed.sort_by(|a, b| a.relative.cmp(&b.relative));

    let mut tree = Sha256::new();
    let mut files = Vec::with_capacity(hashed.len());
    let mut total_size_bytes = 0u64;

    for entry in hashed {
        tree.update(entry.tree_leaf);
        total_size_bytes += entry.size;
        files.push(ManifestFileEntry {
            path: entry.relative,
            size: entry.size,
            checksum: entry.content_checksum,
        });
    }

    Ok(PackageHashResult {
        tree_checksum: format!("sha256:{}", hex_encode(tree.finalize())),
        files,
        total_size_bytes,
    })
}

/// Deterministic SHA-256 over all files in `dir` (relative path + contents), for change detection.
#[cfg(test)]
pub fn directory_tree_checksum(
    dir: &Path,
    progress: &mut Option<ProgressEmitter>,
) -> Result<String, String> {
    let shared = progress.take().map(|emitter| Arc::new(Mutex::new(emitter)));
    let result = hash_package_directory(dir, shared, None)?;
    Ok(result.tree_checksum)
}

#[cfg(test)]
pub fn file_checksum(path: &Path) -> Result<String, String> {
    let relative = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_string();
    Ok(hash_file_single_pass(&relative, path)?.content_checksum)
}

fn hash_file_single_pass(relative: &str, path: &Path) -> Result<HashedFile, String> {
    let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let mut file = File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;

    let mut tree_leaf_hasher = Sha256::new();
    tree_leaf_hasher.update(relative.as_bytes());
    tree_leaf_hasher.update([0u8]);

    let mut content_hasher = Sha256::new();
    let mut buffer = [0u8; 65536];

    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        tree_leaf_hasher.update(chunk);
        content_hasher.update(chunk);
    }

    Ok(HashedFile {
        relative: relative.to_string(),
        size: metadata.len(),
        content_checksum: format!("sha256:{}", hex_encode(content_hasher.finalize())),
        tree_leaf: tree_leaf_hasher.finalize().into(),
    })
}

/// Programs that come with some mods (the MOMW Tools Pack's tools) aren't synced: OpenMW never loads them.
pub fn is_program(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ["exe", "dll", "so", "dylib"].iter().any(|program| ext.eq_ignore_ascii_case(program)))
}

struct ListedFile {
    relative: String,
    path: PathBuf,
    size: u64,
    modified: u128,
}

/// The package's files with their size and time. On Windows the directory listing already carries both, so a
/// package of tens of thousands of files is listed without a file system call per file.
fn collect_files(root: &Path, current: &Path, out: &mut Vec<ListedFile>) -> Result<(), String> {
    let entries = std::fs::read_dir(current)
        .map_err(|e| format!("Failed to read directory {}: {e}", current.display()))?;

    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let file_type = entry.file_type().map_err(|e| e.to_string())?;
        let path = entry.path();
        // Links are followed, like before
        let (is_dir, metadata) = if file_type.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(metadata) => (metadata.is_dir(), Some(metadata)),
                Err(_) => continue,
            }
        } else {
            (file_type.is_dir(), None)
        };
        if is_dir {
            collect_files(root, &path, out)?;
        } else if !is_program(&path) {
            let metadata = match metadata {
                Some(metadata) => metadata,
                None => entry.metadata().map_err(|e| e.to_string())?,
            };
            if !metadata.is_file() {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .map_err(|_| "Path prefix error".to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            out.push(ListedFile { relative, path, size: metadata.len(), modified: modified_nanos(&metadata) });
        }
    }

    Ok(())
}

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .fold(String::new(), |mut acc, b| {
            write!(acc, "{b:02x}").unwrap();
            acc
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// `NEREVAR_BENCH_DIR=<package folder> cargo test --release --lib bench_hash_cache -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_hash_cache() {
        let Ok(dir) = std::env::var("NEREVAR_BENCH_DIR") else { return };
        let dir = PathBuf::from(dir);
        let cache_path = std::env::temp_dir().join(format!("nerevar-bench-cache-{}.tsv", std::process::id()));
        let timed = |label: &str, cache: Option<&HashCache>| {
            let start = std::time::Instant::now();
            let result = hash_package_directory(&dir, None, cache).unwrap();
            println!(
                "{label}: {} files, {:.2} GB in {:.2?}",
                result.files.len(),
                result.total_size_bytes as f64 / 1e9,
                start.elapsed()
            );
            result.tree_checksum
        };
        let plain = timed("no cache", None);
        let cache = HashCache::load(cache_path.clone());
        let first = timed("cache, first build", Some(&cache));
        cache.save().unwrap();
        let cache = HashCache::load(cache_path.clone());
        let second = timed("cache, next build", Some(&cache));
        assert_eq!(plain, first);
        assert_eq!(first, second);
        let _ = fs::remove_file(cache_path);
    }

    #[test]
    fn hash_cache_reuses_unchanged_files_and_rehashes_changed_ones() {
        let dir = std::env::temp_dir().join(format!("nerevar-hash-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("pkg")).unwrap();
        fs::write(dir.join("pkg/a.esp"), b"alpha").unwrap();
        fs::write(dir.join("pkg/b.esp"), b"beta").unwrap();
        let cache_path = dir.join("hash-cache.tsv");

        let uncached = hash_package_directory(&dir.join("pkg"), None, None).unwrap();
        let cache = HashCache::load(cache_path.clone());
        let first = hash_package_directory(&dir.join("pkg"), None, Some(&cache)).unwrap();
        cache.save().unwrap();
        assert_eq!(first.tree_checksum, uncached.tree_checksum);

        // Loaded again, the cache gives the same results
        let cache = HashCache::load(cache_path.clone());
        let second = hash_package_directory(&dir.join("pkg"), None, Some(&cache)).unwrap();
        assert_eq!(second.tree_checksum, first.tree_checksum);

        // A changed file (same size, newer time) is hashed again
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.join("pkg/b.esp"), b"BETA").unwrap();
        let third = hash_package_directory(&dir.join("pkg"), None, Some(&cache)).unwrap();
        let fresh = hash_package_directory(&dir.join("pkg"), None, None).unwrap();
        assert_eq!(third.tree_checksum, fresh.tree_checksum);
        assert_ne!(third.tree_checksum, first.tree_checksum);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hash_package_matches_legacy_tree_and_file_checksums() {
        let dir = std::env::temp_dir().join(format!("nerevar-hash-package-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("a.esp"), b"alpha").unwrap();
        fs::write(dir.join("nested/b.esp"), b"beta").unwrap();

        let package = hash_package_directory(&dir, None, None).unwrap();
        let legacy_tree = {
            let mut progress = None;
            directory_tree_checksum(&dir, &mut progress).unwrap()
        };

        assert_eq!(package.tree_checksum, legacy_tree);
        assert_eq!(package.files.len(), 2);
        assert_eq!(package.total_size_bytes, 9); // "alpha" + "beta"

        for file in &package.files {
            let path = dir.join(&file.path);
            assert_eq!(file.checksum, file_checksum(&path).unwrap());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
