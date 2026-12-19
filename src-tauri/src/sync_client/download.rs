use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::Client;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;
use tokio::task::JoinSet;

use crate::instance_data::{package_abs_path, ManifestFileEntry, NerevarManifest, SyncSection};
use crate::sync_paths::normalize_manifest_file_path;
use crate::sync_auth::SYNC_PASSWORD_HEADER;

use super::sync_state::{
    adopt_existing_files_into_state, clear_sync_state, count_verified_in_manifest, is_verified_in,
    SharedSyncState,
};
use super::progress::emit_sync_progress;
use super::types::SyncPhase;

const MAX_CONCURRENT_DOWNLOADS: usize = 16;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Fewer, larger writes: tokio runs each file write on its blocking pool
const WRITE_BUFFER_BYTES: usize = 1 << 20;
/// A dropped connection or a busy host retries the file instead of stopping the whole sync
/// Six attempts with doubling waits ride out about half a minute without the host (a router restart, Wi-Fi
/// dropping); after that the sync stops with its progress saved, to resume later
const DOWNLOAD_ATTEMPTS: u32 = 6;
/// A connection that stops sending is dropped instead of hanging forever
const READ_TIMEOUT: Duration = Duration::from_secs(60);

fn user_agent() -> String {
    format!("Nerevar-{}", env!("CARGO_PKG_VERSION"))
}

fn sync_download_client() -> Result<Client, String> {
    Client::builder()
        .pool_max_idle_per_host(MAX_CONCURRENT_DOWNLOADS)
        .tcp_nodelay(true)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .map_err(|e| format!("Failed to create download client: {e}"))
}

pub enum DownloadOutcome {
    Complete { bytes_done: u64 },
    Cancelled { bytes_done: u64, bytes_total: u64 },
}

struct ProgressThrottler {
    last_emit: Mutex<Instant>,
}

impl ProgressThrottler {
    fn new() -> Self {
        Self {
            last_emit: Mutex::new(Instant::now() - PROGRESS_EMIT_INTERVAL),
        }
    }

    fn should_emit(&self) -> bool {
        let Ok(mut last_emit) = self.last_emit.lock() else {
            return true;
        };
        if last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
            *last_emit = Instant::now();
            true
        } else {
            false
        }
    }
}

fn maybe_emit_progress(
    throttler: &ProgressThrottler,
    app: &AppHandle,
    instance_id: &str,
    phase: SyncPhase,
    message: impl Into<String>,
    bytes_done: u64,
    bytes_total: u64,
    files_done: u64,
    files_total: u64,
    current_file: Option<String>,
    force: bool,
) {
    if force || throttler.should_emit() {
        emit_sync_progress(
            app,
            instance_id,
            phase,
            message,
            bytes_done,
            bytes_total,
            files_done,
            files_total,
            current_file,
        );
    }
}

fn base_url(host: &str, port: u16) -> String {
    let host = host.trim().trim_end_matches('/');
    format!("http://{host}:{port}")
}

struct DownloadJob {
    /// The package's relative_dir, which keys the sync state
    package_dir: String,
    file_entry: ManifestFileEntry,
    dest: PathBuf,
    url: String,
}

struct JobQueue {
    jobs: Vec<DownloadJob>,
    next: AtomicUsize,
}

impl JobQueue {
    fn new(jobs: Vec<DownloadJob>) -> Self {
        Self {
            jobs,
            next: AtomicUsize::new(0),
        }
    }

    fn pop(&self) -> Option<&DownloadJob> {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        self.jobs.get(index)
    }
}

fn part_path(dest: &Path) -> PathBuf {
    dest.with_file_name(format!(
        "{}.nerevar-part",
        dest.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("download")
    ))
}

fn count_verified_bytes(manifest: &NerevarManifest, completed: &std::collections::HashMap<String, String>) -> u64 {
    count_verified_in_manifest(manifest, completed).0
}

fn manifest_file_count(manifest: &NerevarManifest) -> u64 {
    manifest
        .packages
        .iter()
        .map(|package| package.files.len() as u64)
        .sum()
}

fn collect_download_jobs(
    data_dir: &Path,
    manifest: &NerevarManifest,
    section: SyncSection,
    host: &str,
    port: u16,
    force: bool,
    completed: &std::collections::HashMap<String, String>,
) -> Result<Vec<DownloadJob>, String> {
    let base = base_url(host, port);
    let mut jobs = Vec::new();

    for package in &manifest.packages {
        let package_dir = package_abs_path(data_dir, &package.relative_dir);
        std::fs::create_dir_all(&package_dir)
            .map_err(|e| format!("Failed to create {}: {e}", package_dir.display()))?;

        for file_entry in &package.files {
            if !force && is_verified_in(completed, &package.relative_dir, file_entry) {
                continue;
            }

            let dest = package_dir.join(&file_entry.path);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }

            // A part left by a dropped connection or a closed app is resumed; a forced sync starts over
            if force {
                let _ = std::fs::remove_file(part_path(&dest));
            }

            let normalized_path = normalize_manifest_file_path(&file_entry.path)
                .map_err(|reason| {
                    format!(
                        "Invalid manifest path for {} / {}: {reason}",
                        package.id, file_entry.path
                    )
                })?;

            let url = format!(
                "{}/{}/{}/files/{}",
                base,
                section.route(),
                urlencoding::encode(&package.id),
                encode_path_segments(&normalized_path)
            );

            jobs.push(DownloadJob {
                package_dir: package.relative_dir.clone(),
                file_entry: file_entry.clone(),
                dest,
                url,
            });
        }
    }

    Ok(jobs)
}

/// Hashes what a part file already holds, to carry on from its end
async fn hash_part(path: &Path, hasher: &mut Sha256) -> Result<u64, String> {
    use tokio::io::AsyncReadExt;
    let mut file = File::open(path).await.map_err(|e| format!("Failed to open {}: {e}", path.display()))?;
    let mut buffer = vec![0u8; WRITE_BUFFER_BYTES];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer).await.map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        if read == 0 {
            return Ok(total);
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
}

/// Downloads one file into `<name>.nerevar-part`, checks its size and checksum, then renames it into place.
///
/// A part file is kept when the download stops (cancel, dropped connection, closed app) and the next attempt asks
/// the host for the rest only (an HTTP range), so big archives don't start over. Returns the file's size.
async fn download_one_file(
    client: &Client,
    sync_password: Option<&str>,
    job: &DownloadJob,
    state: &SharedSyncState,
    cancel: &AtomicBool,
) -> Result<u64, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Sync cancelled".to_string());
    }
    if let Some(parent) = job.dest.parent() {
        fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
    }
    let expected = job.file_entry.size;
    let temp_path = part_path(&job.dest);

    // What an earlier attempt left
    let mut hasher = Sha256::new();
    let mut have = match fs::metadata(&temp_path).await {
        Ok(meta) if meta.len() > 0 && meta.len() <= expected => hash_part(&temp_path, &mut hasher).await?,
        Ok(_) => {
            let _ = fs::remove_file(&temp_path).await;
            0
        }
        Err(_) => 0,
    };
    if have > 0 && have == expected {
        // Fully downloaded before the app closed: only the rename was missing
        return finish_download(job, state, &temp_path, hasher).await;
    }
    if have == 0 {
        hasher = Sha256::new();
    }

    let mut request = client.get(&job.url).header("User-Agent", user_agent());
    if let Some(password) = sync_password.filter(|value| !value.is_empty()) {
        request = request.header(SYNC_PASSWORD_HEADER, password);
    }
    if have > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }

    let mut response = request
        .send()
        .await
        .map_err(|e| format!("Failed to download {}: {e}", job.file_entry.path))?;

    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err("Sync password required or incorrect".to_string());
    }
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let detail = if body.is_empty() { String::new() } else { format!(" — {body}") };
        return Err(format!("Failed to download {} (HTTP {status}){detail}", job.file_entry.path));
    }

    // 206: the host sends the rest. 200: it sends the whole file (a host without ranges), so start over.
    let resumed = have > 0 && response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    if have > 0 && !resumed {
        have = 0;
        hasher = Sha256::new();
    }
    let file = if resumed {
        fs::OpenOptions::new().append(true).open(&temp_path).await
    } else {
        File::create(&temp_path).await
    }
    .map_err(|e| format!("Failed to open {}: {e}", temp_path.display()))?;
    let mut file = tokio::io::BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);

    let mut received = 0u64;
    let streamed: Result<(), String> = async {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("Failed to read {}: {e}", job.file_entry.path))?
        {
            if cancel.load(Ordering::Relaxed) {
                return Err("Sync cancelled".to_string());
            }
            if have + received + chunk.len() as u64 > expected {
                return Err(format!("{} is bigger than the manifest says", job.file_entry.path));
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("Failed to write {}: {e}", temp_path.display()))?;
            received += chunk.len() as u64;
        }
        Ok(())
    }
    .await;
    // What arrived is kept for the next attempt, even when the connection dropped
    let flushed = file.flush().await;
    drop(file);
    streamed?;
    flushed.map_err(|e| format!("Failed to flush {}: {e}", temp_path.display()))?;

    if have + received != expected {
        return Err(format!(
            "Incomplete download for {} (expected {} bytes, got {})",
            job.file_entry.path,
            expected,
            have + received
        ));
    }
    finish_download(job, state, &temp_path, hasher).await
}

/// Checks a complete part file and moves it into place
async fn finish_download(
    job: &DownloadJob,
    state: &SharedSyncState,
    temp_path: &Path,
    hasher: Sha256,
) -> Result<u64, String> {
    let checksum = format!("sha256:{}", hex_encode(hasher.finalize()));
    if checksum != job.file_entry.checksum {
        // A part from an older version of the file: the retry downloads it from the start
        let _ = fs::remove_file(temp_path).await;
        return Err(format!(
            "Checksum mismatch for {} (expected {}, got {})",
            job.file_entry.path, job.file_entry.checksum, checksum
        ));
    }
    // A file the game or another program has open can't be replaced until it's closed
    let mut attempt = 0;
    loop {
        match fs::rename(temp_path, &job.dest).await {
            Ok(()) => break,
            Err(_) if attempt < 5 => {
                let _ = fs::remove_file(&job.dest).await;
                tokio::time::sleep(Duration::from_millis(400)).await;
                attempt += 1;
            }
            Err(e) => {
                return Err(format!(
                    "Couldn't replace {} (is the game or another program using it?): {e}",
                    job.dest.to_string_lossy()
                ))
            }
        }
    }
    state.mark_verified(&job.package_dir, &job.file_entry, &checksum)?;
    // The whole file counts toward the sync's progress, including what an earlier attempt received
    Ok(job.file_entry.size)
}

/// Sync phases and wording of a section's download.
fn section_phases(section: SyncSection) -> (SyncPhase, SyncPhase, &'static str) {
    match section {
        SyncSection::Data => (SyncPhase::VerifyingExisting, SyncPhase::Downloading, "files"),
        SyncSection::Shaders => (SyncPhase::VerifyingShaders, SyncPhase::DownloadingShaders, "shader files"),
    }
}

/// Download one section of the manifest: `manifest` is `NerevarManifest::sync_section(section)`.
/// Both sections keep their progress in the instance's sync state.
pub async fn download_manifest_files(
    app: AppHandle,
    instance_id: &str,
    host: &str,
    port: u16,
    sync_password: Option<&str>,
    data_dir: &Path,
    manifest: &NerevarManifest,
    section: SyncSection,
    force: bool,
    cancel: Arc<AtomicBool>,
) -> Result<DownloadOutcome, String> {
    // Forced syncs start over once, with the data packages
    if force && section == SyncSection::Data {
        clear_sync_state(data_dir)?;
    }
    let (verify_phase, download_phase, noun) = section_phases(section);

    let state = SharedSyncState::load(data_dir, manifest)?;
    let manifest_files_total = manifest_file_count(manifest);
    let bytes_total = manifest.total_download_bytes.max(1);

    if !force {
        let completed_before = state.completed_snapshot();
        let (verified_bytes, verified_files) =
            count_verified_in_manifest(manifest, &completed_before);
        let progress_throttler = Arc::new(ProgressThrottler::new());
        emit_sync_progress(
            &app,
            instance_id,
            verify_phase,
            format!(
                "Verifying {noun} already on disk ({} concurrent)",
                rayon::current_num_threads()
            ),
            verified_bytes,
            bytes_total,
            verified_files,
            manifest_files_total,
            None,
        );

        let data_dir_owned = data_dir.to_path_buf();
        let manifest_owned = manifest.clone();
        let state_for_adopt = state.clone();
        let app_for_adopt = app.clone();
        let instance_for_adopt = instance_id.to_string();
        let throttler_for_adopt = progress_throttler.clone();
        tauri::async_runtime::spawn_blocking(move || {
            adopt_existing_files_into_state(
                &data_dir_owned,
                &manifest_owned,
                &state_for_adopt,
                package_abs_path,
                Some(Box::new(move |bytes_done, bytes_total, files_done, files_total, current| {
                    maybe_emit_progress(
                        &throttler_for_adopt,
                        &app_for_adopt,
                        &instance_for_adopt,
                        verify_phase,
                        format!("Verified {files_done}/{files_total} {noun} on disk"),
                        bytes_done,
                        bytes_total,
                        files_done,
                        files_total,
                        current.map(str::to_string),
                        false,
                    );
                })),
            )
        })
        .await
        .map_err(|e| format!("Verify task failed: {e}"))??;
    }

    let completed = state.completed_snapshot();
    let jobs = collect_download_jobs(data_dir, manifest, section, host, port, force, &completed)?;
    let skipped_bytes = count_verified_bytes(manifest, &completed);
    let bytes_done = Arc::new(AtomicU64::new(skipped_bytes));
    let files_done = Arc::new(AtomicU64::new(0));
    let (verified_files, _) = count_verified_in_manifest(manifest, &completed);
    let files_already_verified = verified_files;
    emit_sync_progress(
        &app,
        instance_id,
        download_phase,
        if jobs.is_empty() {
            format!("All {noun} already verified")
        } else if files_already_verified > 0 {
            format!(
                "Resuming download — {} {noun} remaining ({} concurrent)",
                jobs.len(),
                MAX_CONCURRENT_DOWNLOADS
            )
        } else {
            format!(
                "Downloading {} {noun} ({} concurrent)",
                jobs.len(),
                MAX_CONCURRENT_DOWNLOADS
            )
        },
        bytes_done.load(Ordering::Relaxed),
        bytes_total,
        files_already_verified,
        manifest_files_total,
        None,
    );

    if jobs.is_empty() {
        state.flush()?;
        return Ok(DownloadOutcome::Complete {
            bytes_done: bytes_done.load(Ordering::Relaxed),
        });
    }

    ensure_free_space(data_dir, &jobs)?;

    let client = sync_download_client()?;
    let queue = Arc::new(JobQueue::new(jobs));
    let sync_password = sync_password.map(str::to_string);
    let worker_count = MAX_CONCURRENT_DOWNLOADS.min(queue.jobs.len());
    let progress_throttler = Arc::new(ProgressThrottler::new());
    let mut workers = JoinSet::new();

    for _ in 0..worker_count {
        spawn_download_worker(
            &mut workers,
            app.clone(),
            instance_id.to_string(),
            client.clone(),
            sync_password.clone(),
            queue.clone(),
            state.clone(),
            cancel.clone(),
            bytes_done.clone(),
            files_done.clone(),
            manifest_files_total,
            bytes_total,
            progress_throttler.clone(),
            download_phase,
        );
    }

    let mut first_error: Option<String> = None;

    while let Some(result) = workers.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(err)) if err == "Sync cancelled" => {
                workers.abort_all();
                let _ = state.flush();
                return Ok(DownloadOutcome::Cancelled {
                    bytes_done: bytes_done.load(Ordering::Relaxed),
                    bytes_total,
                });
            }
            Ok(Err(err)) => {
                if first_error.is_none() {
                    cancel.store(true, Ordering::Relaxed);
                    first_error = Some(err);
                }
                workers.abort_all();
            }
            Err(err) => {
                if first_error.is_none() {
                    cancel.store(true, Ordering::Relaxed);
                    first_error = Some(format!("Download worker failed: {err}"));
                }
                workers.abort_all();
            }
        }
    }

    let _ = state.flush();

    if let Some(err) = first_error {
        if is_connection_error(&err) {
            return Err(format!(
                "Lost the connection to the host. Your progress is saved: use Resume sync when the host is back. ({err})"
            ));
        }
        return Err(err);
    }

    if cancel.load(Ordering::Relaxed) {
        return Ok(DownloadOutcome::Cancelled {
            bytes_done: bytes_done.load(Ordering::Relaxed),
            bytes_total,
        });
    }

    emit_sync_progress(
        &app,
        instance_id,
        download_phase,
        format!("Downloaded all {noun}"),
        bytes_done.load(Ordering::Relaxed),
        bytes_total,
        manifest_files_total,
        manifest_files_total,
        None,
    );

    Ok(DownloadOutcome::Complete {
        bytes_done: bytes_done.load(Ordering::Relaxed),
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_download_worker(
    workers: &mut JoinSet<Result<(), String>>,
    app: AppHandle,
    instance_id: String,
    client: Client,
    sync_password: Option<String>,
    queue: Arc<JobQueue>,
    state: Arc<SharedSyncState>,
    cancel: Arc<AtomicBool>,
    bytes_done: Arc<AtomicU64>,
    files_done: Arc<AtomicU64>,
    manifest_file_count: u64,
    bytes_total: u64,
    progress_throttler: Arc<ProgressThrottler>,
    phase: SyncPhase,
) {
    let files_remaining = queue.jobs.len() as u64;
    let files_already_verified = manifest_file_count.saturating_sub(files_remaining);

    workers.spawn(async move {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("Sync cancelled".to_string());
            }

            let Some(job) = queue.pop() else {
                return Ok(());
            };

            let password = sync_password.as_deref();
            let mut attempt = 1;
            let downloaded = loop {
                match download_one_file(&client, password, job, &state, &cancel).await {
                    Ok(bytes) => break bytes,
                    Err(error) if is_final_error(&error) || attempt >= DOWNLOAD_ATTEMPTS => return Err(error),
                    Err(error) => {
                        tauri_plugin_log::log::warn!("Retrying {} (attempt {attempt}): {error}", job.file_entry.path);
                        tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
                        attempt += 1;
                    }
                }
            };
            bytes_done.fetch_add(downloaded, Ordering::Relaxed);
            let completed_this_run = files_done.fetch_add(1, Ordering::Relaxed) + 1;
            let done = bytes_done.load(Ordering::Relaxed);
            let files_done_total = files_already_verified + completed_this_run;
            let force = completed_this_run == files_remaining;

            maybe_emit_progress(
                &progress_throttler,
                &app,
                &instance_id,
                phase,
                format!("Downloaded {files_done_total}/{manifest_file_count} files"),
                done,
                bytes_total,
                files_done_total,
                manifest_file_count,
                Some(job.file_entry.path.clone()),
                force,
            );
        }
    });
}

/// The host or the network went away, not something wrong with the file
fn is_connection_error(error: &str) -> bool {
    (error.starts_with("Failed to download") || error.starts_with("Failed to read") || error.starts_with("Incomplete download"))
        && !error.contains("(HTTP 4")
}

/// Errors a retry can't fix
fn is_final_error(error: &str) -> bool {
    error == "Sync cancelled" || error.starts_with("Sync password") || error.contains("(HTTP 404")
}

/// Stops before downloading when the drive can't hold what's left (with some room to spare), instead of failing
/// halfway with a full disk
fn ensure_free_space(data_dir: &Path, jobs: &[DownloadJob]) -> Result<(), String> {
    let needed: u64 = jobs
        .iter()
        .map(|job| {
            let have = std::fs::metadata(part_path(&job.dest)).map(|m| m.len()).unwrap_or(0);
            job.file_entry.size.saturating_sub(have)
        })
        .sum();
    let Ok(free) = fs2::available_space(data_dir) else {
        return Ok(());
    };
    let margin = 512 * 1024 * 1024;
    if free < needed.saturating_add(margin) {
        let gib = |bytes: u64| bytes as f64 / (1u64 << 30) as f64;
        return Err(format!(
            "Not enough disk space on the drive of {}: the sync needs {:.1} GB more and {:.1} GB is free. Free up space and use Resume sync.",
            data_dir.display(),
            gib(needed),
            gib(free)
        ));
    }
    Ok(())
}

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn encode_path_segments(path: &str) -> String {
    path.replace('\\', "/")
        .split('/')
        .map(urlencoding::encode)
        .map(|s| s.into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

pub fn persist_manifest(data_dir: &Path, manifest: &NerevarManifest) -> Result<PathBuf, String> {
    let path = crate::instance_data::manifest_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(manifest).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| format!("Failed to write manifest: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance_data::{ManifestPackage, PackageKind, ResolvedOpenMwConfig};
    use crate::instance_settings::InstanceSettings;
    use crate::sync_client::sync_state::{hash_file_checksum, load_sync_state};
    use std::fs;

    fn empty_manifest(packages: Vec<ManifestPackage>) -> NerevarManifest {
        NerevarManifest {
            version: 1,
            instance_id: "test".into(),
            instance_name: "test".into(),
        instance_description: String::new(),
        tes3mp_release_tag: None,
        tes3mp_server_address: None,
        client_files: Vec::new(),
        default_controls: Vec::new(),
        shaders: Default::default(),
            generated_at: "2026-01-01T00:00:00Z".into(),
            base_game_data: None,
            packages,
            resolved: ResolvedOpenMwConfig {
                encoding: "win1252".into(),
                data_paths: vec![],
                content: vec![],
            },
            total_download_bytes: 0,
            tes3mp_server_port: 25565,
            tes3mp_server_password: String::new(),
            required_data_files: vec![],
            instance_settings: InstanceSettings::default(),
        }
    }

    /// A host that only moved to another TES3MP-NG release must still be synced, so the client installs it
    #[test]
    fn a_new_release_alone_makes_the_manifest_differ() {
        let local = NerevarManifest { tes3mp_release_tag: Some("v0.51.2".into()), ..empty_manifest(vec![]) };
        let same = NerevarManifest { tes3mp_release_tag: Some("v0.51.2".into()), ..empty_manifest(vec![]) };
        let newer = NerevarManifest { tes3mp_release_tag: Some("v0.51.5".into()), ..empty_manifest(vec![]) };
        assert!(!crate::instance_data::manifests_differ(&local, &same));
        assert!(crate::instance_data::manifests_differ(&local, &newer));
    }

    fn sample_package(id: &str, relative_dir: &str, files: Vec<ManifestFileEntry>) -> ManifestPackage {
        let total_size_bytes = files.iter().map(|file| file.size).sum();
        ManifestPackage {
            id: id.to_string(),
            name: id.to_string(),
            kind: PackageKind::Mod,
            relative_dir: relative_dir.to_string(),
            priority: 0,
            tree_checksum: "sha256:tree".to_string(),
            total_size_bytes,
            file_count: files.len() as u32,
            files,
            plugins: vec![],
            shader_kind: None,
        }
    }

    /// The real host routes on a local port: a file left half-downloaded is finished with a range request
    #[tokio::test]
    async fn resumes_a_partial_file_from_the_host() {
        let root = std::env::temp_dir().join(format!("nerevar-resume-test-{}", uuid::Uuid::new_v4()));
        let host_dir = root.join("host");
        let client_dir = root.join("client");
        let content: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let checksum = format!("sha256:{}", hex_encode(Sha256::digest(&content)));
        let entry = ManifestFileEntry { path: "big.bin".into(), size: content.len() as u64, checksum };
        let mut manifest = empty_manifest(vec![sample_package("pkg-1", "mods/foo", vec![entry.clone()])]);
        manifest.total_download_bytes = entry.size;

        fs::create_dir_all(host_dir.join("mods/foo")).unwrap();
        fs::write(host_dir.join("mods/foo/big.bin"), &content).unwrap();
        let manifest_file = crate::instance_data::manifest_path(&host_dir);
        fs::create_dir_all(manifest_file.parent().unwrap()).unwrap();
        fs::write(&manifest_file, serde_json::to_vec(&manifest).unwrap()).unwrap();

        let sync_host = crate::sync_host::new_shared_sync_host();
        {
            let mut host = sync_host.lock().unwrap();
            host.hosting_data_dir = Some(host_dir.clone());
            host.hosting_instance_root = Some(root.clone());
            host.hosting_sync_password = Some(String::new());
        }
        let ctx = crate::nerevar_server::state::ServerContext::new(
            sync_host,
            crate::sync_host::new_shared_hosting_manifest_cache(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(crate::nerevar_server::serve(listener, ctx));
        let url = format!("http://127.0.0.1:{port}/packages/pkg-1/files/big.bin");

        // The host answers a range with the rest of the file
        let client = sync_download_client().unwrap();
        let partial = client.get(&url).header(reqwest::header::RANGE, "bytes=1000000-").send().await.unwrap();
        assert_eq!(partial.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        assert_eq!(partial.bytes().await.unwrap().len(), 2_000_000);

        // A third of the file is on disk from a dropped connection
        let dest = client_dir.join("mods/foo/big.bin");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(part_path(&dest), &content[..1_000_000]).unwrap();
        let state = SharedSyncState::load(&client_dir, &manifest).unwrap();
        let job = DownloadJob { package_dir: "mods/foo".into(), file_entry: entry.clone(), dest: dest.clone(), url };
        let cancel = AtomicBool::new(false);
        let size = download_one_file(&client, None, &job, &state, &cancel).await.unwrap();

        assert_eq!(size, entry.size);
        assert_eq!(fs::read(&dest).unwrap(), content);
        assert!(!part_path(&dest).exists());
        assert!(state.completed_snapshot().contains_key("mods/foo\x1fbig.bin"));

        // A part from an older version of the file fails its checksum and is removed for the retry
        fs::remove_file(&dest).unwrap();
        fs::write(part_path(&dest), vec![7u8; 1_000_000]).unwrap();
        let error = download_one_file(&client, None, &job, &state, &cancel).await.unwrap_err();
        assert!(error.contains("Checksum mismatch"));
        assert!(!part_path(&dest).exists());
        download_one_file(&client, None, &job, &state, &cancel).await.unwrap();
        assert_eq!(fs::read(&dest).unwrap(), content);

        // The manifest is sent gzipped, and the summary says which manifest it is
        let raw = reqwest::Client::builder().no_gzip().build().unwrap();
        let response = raw
            .get(format!("http://127.0.0.1:{port}/manifest"))
            .header(reqwest::header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers().get(reqwest::header::CONTENT_ENCODING).unwrap(), "gzip");
        let fetched = super::super::fetch::fetch_full_manifest("127.0.0.1", port, None).await.unwrap();
        assert_eq!(fetched.generated_at, manifest.generated_at);
        let summary = super::super::fetch::fetch_manifest_summary("127.0.0.1", port, None).await.unwrap();
        assert_eq!(summary.generated_at.as_deref(), Some(manifest.generated_at.as_str()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_files_recorded_in_sync_state() {
        let data_dir = std::env::temp_dir().join(format!("nerevar-download-test-{}", uuid::Uuid::new_v4()));
        let nerevar_dir = data_dir.join(".nerevar");
        fs::create_dir_all(&nerevar_dir).unwrap();

        let content = b"verified";
        let checksum = {
            let path = data_dir.join("probe.bin");
            fs::write(&path, content).unwrap();
            let sum = hash_file_checksum(&path).unwrap();
            let _ = fs::remove_file(&path);
            sum
        };

        let entry = ManifestFileEntry {
            path: "done.txt".to_string(),
            size: content.len() as u64,
            checksum,
        };
        let manifest = empty_manifest(vec![sample_package("pkg-1", "mods/foo", vec![entry.clone()])]);

        let mut state_file = load_sync_state(&data_dir, &manifest).unwrap();
        state_file
            .completed
            .insert("mods/foo\x1fdone.txt".to_string(), entry.checksum.clone());
        crate::sync_client::sync_state::save_sync_state_file(&data_dir, &state_file).unwrap();

        let state = SharedSyncState::load(&data_dir, &manifest).unwrap();
        let completed = state.completed_snapshot();
        let jobs = collect_download_jobs(&data_dir, &manifest, SyncSection::Data, "127.0.0.1", 8080, false, &completed)
            .unwrap();
        assert!(jobs.is_empty());

        // A new manifest from the host keeps the unchanged file verified, and drops a changed one
        let changed = ManifestFileEntry { path: "new.txt".to_string(), size: 3, checksum: "sha256:other".to_string() };
        let mut next = empty_manifest(vec![sample_package("pkg-2", "mods/foo", vec![entry.clone(), changed])]);
        next.generated_at = "later".to_string();
        let state = SharedSyncState::load(&data_dir, &next).unwrap();
        let completed = state.completed_snapshot();
        let jobs = collect_download_jobs(&data_dir, &next, SyncSection::Data, "127.0.0.1", 8080, false, &completed)
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].file_entry.path, "new.txt");

        let _ = fs::remove_dir_all(&data_dir);
    }
}
