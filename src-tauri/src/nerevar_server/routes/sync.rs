use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use tokio::fs::File;
use tokio_util::io::ReaderStream;

use crate::instance_data::{manifest_path, SyncSection};
use crate::instance_setup::{instance_tes3mp_dir, read_tes3mp_server_settings};
use crate::nerevar_server::state::ServerContext;
use crate::sync_auth::{sync_password_matches, SYNC_PASSWORD_HEADER};
use crate::sync_host::{get_manifest_payload, get_package_file_path, ManifestPayload};

/// Files are streamed in bigger pieces than tokio's 4 KB default, for fewer, larger writes to the socket
const FILE_STREAM_CHUNK: usize = 256 * 1024;
use crate::sync_paths::normalize_manifest_file_path;

pub fn router() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/", get(root_manifest_summary))
        .route("/manifest", get(get_full_manifest))
        .route("/download", post(acknowledge_download))
        .route(
            "/packages/{package_id}/files/{*file_path}",
            get(serve_package_file),
        )
        .route(
            "/shaders/{package_id}/files/{*file_path}",
            get(serve_shader_file),
        )
}

async fn hosting_data_dir(
    state: &ServerContext,
) -> Result<std::path::PathBuf, (StatusCode, String)> {
    let host = state
        .sync_host
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Lock poisoned".to_string()))?;

    let data_dir = host
        .hosting_data_dir
        .clone()
        .ok_or((
            StatusCode::SERVICE_UNAVAILABLE,
            "No instance is hosting sync".to_string(),
        ))?;

    Ok(data_dir)
}

fn verify_sync_password(
    state: &ServerContext,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, String)> {
    let expected = {
        let host = state
            .sync_host
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Lock poisoned".to_string()))?;

        if let Some(password) = host.hosting_sync_password.as_ref() {
            password.clone()
        } else {
            let instance_root = host.hosting_instance_root.clone().ok_or((
                StatusCode::SERVICE_UNAVAILABLE,
                "No instance is hosting sync".to_string(),
            ))?;
            drop(host);

            let tes3mp_dir = instance_tes3mp_dir(&instance_root);
            read_tes3mp_server_settings(&tes3mp_dir)
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to read TES3MP server password: {error}"),
                    )
                })?
                .password
        }
    };

    let provided = headers
        .get(SYNC_PASSWORD_HEADER)
        .and_then(|value| value.to_str().ok());

    if sync_password_matches(&expected, provided) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            "Sync password required or incorrect".to_string(),
        ))
    }
}

fn password_required(state: &ServerContext) -> Result<bool, (StatusCode, String)> {
    let expected = {
        let host = state
            .sync_host
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Lock poisoned".to_string()))?;

        if let Some(password) = host.hosting_sync_password.as_ref() {
            password.clone()
        } else {
            let instance_root = host.hosting_instance_root.clone().ok_or((
                StatusCode::SERVICE_UNAVAILABLE,
                "No instance is hosting sync".to_string(),
            ))?;
            drop(host);

            let tes3mp_dir = instance_tes3mp_dir(&instance_root);
            read_tes3mp_server_settings(&tes3mp_dir)
                .map_err(|error| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Failed to read TES3MP server password: {error}"),
                    )
                })?
                .password
        }
    };

    Ok(crate::sync_auth::sync_password_required(&expected))
}

/// The hosted manifest, read and compressed once per manifest on a blocking thread
async fn manifest_payload(state: &ServerContext) -> Result<ManifestPayload, (StatusCode, String)> {
    let data_dir = hosting_data_dir(state).await?;
    let cache = state.manifest_cache.clone();
    tokio::task::spawn_blocking(move || get_manifest_payload(&cache, &data_dir))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| (StatusCode::NOT_FOUND, e))
}

async fn root_manifest_summary(
    State(state): State<Arc<ServerContext>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    verify_sync_password(&state, &headers)?;
    let payload = manifest_payload(&state).await?;
    let password_required = password_required(&state)?;
    let mut summary = (*payload.summary).clone();
    if let Some(object) = summary.as_object_mut() {
        object.insert("passwordRequired".into(), password_required.into());
    }
    Ok(Json(summary))
}

async fn get_full_manifest(
    State(state): State<Arc<ServerContext>>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)> {
    verify_sync_password(&state, &headers)?;
    let payload = manifest_payload(&state).await?;
    let accepts_gzip = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("gzip"));
    let (bytes, encoding) = if accepts_gzip {
        (payload.gzip, Some("gzip"))
    } else {
        (payload.json, None)
    };
    let mut response = Response::new(Body::from(bytes.as_ref().clone()));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(encoding) = encoding {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
    }
    Ok(response)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadAck {
    message: String,
    manifest_path: String,
}

async fn acknowledge_download(
    State(state): State<Arc<ServerContext>>,
    headers: HeaderMap,
) -> Result<Json<DownloadAck>, (StatusCode, String)> {
    verify_sync_password(&state, &headers)?;
    let data_dir = hosting_data_dir(&state).await?;
    let path = manifest_path(&data_dir);
    Ok(Json(DownloadAck {
        message: "Download acknowledged. Fetch files per package from /packages/{id}/files/...".to_string(),
        manifest_path: path.to_string_lossy().into_owned(),
    }))
}

async fn serve_package_file(
    State(state): State<Arc<ServerContext>>,
    headers: HeaderMap,
    AxumPath((package_id, file_path)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    serve_file(&state, &headers, SyncSection::Data, package_id, file_path).await
}

async fn serve_shader_file(
    State(state): State<Arc<ServerContext>>,
    headers: HeaderMap,
    AxumPath((package_id, file_path)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    serve_file(&state, &headers, SyncSection::Shaders, package_id, file_path).await
}

async fn serve_file(
    state: &ServerContext,
    headers: &HeaderMap,
    section: SyncSection,
    package_id: String,
    file_path: String,
) -> Result<Response, (StatusCode, String)> {
    verify_sync_password(state, headers)?;
    let data_dir = hosting_data_dir(state).await?;

    let relative = normalize_manifest_file_path(&file_path).map_err(|reason| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid file path for package {package_id}: {reason}"),
        )
    })?;

    let resolved = get_package_file_path(&state.manifest_cache, &data_dir, section, &package_id, &relative)
        .map_err(|e| (StatusCode::NOT_FOUND, e))?;

    let Some((data_root, relative_path)) = resolved else {
        return Err((StatusCode::NOT_FOUND, "File not in manifest".to_string()));
    };

    let full_path = Path::new(&data_root).join(relative_path);
    let mut file = File::open(&full_path)
        .await
        .map_err(|e| (StatusCode::NOT_FOUND, format!("Failed to read file: {e}")))?;
    let length = file
        .metadata()
        .await
        .map(|m| m.len())
        .map_err(|e| (StatusCode::NOT_FOUND, format!("Failed to read file: {e}")))?;

    // A client resuming a file it partly has asks for the rest only
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_range(value, length));
    if let Some((start, _)) = range {
        use tokio::io::AsyncSeekExt;
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to read file: {e}")))?;
    }
    let (start, end) = range.unwrap_or((0, length.saturating_sub(1)));
    let body_length = if length == 0 { 0 } else { end - start + 1 };

    use tokio::io::AsyncReadExt;
    let stream = ReaderStream::with_capacity(file.take(body_length), FILE_STREAM_CHUNK);
    let mut response = Response::new(Body::from_stream(stream));
    let response_headers = response.headers_mut();
    response_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body_length));
    if range.is_some() {
        *response.status_mut() = StatusCode::PARTIAL_CONTENT;
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{length}"))
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        );
    }
    Ok(response)
}

/// `bytes=N-` or `bytes=N-M` within a file of `length` bytes: the first and last byte to send. Anything else
/// (several ranges, suffix ranges, out of bounds) is answered with the whole file.
fn parse_range(value: &str, length: u64) -> Option<(u64, u64)> {
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = if end.trim().is_empty() { length.checked_sub(1)? } else { end.trim().parse().ok()? };
    (start <= end && end < length).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::parse_range;

    #[test]
    fn parses_resume_ranges() {
        assert_eq!(parse_range("bytes=100-", 1000), Some((100, 999)));
        assert_eq!(parse_range("bytes=0-9", 1000), Some((0, 9)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=-500", 1000), None);
        assert_eq!(parse_range("bytes=0-1,5-9", 1000), None);
        assert_eq!(parse_range("items=0-9", 1000), None);
    }
}
