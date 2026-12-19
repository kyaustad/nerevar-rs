use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use chrono::Utc;
use tauri::{AppHandle, Emitter, State};

use crate::data::InstanceConfig;
use crate::instance_data::{
    find_instance_by_id, load_manifest, manifest_path, manifests_differ, resolve_package_data_dir,
    validate_manifest_against_disk, ManifestValidationResult, NerevarManifest, SyncSection,
};
use crate::instance_setup::instance_tes3mp_dir;
use crate::AppState;

use super::apply::apply_manifest_to_load_order;
use super::coordinator::SyncCoordinator;
use super::download::{download_manifest_files, persist_manifest, DownloadOutcome};
use super::fetch::fetch_full_manifest;
use super::metadata::{apply_manifest_metadata, write_synced_client_connection};
use super::progress::emit_sync_progress;
use super::sync_state::{
    instance_sync_status, instance_sync_status_absent, load_sync_state, sync_is_complete,
};
use super::types::{InstanceSyncStatus, SyncPhase, SyncProgressEvent};

pub async fn run_instance_sync(
    app: AppHandle,
    coordinator: Arc<SyncCoordinator>,
    instance: &InstanceConfig,
) -> Result<ManifestValidationResult, String> {
    sync_if_needed(app, coordinator, instance, false).await
}

/// When `force` is true, re-downloads every file. Otherwise resumes using sync-state checksums.
pub async fn sync_if_needed(
    app: AppHandle,
    coordinator: Arc<SyncCoordinator>,
    instance: &InstanceConfig,
    force: bool,
) -> Result<ManifestValidationResult, String> {
    let host = instance
        .remote_host
        .as_deref()
        .ok_or_else(|| "Instance has no remote host configured".to_string())?;
    let port = instance
        .remote_sync_port
        .ok_or_else(|| "Instance has no remote sync port configured".to_string())?;
    let sync_password = instance.sync_password.as_deref();

    let instance_id = instance.id.clone();
    let data_dir = resolve_package_data_dir(instance);
    let cancel = coordinator.begin(&instance_id)?;

    let mut result = sync_if_needed_inner(
        app.clone(),
        instance,
        &instance_id,
        host,
        port,
        sync_password,
        &data_dir,
        cancel.clone(),
        force,
    )
    .await;
    // A file the host no longer has: it saved a new manifest during the sync. Files already verified carry over,
    // so starting again only fetches what changed.
    if matches!(&result, Err(error) if error.contains("(HTTP 404")) && !cancel.load(Ordering::Relaxed) {
        tauri_plugin_log::log::info!("The host's manifest changed during the sync; syncing again");
        result = sync_if_needed_inner(
            app.clone(),
            instance,
            &instance_id,
            host,
            port,
            sync_password,
            &data_dir,
            cancel.clone(),
            false,
        )
        .await;
    }

    if cancel.load(Ordering::Relaxed) {
        coordinator.finish(&instance_id);
        return result;
    }

    coordinator.finish(&instance_id);
    result
}

#[tauri::command(async)]
pub fn get_instance_sync_status(
    state: State<'_, Mutex<AppState>>,
    instance_id: String,
) -> Result<InstanceSyncStatus, String> {
    let instance = {
        let guard = state.lock().map_err(|_| "App state lock poisoned".to_string())?;
        find_instance_by_id(&guard.nerevar_config, &instance_id)
            .ok_or_else(|| format!("Instance not found: {instance_id}"))?
            .clone()
    };

    let data_dir = resolve_package_data_dir(&instance);
    if !manifest_path(&data_dir).exists() {
        return Ok(instance_sync_status_absent());
    }

    let manifest = load_manifest(&data_dir)?;
    instance_sync_status(&data_dir, &manifest)
}

async fn sync_if_needed_inner(
    app: AppHandle,
    instance: &InstanceConfig,
    instance_id: &str,
    host: &str,
    port: u16,
    sync_password: Option<&str>,
    data_dir: &Path,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    force: bool,
) -> Result<ManifestValidationResult, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Sync cancelled".to_string());
    }

    emit_sync_progress(
        &app,
        instance_id,
        SyncPhase::CheckingUpdates,
        "Checking host manifest for updates",
        0,
        1,
        0,
        0,
        None,
    );
    let local_manifest = if manifest_path(data_dir).exists() {
        load_manifest(data_dir).ok()
    } else {
        None
    };

    // The summary is small: when the host's manifest is the one this client has and every file of it is verified,
    // there's nothing to download (big lists have manifests of tens of megabytes)
    if !force {
        if let (Some(local), Ok(summary)) = (
            local_manifest.as_ref(),
            super::fetch::fetch_manifest_summary(host, port, sync_password).await,
        ) {
            // A host that changed its TES3MP-NG release counts as a new manifest, whatever its time stamp
            let same_release = summary.tes3mp_release_tag.is_none()
                || summary.tes3mp_release_tag == local.tes3mp_release_tag;
            if summary.generated_at.as_deref() == Some(local.generated_at.as_str())
                && same_release
                && load_sync_state(data_dir, local).is_ok_and(|state| sync_is_complete(&state, local))
            {
                emit_sync_progress(&app, instance_id, SyncPhase::Complete, "Already up to date", 1, 1, 0, 0, None);
                finalize_after_sync(instance, data_dir, local).await?;
                return Ok(ManifestValidationResult { valid: true, issues: Vec::new() });
            }
        }
    }

    let remote = fetch_full_manifest(host, port, sync_password).await?;

    let needs_download = if force {
        true
    } else if !manifest_path(data_dir).exists() {
        true
    } else {
        let local = load_manifest(data_dir)?;
        if manifests_differ(&local, &remote) {
            true
        } else {
            let state = load_sync_state(data_dir, &remote)?;
            !sync_is_complete(&state, &remote)
        }
    };

    if !needs_download {
        emit_sync_progress(
            &app,
            instance_id,
            SyncPhase::Complete,
            "Already up to date",
            1,
            1,
            0,
            0,
            None,
        );
        let local = load_manifest(data_dir)?;
        finalize_after_sync(instance, data_dir, &local).await?;
        return Ok(ManifestValidationResult {
            valid: true,
            issues: Vec::new(),
        });
    }

    if !force {
        if let Ok(status) = instance_sync_status(data_dir, &remote) {
            if status.can_resume {
                emit_sync_progress(
                    &app,
                    instance_id,
                    SyncPhase::CheckingUpdates,
                    format!(
                        "Resuming previous sync ({}% complete)",
                        status.percent_complete
                    ),
                    status.bytes_verified,
                    status.bytes_total.max(1),
                    status.files_verified as u64,
                    status.files_total as u64,
                    None,
                );
            }
        }
    }

    emit_sync_progress(
        &app,
        instance_id,
        SyncPhase::FetchingManifest,
        "Fetching manifest from host",
        0,
        1,
        0,
        0,
        None,
    );

    persist_manifest(data_dir, &remote)?;

    // The data packages, then the shader packages
    let mut download_result = download_manifest_files(
        app.clone(),
        instance_id,
        host,
        port,
        sync_password,
        data_dir,
        &remote.sync_section(SyncSection::Data),
        SyncSection::Data,
        force,
        cancel.clone(),
    )
    .await?;
    if matches!(download_result, DownloadOutcome::Complete { .. }) && !remote.shaders.packages.is_empty() {
        let shaders = download_manifest_files(
            app.clone(),
            instance_id,
            host,
            port,
            sync_password,
            data_dir,
            &remote.sync_section(SyncSection::Shaders),
            SyncSection::Shaders,
            force,
            cancel.clone(),
        )
        .await?;
        if let DownloadOutcome::Cancelled { .. } = shaders {
            download_result = shaders;
        }
    }

    match download_result {
        DownloadOutcome::Complete { bytes_done } => {
            emit_sync_progress(
                &app,
                instance_id,
                SyncPhase::ApplyingLoadOrder,
                "Removing deleted mods and files",
                bytes_done,
                remote.total_download_bytes.max(1),
                0,
                0,
                None,
            );
        }
        DownloadOutcome::Cancelled {
            bytes_done,
            bytes_total,
        } => {
            let status = instance_sync_status(data_dir, &remote).unwrap_or_else(|_| {
                InstanceSyncStatus {
                    has_manifest: true,
                    can_resume: true,
                    is_complete: false,
                    bytes_verified: bytes_done,
                    bytes_total,
                    files_verified: 0,
                    files_total: 0,
                    percent_complete: if bytes_total > 0 {
                        ((bytes_done * 100) / bytes_total).min(100) as u8
                    } else {
                        0
                    },
                }
            });
            let _ = app.emit(
                "sync-progress",
                SyncProgressEvent {
                    instance_id: instance_id.to_string(),
                    phase: SyncPhase::Cancelled,
                    message: format!(
                        "Sync paused at {}% — run Sync again to resume",
                        status.percent_complete
                    ),
                    bytes_done,
                    bytes_total,
                    files_done: status.files_verified as u64,
                    files_total: status.files_total as u64,
                    overall_percent: status.percent_complete,
                    current_file: None,
                },
            );
            return Err("Sync cancelled".to_string());
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Err("Sync cancelled".to_string());
    }

    crate::instance_data::prune_local_against_manifest(data_dir, &remote)?;

    if cancel.load(Ordering::Relaxed) {
        return Err("Sync cancelled".to_string());
    }

    let post_download_state = load_sync_state(data_dir, &remote)?;
    let validation = if sync_is_complete(&post_download_state, &remote) {
        ManifestValidationResult {
            valid: true,
            issues: Vec::new(),
        }
    } else {
        emit_sync_progress(
            &app,
            instance_id,
            SyncPhase::Validating,
            "Verifying downloaded files",
            0,
            1,
            0,
            0,
            None,
        );
        validate_manifest_against_disk(data_dir, &remote)
    };

    if !validation.valid {
        let message = format!("Validation failed ({} issues)", validation.issues.len());
        emit_sync_progress(
            &app,
            instance_id,
            SyncPhase::Failed,
            message,
            0,
            1,
            0,
            0,
            None,
        );
        return Ok(validation);
    }

    finalize_after_sync(instance, data_dir, &remote).await?;
    emit_sync_progress(
        &app,
        instance_id,
        SyncPhase::Complete,
        "Sync complete",
        remote.total_download_bytes.max(1),
        remote.total_download_bytes.max(1),
        0,
        0,
        None,
    );
    Ok(validation)
}

async fn finalize_after_sync(
    instance: &InstanceConfig,
    data_dir: &Path,
    manifest: &NerevarManifest,
) -> Result<(), String> {
    apply_manifest_to_load_order(data_dir, manifest)?;
    ensure_host_release(instance, manifest).await?;
    write_synced_client_connection(instance, manifest)?;
    crate::instance_settings::persist_settings_from_manifest(data_dir, &manifest.instance_settings)?;
    crate::client_config::write_instance_client_config(
        &instance_tes3mp_dir(Path::new(&instance.path)),
        data_dir,
        &manifest.client_files,
    )?;
    // Keys are a convenience: a problem with them doesn't fail the sync
    if let Err(error) = crate::client_config::seed_controls(
        &crate::instance_setup::tes3mp_config_dir(&instance_tes3mp_dir(Path::new(&instance.path))),
        data_dir,
        &manifest.default_controls,
    ) {
        tauri_plugin_log::log::warn!("Could not set the host's default controls: {error}");
    }
    Ok(())
}

/// TES3MP-NG clients only connect to servers of the same build: install the host's release when it
/// changed. The install's config/ and userdata/ are kept.
async fn ensure_host_release(
    instance: &InstanceConfig,
    manifest: &NerevarManifest,
) -> Result<(), String> {
    let Some(tag) = manifest.tes3mp_release_tag.as_deref() else {
        return Ok(());
    };
    let tes3mp_dir = instance_tes3mp_dir(Path::new(&instance.path));
    if crate::github_getters::read_installed_release(&tes3mp_dir)
        .is_some_and(|installed| installed.tag == tag)
    {
        return Ok(());
    }
    tauri_plugin_log::log::info!("The host runs TES3MP-NG {tag}; updating {}", tes3mp_dir.display());
    let release = crate::github_getters::find_release_by_tag(tag).await?;
    crate::github_getters::install_release(&release, &tes3mp_dir).await
}

pub fn touch_last_synced(instance: &mut InstanceConfig, manifest: &NerevarManifest) {
    instance.last_synced_at = Some(Utc::now().to_rfc3339());
    apply_manifest_metadata(instance, manifest);
}
