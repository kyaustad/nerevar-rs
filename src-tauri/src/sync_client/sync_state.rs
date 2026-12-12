use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::instance_data::{manifest_path, ManifestFileEntry, NerevarManifest};
use crate::sync_client::types::InstanceSyncStatus;

const SYNC_STATE_FILE: &str = "sync-state.json";
/// The state lists every verified file, so it's saved on a timer rather than after a number of files: big lists
/// would otherwise rewrite a file of tens of megabytes thousands of times during a first sync.
const SAVE_INTERVAL: Duration = Duration::from_secs(5);
/// 2: files are keyed by their package's folder (where they are) instead of the package id, so a new manifest from
/// the host keeps every file that didn't change
const SYNC_STATE_VERSION: u32 = 2;

fn sync_state_path(data_dir: &Path) -> PathBuf {
    manifest_path(data_dir)
        .parent()
        .map(|dir| dir.join(SYNC_STATE_FILE))
        .unwrap_or_else(|| data_dir.join(SYNC_STATE_FILE))
}

/// `package_dir` is the package's `relative_dir`: the key says where the verified file is
fn file_key(package_dir: &str, relative_path: &str) -> String {
    format!("{package_dir}\x1f{relative_path}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SyncStateFile {
    #[serde(default)]
    pub version: u32,
    pub manifest_generated_at: String,
    pub completed: HashMap<String, String>,
}

impl SyncStateFile {
    fn new(manifest: &NerevarManifest) -> Self {
        Self {
            version: SYNC_STATE_VERSION,
            manifest_generated_at: manifest.generated_at.clone(),
            completed: HashMap::new(),
        }
    }

    fn matches_manifest(&self, manifest: &NerevarManifest) -> bool {
        self.manifest_generated_at == manifest.generated_at
    }

    fn is_verified(&self, package_dir: &str, entry: &ManifestFileEntry) -> bool {
        is_verified_in(&self.completed, package_dir, entry)
    }

    /// A new manifest from the host: keeps the files it still has, at the same place with the same checksum, so
    /// only what changed is downloaded or checked again
    fn carry_over(mut self, manifest: &NerevarManifest) -> Self {
        let mut kept = HashMap::new();
        if self.version == SYNC_STATE_VERSION {
            for package in manifest.all_packages() {
                for file in &package.files {
                    let key = file_key(&package.relative_dir, &file.path);
                    if let Some(checksum) = self.completed.remove(&key) {
                        if checksum == file.checksum {
                            kept.insert(key, checksum);
                        }
                    }
                }
            }
        }
        self.version = SYNC_STATE_VERSION;
        self.manifest_generated_at = manifest.generated_at.clone();
        self.completed = kept;
        self
    }
}

pub fn is_verified_in(
    completed: &HashMap<String, String>,
    package_dir: &str,
    entry: &ManifestFileEntry,
) -> bool {
    completed
        .get(&file_key(package_dir, &entry.path))
        .is_some_and(|checksum| checksum == &entry.checksum)
}

pub fn count_verified_in_manifest(
    manifest: &NerevarManifest,
    completed: &HashMap<String, String>,
) -> (u64, u64) {
    let mut bytes = 0u64;
    let mut files = 0u64;
    for package in manifest.all_packages() {
        for file in &package.files {
            if is_verified_in(completed, &package.relative_dir, file) {
                bytes = bytes.saturating_add(file.size);
                files += 1;
            }
        }
    }
    (bytes, files)
}

pub fn load_sync_state(data_dir: &Path, manifest: &NerevarManifest) -> Result<SyncStateFile, String> {
    let path = sync_state_path(data_dir);
    if !path.is_file() {
        return Ok(SyncStateFile::new(manifest));
    }

    let contents =
        std::fs::read_to_string(&path).map_err(|e| format!("Failed to read sync state: {e}"))?;
    let mut state: SyncStateFile =
        serde_json::from_str(&contents).map_err(|e| format!("Invalid sync-state.json: {e}"))?;

    if !state.matches_manifest(manifest) || state.version != SYNC_STATE_VERSION {
        state = state.carry_over(manifest);
        save_sync_state_file(data_dir, &state)?;
    }

    Ok(state)
}

pub(crate) fn save_sync_state_file(data_dir: &Path, state: &SyncStateFile) -> Result<(), String> {
    let path = sync_state_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    // Written next to the old one and renamed over it, so a crash mid-save can't lose the progress
    let json = serde_json::to_vec(state).map_err(|e| e.to_string())?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, json).map_err(|e| format!("Failed to write sync state: {e}"))?;
    std::fs::rename(&temp, &path).map_err(|e| format!("Failed to write sync state: {e}"))?;
    Ok(())
}

pub fn clear_sync_state(data_dir: &Path) -> Result<(), String> {
    let path = sync_state_path(data_dir);
    if path.is_file() {
        std::fs::remove_file(&path).map_err(|e| format!("Failed to clear sync state: {e}"))?;
    }
    Ok(())
}

pub fn sync_is_complete(state: &SyncStateFile, manifest: &NerevarManifest) -> bool {
    if !state.matches_manifest(manifest) {
        return false;
    }

    for package in manifest.all_packages() {
        for file in &package.files {
            if !state.is_verified(&package.relative_dir, file) {
                return false;
            }
        }
    }

    true
}

pub struct SharedSyncState {
    data_dir: PathBuf,
    inner: Mutex<SyncStateFile>,
    dirty: Mutex<bool>,
    last_save: Mutex<Instant>,
}

impl SharedSyncState {
    pub fn load(data_dir: &Path, manifest: &NerevarManifest) -> Result<Arc<Self>, String> {
        let state = load_sync_state(data_dir, manifest)?;
        Ok(Arc::new(Self {
            data_dir: data_dir.to_path_buf(),
            inner: Mutex::new(state),
            dirty: Mutex::new(false),
            last_save: Mutex::new(Instant::now()),
        }))
    }

    pub fn is_verified(&self, package_dir: &str, entry: &ManifestFileEntry) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return false;
        };
        guard.is_verified(package_dir, entry)
    }

    pub fn completed_snapshot(&self) -> HashMap<String, String> {
        self.inner
            .lock()
            .map(|guard| guard.completed.clone())
            .unwrap_or_default()
    }

    pub fn mark_verified(
        &self,
        package_dir: &str,
        entry: &ManifestFileEntry,
        checksum: &str,
    ) -> Result<(), String> {
        {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "Sync state lock poisoned".to_string())?;
            guard
                .completed
                .insert(file_key(package_dir, &entry.path), checksum.to_string());
        }

        if let Ok(mut dirty) = self.dirty.lock() {
            *dirty = true;
        }

        let due = self
            .last_save
            .lock()
            .map(|last| last.elapsed() >= SAVE_INTERVAL)
            .unwrap_or(true);
        if due {
            self.flush()?;
        }

        Ok(())
    }

    pub fn mark_verified_batch(
        &self,
        items: &[(String, ManifestFileEntry, String)],
    ) -> Result<(), String> {
        if items.is_empty() {
            return Ok(());
        }

        {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| "Sync state lock poisoned".to_string())?;
            for (package_dir, entry, checksum) in items {
                guard
                    .completed
                    .insert(file_key(package_dir, &entry.path), checksum.clone());
            }
        }

        if let Ok(mut dirty) = self.dirty.lock() {
            *dirty = true;
        }
        self.flush()
    }

    pub fn flush(&self) -> Result<(), String> {
        let should_save = self.dirty.lock().map(|mut dirty| {
            if *dirty {
                *dirty = false;
                true
            } else {
                false
            }
        });

        if should_save.ok() == Some(true) {
            // Serialized under the lock, written without it, so downloads keep going during the write
            let snapshot = {
                let guard = self
                    .inner
                    .lock()
                    .map_err(|_| "Sync state lock poisoned".to_string())?;
                guard.clone()
            };
            if let Ok(mut last) = self.last_save.lock() {
                *last = Instant::now();
            }
            save_sync_state_file(&self.data_dir, &snapshot)?;
        }

        Ok(())
    }
}

pub fn hash_file_checksum(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];

    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    Ok(format!("sha256:{}", hex_encode(hasher.finalize())))
}

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct AdoptCandidate {
    package_id: String,
    entry: ManifestFileEntry,
    path: PathBuf,
}

/// Progress: `(bytes_verified, bytes_total, files_verified, files_total, current_file)`.
pub type AdoptProgressFn = Box<dyn Fn(u64, u64, u64, u64, Option<&str>) + Send + Sync>;

/// Files on disk from an older sync that are not yet in sync-state.
pub fn adopt_existing_files_into_state(
    data_dir: &Path,
    manifest: &NerevarManifest,
    state: &SharedSyncState,
    package_abs: fn(&Path, &str) -> PathBuf,
    progress: Option<AdoptProgressFn>,
) -> Result<u64, String> {
    let completed = state.completed_snapshot();
    let (bytes_already_verified, files_already_verified) =
        count_verified_in_manifest(manifest, &completed);
    let bytes_total = manifest.total_download_bytes.max(1);
    let files_total = manifest
        .all_packages()
        .map(|package| package.files.len() as u64)
        .sum();

    if let Some(ref emit) = progress {
        emit(
            bytes_already_verified,
            bytes_total,
            files_already_verified,
            files_total,
            None,
        );
    }

    let mut candidates = Vec::new();
    for package in manifest.all_packages() {
        let package_dir = package_abs(data_dir, &package.relative_dir);
        for entry in &package.files {
            if is_verified_in(&completed, &package.relative_dir, entry) {
                continue;
            }

            let dest = package_dir.join(&entry.path);
            let Ok(metadata) = std::fs::metadata(&dest) else {
                continue;
            };
            if !metadata.is_file() || metadata.len() != entry.size {
                continue;
            }

            candidates.push(AdoptCandidate {
                package_id: package.relative_dir.clone(),
                entry: entry.clone(),
                path: dest,
            });
        }
    }

    if candidates.is_empty() {
        return Ok(bytes_already_verified);
    }

    let bytes_newly_verified = Arc::new(AtomicU64::new(0));
    let files_newly_verified = Arc::new(AtomicU64::new(0));
    let candidates_total = candidates.len() as u64;
    let progress_counter = Arc::new(AtomicU64::new(0));

    let adopted_items: Vec<(String, ManifestFileEntry, String)> = candidates
        .par_iter()
        .map(|candidate| {
            let checksum = hash_file_checksum(&candidate.path)?;
            let processed = progress_counter.fetch_add(1, Ordering::Relaxed) + 1;

            let adopted = if checksum == candidate.entry.checksum {
                bytes_newly_verified.fetch_add(candidate.entry.size, Ordering::Relaxed);
                files_newly_verified.fetch_add(1, Ordering::Relaxed);
                Some((
                    candidate.package_id.clone(),
                    candidate.entry.clone(),
                    checksum,
                ))
            } else {
                None
            };

            if let Some(ref emit) = progress {
                if processed == candidates_total || processed % 32 == 0 {
                    let bytes_verified = bytes_already_verified
                        + bytes_newly_verified.load(Ordering::Relaxed);
                    let files_verified = files_already_verified
                        + files_newly_verified.load(Ordering::Relaxed);
                    emit(
                        bytes_verified,
                        bytes_total,
                        files_verified,
                        files_total,
                        Some(candidate.entry.path.as_str()),
                    );
                }
            }

            Ok::<Option<(String, ManifestFileEntry, String)>, String>(adopted)
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();

    state.mark_verified_batch(&adopted_items)?;

    let bytes_verified = bytes_already_verified + bytes_newly_verified.load(Ordering::Relaxed);
    let files_verified = files_already_verified + files_newly_verified.load(Ordering::Relaxed);
    if let Some(ref emit) = progress {
        emit(
            bytes_verified,
            bytes_total,
            files_verified,
            files_total,
            None,
        );
    }

    Ok(bytes_verified)
}

pub fn instance_sync_status_absent() -> InstanceSyncStatus {
    InstanceSyncStatus {
        has_manifest: false,
        can_resume: false,
        is_complete: false,
        bytes_verified: 0,
        bytes_total: 0,
        files_verified: 0,
        files_total: 0,
        percent_complete: 0,
    }
}

pub fn instance_sync_status(data_dir: &Path, manifest: &NerevarManifest) -> Result<InstanceSyncStatus, String> {
    let state = load_sync_state(data_dir, manifest)?;
    let mut files_verified = 0u32;
    let mut bytes_verified = 0u64;
    let mut files_total = 0u32;
    let mut bytes_total = 0u64;

    for package in manifest.all_packages() {
        for file in &package.files {
            files_total += 1;
            bytes_total = bytes_total.saturating_add(file.size);
            if state.is_verified(&package.relative_dir, file) {
                files_verified += 1;
                bytes_verified = bytes_verified.saturating_add(file.size);
            }
        }
    }

    let is_complete = sync_is_complete(&state, manifest);
    let percent_complete = if bytes_total > 0 {
        ((bytes_verified.min(bytes_total) * 100) / bytes_total).min(100) as u8
    } else {
        0
    };
    let can_resume = !is_complete && bytes_verified > 0;

    Ok(InstanceSyncStatus {
        has_manifest: true,
        can_resume,
        is_complete,
        bytes_verified,
        bytes_total,
        files_verified,
        files_total,
        percent_complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_key_is_stable() {
        assert_eq!(file_key("pkg", "textures/a.dds"), "pkg\x1ftextures/a.dds");
    }
}
