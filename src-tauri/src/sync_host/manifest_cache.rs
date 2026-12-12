use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use crate::instance_data::{manifest_path, SyncSection};

#[derive(Clone)]
struct HostingPackageIndex {
    relative_dir: PathBuf,
    files: HashSet<String>,
}

#[derive(Clone)]
struct CachedHostingManifest {
    data_dir: PathBuf,
    manifest_mtime: SystemTime,
    packages: HashMap<String, HostingPackageIndex>,
    shader_packages: HashMap<String, HostingPackageIndex>,
    payload: ManifestPayload,
}

/// What clients fetch, prepared once per manifest instead of on each request: the manifest of a big list is tens
/// of megabytes of JSON, which compresses about tenfold
#[derive(Clone)]
pub struct ManifestPayload {
    /// manifest.json as it is on disk
    pub json: Arc<Vec<u8>>,
    pub gzip: Arc<Vec<u8>>,
    /// The summary at `/`, without `passwordRequired` (that follows the server's current password)
    pub summary: Arc<serde_json::Value>,
}

fn summary_of(manifest: &crate::instance_data::NerevarManifest) -> serde_json::Value {
    let packages: Vec<serde_json::Value> = manifest
        .packages
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id,
                "name": p.name,
                "relativeDir": p.relative_dir,
                "totalSizeBytes": p.total_size_bytes,
                "fileCount": p.file_count,
            })
        })
        .collect();
    serde_json::json!({
        "instanceId": manifest.instance_id,
        "instanceName": manifest.instance_name,
        "instanceDescription": manifest.instance_description,
        "tes3mpReleaseTag": manifest.tes3mp_release_tag,
        "totalDownloadBytes": manifest.total_download_bytes,
        "packageCount": packages.len(),
        "tes3mpServerPort": manifest.tes3mp_server_port,
        // Clients that have this manifest already skip downloading it again
        "generatedAt": manifest.generated_at,
        "packages": packages,
    })
}

#[derive(Default)]
pub struct HostingManifestCache {
    inner: Option<CachedHostingManifest>,
}

impl HostingManifestCache {
    pub fn clear(&mut self) {
        self.inner = None;
    }

    fn resolve(
        &self,
        data_dir: &Path,
        section: SyncSection,
        package_id: &str,
        relative_path: &str,
    ) -> Option<(PathBuf, PathBuf)> {
        let cache = self.inner.as_ref()?;
        if cache.data_dir != data_dir {
            return None;
        }

        let packages = match section {
            SyncSection::Data => &cache.packages,
            SyncSection::Shaders => &cache.shader_packages,
        };
        let package = packages.get(package_id)?;
        if !package.files.contains(relative_path) {
            return None;
        }

        Some((
            cache.data_dir.clone(),
            package.relative_dir.join(relative_path),
        ))
    }

    fn is_current(&self, data_dir: &Path, manifest_mtime: SystemTime) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|cache| cache.data_dir == data_dir && cache.manifest_mtime == manifest_mtime)
    }

    fn reload(&mut self, data_dir: &Path) -> Result<(), String> {
        let path = manifest_path(data_dir);
        let metadata = std::fs::metadata(&path)
            .map_err(|e| format!("Failed to read manifest metadata: {e}"))?;
        let manifest_mtime = metadata
            .modified()
            .map_err(|e| format!("Failed to read manifest modified time: {e}"))?;

        if self.is_current(data_dir, manifest_mtime) {
            return Ok(());
        }

        let json = std::fs::read(&path).map_err(|e| format!("Failed to read manifest: {e}"))?;
        let manifest: crate::instance_data::NerevarManifest =
            serde_json::from_slice(&json).map_err(|e| format!("Invalid manifest: {e}"))?;
        let gzip = {
            use std::io::Write;
            let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&json).map_err(|e| e.to_string())?;
            encoder.finish().map_err(|e| e.to_string())?
        };
        let payload = ManifestPayload {
            summary: Arc::new(summary_of(&manifest)),
            json: Arc::new(json),
            gzip: Arc::new(gzip),
        };
        let index = |packages: &[crate::instance_data::ManifestPackage]| {
            packages
                .iter()
                .map(|package| {
                    let files = package.files.iter().map(|file| file.path.clone()).collect();
                    (
                        package.id.clone(),
                        HostingPackageIndex { relative_dir: PathBuf::from(&package.relative_dir), files },
                    )
                })
                .collect::<HashMap<_, _>>()
        };

        self.inner = Some(CachedHostingManifest {
            data_dir: data_dir.to_path_buf(),
            manifest_mtime,
            packages: index(&manifest.packages),
            shader_packages: index(&manifest.shaders.packages),
            payload,
        });

        Ok(())
    }
}

pub type SharedHostingManifestCache = Arc<RwLock<HostingManifestCache>>;

pub fn new_shared_hosting_manifest_cache() -> SharedHostingManifestCache {
    Arc::new(RwLock::new(HostingManifestCache::default()))
}

fn manifest_mtime(data_dir: &Path) -> Result<SystemTime, String> {
    std::fs::metadata(manifest_path(data_dir))
        .map_err(|e| format!("Failed to read manifest metadata: {e}"))?
        .modified()
        .map_err(|e| format!("Failed to read manifest modified time: {e}"))
}

/// The hosted manifest as clients fetch it, reloaded when manifest.json changes
pub fn get_manifest_payload(cache: &SharedHostingManifestCache, data_dir: &Path) -> Result<ManifestPayload, String> {
    let manifest_mtime = manifest_mtime(data_dir)?;
    if let Ok(guard) = cache.read() {
        if guard.is_current(data_dir, manifest_mtime) {
            if let Some(cached) = guard.inner.as_ref() {
                return Ok(cached.payload.clone());
            }
        }
    }
    let mut guard = cache.write().map_err(|_| "Manifest cache lock poisoned".to_string())?;
    if !guard.is_current(data_dir, manifest_mtime) {
        guard.reload(data_dir)?;
    }
    guard.inner.as_ref().map(|cached| cached.payload.clone()).ok_or_else(|| "No manifest".to_string())
}

pub fn get_package_file_path(
    cache: &SharedHostingManifestCache,
    data_dir: &Path,
    section: SyncSection,
    package_id: &str,
    relative_path: &str,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let path = manifest_path(data_dir);
    let manifest_mtime = std::fs::metadata(&path)
        .map_err(|e| format!("Failed to read manifest metadata: {e}"))?
        .modified()
        .map_err(|e| format!("Failed to read manifest modified time: {e}"))?;

    if let Ok(guard) = cache.read() {
        if guard.is_current(data_dir, manifest_mtime) {
            return Ok(guard.resolve(data_dir, section, package_id, relative_path));
        }
    }

    let mut guard = cache
        .write()
        .map_err(|_| "Manifest cache lock poisoned".to_string())?;
    if !guard.is_current(data_dir, manifest_mtime) {
        guard.reload(data_dir)?;
    }

    Ok(guard.resolve(data_dir, section, package_id, relative_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_reuses_loaded_manifest_until_mtime_changes() {
        let cache = new_shared_hosting_manifest_cache();
        let data_dir = std::env::temp_dir().join(format!("nerevar-manifest-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&data_dir).unwrap();

        let manifest_path = manifest_path(&data_dir);
        std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
        std::fs::write(
            &manifest_path,
            r#"{
                "version": 1,
                "instanceId": "test",
                "instanceName": "test",
                "generatedAt": "now",
                "packages": [{
                    "id": "pkg-1",
                    "name": "pkg-1",
                    "kind": "mod",
                    "relativeDir": "mods/foo",
                    "priority": 0,
                    "treeChecksum": "sha256:tree",
                    "totalSizeBytes": 1,
                    "fileCount": 1,
                    "files": [{ "path": "a.txt", "size": 1, "checksum": "sha256:a" }],
                    "plugins": []
                }],
                "resolved": { "encoding": "win1252", "dataPaths": [], "content": [] },
                "totalDownloadBytes": 1,
                "tes3mpServerPort": 25565,
                "tes3mpServerPassword": "",
                "requiredDataFiles": []
            }"#,
        )
        .unwrap();

        let resolved = get_package_file_path(&cache, &data_dir, SyncSection::Data, "pkg-1", "a.txt").unwrap();
        assert!(resolved.is_some());
        // Data packages aren't served as shaders
        assert!(get_package_file_path(&cache, &data_dir, SyncSection::Shaders, "pkg-1", "a.txt").unwrap().is_none());

        let read_guard = cache.read().unwrap();
        assert!(read_guard.inner.is_some());
        drop(read_guard);

        let resolved_again =
            get_package_file_path(&cache, &data_dir, SyncSection::Data, "pkg-1", "a.txt").unwrap();
        assert_eq!(resolved, resolved_again);

        let _ = std::fs::remove_dir_all(&data_dir);
    }
}
