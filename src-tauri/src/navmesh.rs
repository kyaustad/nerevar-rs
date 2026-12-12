//! Navmesh cache for an instance's TES3MP-NG client. OpenMW keeps the navigation meshes actors path on in
//! `navmesh.db`, filling it as cells load, which costs frame time the first time each area is visited. The
//! `openmw-navmeshtool` that ships with TES3MP-NG builds the whole cache ahead of time from the instance's load
//! order, so each player builds it on their own PC after an install or a sync instead of downloading gigabytes.
//!
//! OpenMW stores each tile with the exact inputs it was built from (settings, actor size, collision geometry), so a
//! tile that doesn't match what the game loads is simply rebuilt in game: a stale cache never gives wrong paths.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::instance_data::{BackgroundOperationPhase, ClientConfigFile, ProgressEmitter, ResolvedOpenMwConfig};
use crate::instance_setup::{instance_tes3mp_dir, tes3mp_config_dir};

const TOOL_NAMES: &[&str] = &["openmw-navmeshtool.exe", "openmw-navmeshtool"];
const DB_FILE: &str = "navmesh.db";
const STATE_FILE: &str = "nerevar-navmesh.json";
/// The TES3MP-NG package's openmw.cfg sets `user-data="?local?userdata"`
const USER_DATA_DIR: &str = "userdata";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum NavmeshState {
    /// Built by Nerevar for the current load order
    Current,
    /// There is a cache, but the mods (or settings) changed since it was built, or it wasn't built by Nerevar
    Stale,
    /// No cache yet: the game builds tiles as it goes
    Missing,
    /// The TES3MP-NG package has no openmw-navmeshtool
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct NavmeshStatus {
    pub state: NavmeshState,
    /// Unix time in milliseconds of the last build by Nerevar
    #[ts(type = "number | null")]
    pub built_at: Option<u64>,
    #[ts(type = "number | null")]
    pub db_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuildRecord {
    fingerprint: String,
    built_at: u64,
}

fn find_tool(tes3mp_dir: &Path) -> Option<PathBuf> {
    crate::process_manager::spawn::find_executable(tes3mp_dir, TOOL_NAMES, 2)
}

fn user_data_dir(tool: &Path) -> PathBuf {
    tool.parent().unwrap_or(Path::new(".")).join(USER_DATA_DIR)
}

fn read_record(path: &Path) -> Option<BuildRecord> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn file_stamp(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs());
            format!("{}:{}", meta.len(), modified.unwrap_or(0))
        }
        Err(_) => "-".into(),
    }
}

/// What the cache depends on: the tool, the data folders and content files (each file's size and time), and the
/// navigator settings. Changing a mesh inside a folder isn't caught; the game rebuilds those tiles itself.
fn fingerprint(tool: &Path, tes3mp_dir: &Path, resolved: &ResolvedOpenMwConfig) -> String {
    let mut text = format!("tool {}\n", file_stamp(tool));
    let mut files = HashMap::new();
    for data in &resolved.data_paths {
        let data = data.trim().trim_matches('"');
        text.push_str("data ");
        text.push_str(data);
        text.push('\n');
        crate::momw::tools::content_files_in(Path::new(data), &mut files);
    }
    for content in &resolved.content {
        let stamp = files.get(&content.to_ascii_lowercase()).map(|p| file_stamp(p)).unwrap_or_else(|| "-".into());
        text.push_str(&format!("content {content} {stamp}\n"));
    }
    let settings = std::fs::read_to_string(tes3mp_config_dir(tes3mp_dir).join("settings.cfg")).unwrap_or_default();
    let mut in_navigator = false;
    for line in settings.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_navigator = line.eq_ignore_ascii_case("[Navigator]");
        } else if in_navigator && !line.is_empty() && !line.starts_with('#') {
            text.push_str("navigator ");
            text.push_str(line);
            text.push('\n');
        }
    }
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(text.as_bytes());
    format!("{:08x}-{}", hasher.finalize(), text.len())
}

/// The cache's state for an instance.
pub fn status(instance_root: &Path, data_dir: &Path) -> Result<NavmeshStatus, String> {
    let tes3mp_dir = instance_tes3mp_dir(instance_root);
    let Some(tool) = find_tool(&tes3mp_dir) else {
        return Ok(NavmeshStatus { state: NavmeshState::Unavailable, built_at: None, db_bytes: None });
    };
    let user_data = user_data_dir(&tool);
    let db_bytes = std::fs::metadata(user_data.join(DB_FILE)).ok().map(|m| m.len());
    if db_bytes.is_none() {
        return Ok(NavmeshStatus { state: NavmeshState::Missing, built_at: None, db_bytes: None });
    }
    let record = read_record(&user_data.join(STATE_FILE));
    let resolved = crate::instance_data::resolve_instance_openmw_config(data_dir)?;
    let state = match &record {
        Some(record) if record.fingerprint == fingerprint(&tool, &tes3mp_dir, &resolved) => NavmeshState::Current,
        _ => NavmeshState::Stale,
    };
    Ok(NavmeshStatus { state, built_at: record.map(|r| r.built_at), db_bytes })
}

/// `"89ba5/89ba5 (100%) navmesh tiles are generated"`: tiles done and in all, which the tool prints in hex
fn parse_progress(line: &str) -> Option<(u64, u64)> {
    let before = line.find(" navmesh tiles are generated")?;
    let head = &line[..before];
    let fraction = head.rsplit(' ').nth(1)?; // "a/b" before "(p%)"
    let (done, total) = fraction.split_once('/')?;
    let parse = |s: &str| u64::from_str_radix(s.trim_start_matches(|c: char| !c.is_ascii_hexdigit()), 16).ok();
    Some((parse(done)?, parse(total)?))
}

/// Builds (or updates) the cache: writes the client config from the load order, as a launch does, then runs
/// openmw-navmeshtool, which also removes tiles the current mods no longer use.
pub fn build(
    instance_root: &Path,
    data_dir: &Path,
    client_files: &[ClientConfigFile],
    progress: &mut Option<ProgressEmitter>,
) -> Result<NavmeshStatus, String> {
    let tes3mp_dir = instance_tes3mp_dir(instance_root);
    let tool = find_tool(&tes3mp_dir).ok_or_else(|| {
        format!("This TES3MP-NG package has no openmw-navmeshtool (looked in {})", tes3mp_dir.display())
    })?;
    let mut emit = |message: &str, step: u64, total: u64| {
        if let Some(emitter) = progress.as_mut() {
            emitter.emit(BackgroundOperationPhase::BuildingNavmesh, message, step, total, None, true);
        }
    };
    emit("Writing the client config", 0, 1);
    crate::client_config::write_instance_client_config(&tes3mp_dir, data_dir, client_files)?;
    let resolved = crate::instance_data::resolve_instance_openmw_config(data_dir)?;
    let fingerprint = fingerprint(&tool, &tes3mp_dir, &resolved);

    emit("Reading the mods' cells", 0, 1);
    let mut command = Command::new(&tool);
    command
        .arg("--remove-unused-tiles")
        .current_dir(tool.parent().unwrap_or(&tes3mp_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A lower priority keeps Nerevar and the rest of the PC responsive while it uses every core
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    let mut child = command.spawn().map_err(|e| format!("Couldn't run {}: {e}", tool.display()))?;

    // stderr is drained on its own thread so a full pipe can't stall the tool
    let stderr = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut tail: Vec<String> = Vec::new();
        if let Some(err) = stderr {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                tail.push(line);
                if tail.len() > 20 {
                    tail.remove(0);
                }
            }
        }
        tail
    });

    let mut tail: Vec<String> = Vec::new();
    let mut last_step = None;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Some((done, total)) = parse_progress(&line) {
                // about once a percent
                let step = done * 100 / total.max(1);
                if last_step != Some(step) {
                    last_step = Some(step);
                    emit(&format!("Building navmesh tiles ({step}%)"), done, total);
                }
            } else if line.contains("Vacuuming") {
                emit("Compacting the navmesh database", 1, 1);
            }
            if !line.contains(" V] ") {
                tail.push(line);
                if tail.len() > 20 {
                    tail.remove(0);
                }
            }
        }
    }
    let status = child.wait().map_err(|e| format!("openmw-navmeshtool failed: {e}"))?;
    let err_tail = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        let detail: Vec<String> = tail.into_iter().chain(err_tail).rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
        return Err(format!("openmw-navmeshtool failed ({status}): {}", detail.join(" / ")));
    }

    let built_at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    let user_data = user_data_dir(&tool);
    let record = BuildRecord { fingerprint, built_at };
    std::fs::write(
        user_data.join(STATE_FILE),
        serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("Failed to save the navmesh state: {e}"))?;
    let db_bytes = std::fs::metadata(user_data.join(DB_FILE)).ok().map(|m| m.len());
    Ok(NavmeshStatus { state: NavmeshState::Current, built_at: Some(built_at), db_bytes })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `NEREVAR_NAVMESH_INSTANCE=<instance folder> NEREVAR_NAVMESH_DATA=<data folder>
    /// cargo test --release --lib live_navmesh_build -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_navmesh_build() {
        let (Ok(instance), Ok(data)) =
            (std::env::var("NEREVAR_NAVMESH_INSTANCE"), std::env::var("NEREVAR_NAVMESH_DATA"))
        else {
            return;
        };
        let (instance, data) = (PathBuf::from(instance), PathBuf::from(data));
        println!("before: {:?}", status(&instance, &data).unwrap());
        let start = std::time::Instant::now();
        let built = build(&instance, &data, &[], &mut None).unwrap();
        println!("built in {:.1?}: {:?}", start.elapsed(), built);
        let after = status(&instance, &data).unwrap();
        println!("after: {after:?}");
        assert_eq!(after.state, NavmeshState::Current);
    }

    #[test]
    fn parses_progress_lines() {
        assert_eq!(
            parse_progress("[01:27:06.644 I] 89ba5/89ba5 (100%) navmesh tiles are generated"),
            Some((0x89ba5, 0x89ba5))
        );
        assert_eq!(
            parse_progress("[01:27:02.207 I] 835f8/89ba5 (95.386%) navmesh tiles are generated"),
            Some((0x835f8, 0x89ba5))
        );
        assert_eq!(parse_progress("[01:27:06.656 I] Generated navmesh for 89ba5 tiles"), None);
    }
}
