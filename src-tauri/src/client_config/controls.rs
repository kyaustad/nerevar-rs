//! Default controls: the host's key bindings, given to players once.
//!
//! Unlike the synced files, which follow the host until the player changes them, these belong to the player
//! from the start: OpenMW rewrites them every time the game closes. A first sync writes the host's, later
//! syncs leave them alone, and the player can ask for the host's again with [`reset_controls`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};

use super::{read_json, seeded_dir, write_json};
use crate::instance_data::{ControlsFile, CONTROLS_FILES};

/// The files that were offered to this player before, whether they were written or the player had their own
const SEEDED_CONTROLS: &str = "controls.json";
/// Larger files are neither shared nor accepted
const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;

/// The host's control files in its game's `config/` folder.
pub fn collect_controls(config_dir: &Path) -> Vec<ControlsFile> {
    CONTROLS_FILES
        .iter()
        .filter_map(|name| {
            let contents = std::fs::read(config_dir.join(name)).ok()?;
            if contents.is_empty() || contents.len() > MAX_FILE_BYTES {
                return None;
            }
            Some(ControlsFile { name: (*name).to_string(), contents_base64: STANDARD.encode(contents) })
        })
        .collect()
}

/// Only plain names from `CONTROLS_FILES` are accepted from a host.
fn decode(files: &[ControlsFile]) -> Result<Vec<(&'static str, Vec<u8>)>, String> {
    let mut decoded = Vec::new();
    for name in CONTROLS_FILES {
        let Some(file) = files.iter().find(|file| file.name == *name) else {
            continue;
        };
        let contents = STANDARD
            .decode(&file.contents_base64)
            .map_err(|e| format!("The host's {name} is damaged: {e}"))?;
        if contents.is_empty() || contents.len() > MAX_FILE_BYTES {
            return Err(format!("The host's {name} has an unexpected size"));
        }
        decoded.push((*name, contents));
    }
    Ok(decoded)
}

/// Write through a temporary file, so an interrupted write can't leave half a file for the game to read.
fn write_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".nerevar-tmp");
    let temp = PathBuf::from(temp);
    std::fs::write(&temp, contents)
        .and_then(|()| std::fs::rename(&temp, path))
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

/// Give a player the host's controls on their first sync. A file the player already has is theirs.
pub fn seed_controls(config_dir: &Path, data_dir: &Path, files: &[ControlsFile]) -> Result<(), String> {
    let files = decode(files)?;
    if files.is_empty() {
        return Ok(());
    }
    let seeded = seeded_dir(data_dir);
    let marker = seeded.join(SEEDED_CONTROLS);
    let mut offered: BTreeSet<String> = read_json(&marker)?.unwrap_or_default();
    let before = offered.len();

    for (name, contents) in files {
        if !offered.insert(name.to_string()) {
            continue;
        }
        let path = config_dir.join(name);
        if !path.exists() {
            std::fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;
            write_file(&path, &contents)?;
        }
    }

    if offered.len() != before {
        std::fs::create_dir_all(&seeded).map_err(|e| e.to_string())?;
        write_json(&marker, &offered)?;
    }
    Ok(())
}

/// Replace a player's controls with the host's. Their own are kept next to them, as `<name>.bak-<time>`.
pub fn reset_controls(config_dir: &Path, files: &[ControlsFile]) -> Result<(), String> {
    let files = decode(files)?;
    if files.is_empty() {
        return Err("The host hasn't shared any controls. Sync again after the host updates Nerevar and saves the instance.".into());
    }
    std::fs::create_dir_all(config_dir).map_err(|e| e.to_string())?;

    // Back up everything before replacing anything
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%3f");
    for (name, _) in &files {
        let path = config_dir.join(name);
        if path.is_file() {
            std::fs::copy(&path, config_dir.join(format!("{name}.bak-{stamp}")))
                .map_err(|e| format!("Failed to back up {}: {e}", path.display()))?;
        }
    }
    for (name, contents) in &files {
        write_file(&config_dir.join(name), contents)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("nerevar-controls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = root.join("config");
        std::fs::create_dir_all(&config).unwrap();
        (root.clone(), config, root.join("data"))
    }

    fn file(name: &str, contents: &[u8]) -> ControlsFile {
        ControlsFile { name: name.into(), contents_base64: STANDARD.encode(contents) }
    }

    #[test]
    fn first_sync_writes_the_hosts_controls_and_later_ones_keep_the_players() {
        let (root, config, data) = dirs("seed");
        let binary = [0u8, 255, 1, 128];
        seed_controls(&config, &data, &[file("input_v3.xml", b"alt"), file("player_storage.bin", &binary)]).unwrap();
        assert_eq!(std::fs::read(config.join("input_v3.xml")).unwrap(), b"alt");
        assert_eq!(std::fs::read(config.join("player_storage.bin")).unwrap(), binary);

        std::fs::write(config.join("input_v3.xml"), "mine").unwrap();
        std::fs::remove_file(config.join("player_storage.bin")).unwrap();
        seed_controls(&config, &data, &[file("input_v3.xml", b"new"), file("player_storage.bin", b"new")]).unwrap();
        assert_eq!(std::fs::read(config.join("input_v3.xml")).unwrap(), b"mine");
        assert!(!config.join("player_storage.bin").exists(), "only the first sync writes it");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_player_who_already_has_controls_keeps_them() {
        let (root, config, data) = dirs("existing");
        std::fs::write(config.join("input_v3.xml"), "mine").unwrap();
        seed_controls(&config, &data, &[file("input_v3.xml", b"host")]).unwrap();
        assert_eq!(std::fs::read(config.join("input_v3.xml")).unwrap(), b"mine");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_host_without_controls_leaves_the_first_sync_open() {
        let (root, config, data) = dirs("older-host");
        seed_controls(&config, &data, &[]).unwrap();
        seed_controls(&config, &data, &[file("input_v3.xml", b"host")]).unwrap();
        assert_eq!(std::fs::read(config.join("input_v3.xml")).unwrap(), b"host");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reset_writes_the_hosts_controls_and_backs_up_the_players() {
        let (root, config, _) = dirs("reset");
        std::fs::write(config.join("input_v3.xml"), "mine").unwrap();
        reset_controls(&config, &[file("input_v3.xml", b"host")]).unwrap();
        assert_eq!(std::fs::read(config.join("input_v3.xml")).unwrap(), b"host");
        let backup = std::fs::read_dir(&config)
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().starts_with("input_v3.xml.bak-"))
            .expect("a backup");
        assert_eq!(std::fs::read(backup.path()).unwrap(), b"mine");
        assert!(reset_controls(&config, &[]).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn other_names_and_damaged_files_are_not_written() {
        let (root, config, data) = dirs("names");
        seed_controls(&config, &data, &[file("../evil.txt", b"x"), file("settings.cfg", b"x")]).unwrap();
        assert!(!root.join("evil.txt").exists());
        assert!(!config.join("settings.cfg").exists());

        std::fs::write(config.join("input_v3.xml"), "mine").unwrap();
        let damaged = ControlsFile { name: "player_storage.bin".into(), contents_base64: "%%%".into() };
        assert!(reset_controls(&config, &[file("input_v3.xml", b"host"), damaged]).is_err());
        assert_eq!(std::fs::read(config.join("input_v3.xml")).unwrap(), b"mine", "nothing is half applied");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collects_only_the_control_files() {
        let (root, config, _) = dirs("collect");
        std::fs::write(config.join("input_v3.xml"), "keys").unwrap();
        std::fs::write(config.join("tes3mp-client.cfg"), "password").unwrap();
        assert_eq!(collect_controls(&config), vec![file("input_v3.xml", b"keys")]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
