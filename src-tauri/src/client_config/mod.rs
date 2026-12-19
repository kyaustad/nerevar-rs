//! The client config of an instance's portable TES3MP-NG install (`tes3mp/config/`).
//!
//! Nerevar seeds the install's `openmw.cfg`, `settings.cfg` and synced files such as `shaders.yaml`
//! from the instance's settings (for synced instances, the host's). Players can change them
//! afterwards: a seeded value is only updated when the seeded settings change, and only if the player
//! still has the value Nerevar seeded last. `data=` and `content=` always follow the load order,
//! because servers require the exact content list. The last seeded values are kept in
//! `.nerevar/seeded/` of the instance data folder.

mod controls;
pub use controls::{collect_controls, reset_controls, seed_controls};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::instance_data::{
    nerevar_dir, ClientConfigFile, ResolvedOpenMwConfig, SYNCED_CLIENT_FILES,
};
use crate::instance_settings::{
    format_settings_overlay, parse_settings_cfg, render_settings_cfg, InstanceSettings,
};
use crate::openmw_ini_importer::{cfg_to_string, parse_cfg_contents, MultiStrMap};

const OPENMW_CFG: &str = "openmw.cfg";
const SETTINGS_CFG: &str = "settings.cfg";
const SEEDED_DIR: &str = "seeded";
const SHADERS_YAML: &str = "shaders.yaml";
/// Keys that always follow the load order instead of being seeded.
const MANAGED_KEYS: &[&str] = &["data", "content"];

type SettingsMap = BTreeMap<String, BTreeMap<String, String>>;

/// Everything Nerevar writes into an install's `config/` folder.
pub struct ClientConfig<'a> {
    /// The base config from the player's Morrowind install (encoding, `Data Files`, archives,
    /// fallback values).
    pub base: &'a MultiStrMap,
    pub resolved: &'a ResolvedOpenMwConfig,
    pub settings: &'a InstanceSettings,
    pub files: &'a [ClientConfigFile],
}

pub fn write_client_config(
    config_dir: &Path,
    data_dir: &Path,
    config: &ClientConfig,
) -> Result<(), String> {
    std::fs::create_dir_all(config_dir)
        .map_err(|e| format!("Failed to create {}: {e}", config_dir.display()))?;
    let seeded = seeded_dir(data_dir);
    std::fs::create_dir_all(&seeded)
        .map_err(|e| format!("Failed to create {}: {e}", seeded.display()))?;

    write_openmw_cfg(config_dir, &seeded, config)?;
    write_settings_cfg(config_dir, &seeded, config.settings)?;
    write_files(config_dir, &seeded, config.files)
}

/// Write an instance's client config into its TES3MP-NG install. `client_files` are the host's
/// synced files (empty for the host's own instances). Returns the `config/` folder.
pub fn write_instance_client_config(
    tes3mp_dir: &Path,
    data_dir: &Path,
    client_files: &[ClientConfigFile],
) -> Result<PathBuf, String> {
    let base = crate::openmw_ini_importer::load_base_openmw_cfg()?;
    let resolved = crate::instance_data::resolve_instance_openmw_config(data_dir)?;
    let settings = crate::instance_settings::load_instance_settings(data_dir)?;
    let config_dir = crate::instance_setup::tes3mp_config_dir(tes3mp_dir);
    // The host's own instances seed the shader values set in their settings
    let own_files;
    let files = if client_files.is_empty() {
        own_files = settings_client_files(&settings);
        own_files.as_slice()
    } else {
        client_files
    };
    write_client_config(
        &config_dir,
        data_dir,
        &ClientConfig {
            base: &base,
            resolved: &resolved,
            settings: &settings,
            files,
        },
    )?;

    // Core shader packages replace the install's own shaders
    let load_order = crate::instance_data::load_load_order(data_dir)?;
    let core_shaders = crate::shaders::packages::enabled_core_shader_dirs(data_dir, &load_order);
    crate::shaders::packages::apply_core_shaders(tes3mp_dir, &core_shaders)?;
    Ok(config_dir)
}

/// Files set in the instance's settings (its `shaders.yaml`).
fn settings_client_files(settings: &InstanceSettings) -> Vec<ClientConfigFile> {
    settings
        .shaders_yaml
        .as_ref()
        .map(|contents| ClientConfigFile { name: SHADERS_YAML.to_string(), contents: contents.clone() })
        .into_iter()
        .collect()
}

/// The files a host shares: the instance's `shaders.yaml` when its settings have one, else the
/// host's own game's files in `config_dir`.
pub fn instance_client_files(settings: &InstanceSettings, config_dir: &Path) -> Vec<ClientConfigFile> {
    let from_settings = settings_client_files(settings);
    if from_settings.is_empty() {
        collect_client_files(config_dir)
    } else {
        from_settings
    }
}

/// The files of `config/` that synced clients get from this host.
pub fn collect_client_files(config_dir: &Path) -> Vec<ClientConfigFile> {
    SYNCED_CLIENT_FILES
        .iter()
        .filter_map(|name| {
            let contents = std::fs::read_to_string(config_dir.join(name)).ok()?;
            Some(ClientConfigFile {
                name: (*name).to_string(),
                contents,
            })
        })
        .collect()
}

fn seeded_dir(data_dir: &Path) -> PathBuf {
    nerevar_dir(data_dir).join(SEEDED_DIR)
}

// ---------------------------------------------------------------------------------------------------
// openmw.cfg

fn write_openmw_cfg(config_dir: &Path, seeded: &Path, config: &ClientConfig) -> Result<(), String> {
    let desired = desired_openmw_cfg(config);
    let path = config_dir.join(OPENMW_CFG);
    let seed_path = seeded.join(format!("{OPENMW_CFG}.json"));

    let current = read_text(&path)?.map(|text| parse_cfg_contents(&text)).unwrap_or_default();
    let last_seed: MultiStrMap = read_json(&seed_path)?.unwrap_or_default();
    let seed: MultiStrMap = desired
        .iter()
        .filter(|(key, _)| !MANAGED_KEYS.contains(&key.as_str()))
        .map(|(key, values)| (key.clone(), values.clone()))
        .collect();

    let mut result = three_way(&current, &last_seed, &seed);
    for key in MANAGED_KEYS {
        match desired.get(*key) {
            Some(values) if !values.is_empty() => {
                result.insert((*key).to_string(), values.clone());
            }
            _ => {
                result.remove(*key);
            }
        }
    }

    let mut text = String::from("# Generated by Nerevar. data= and content= follow the instance's load order;\n# other values are yours to change.\n");
    text.push_str(&cfg_to_string(&result));
    write_text(&path, &text)?;
    write_json(&seed_path, &seed)
}

fn desired_openmw_cfg(config: &ClientConfig) -> MultiStrMap {
    let mut desired = config.base.clone();

    // Morrowind's Data Files first, then the load order's folders
    let mut data: Vec<String> = Vec::new();
    for path in config
        .base
        .get("data")
        .into_iter()
        .flatten()
        .chain(config.resolved.data_paths.iter())
    {
        if !data.iter().any(|existing| data_paths_equal(existing, path)) {
            data.push(path.clone());
        }
    }
    desired.insert("data".to_string(), data);
    desired.insert("content".to_string(), config.resolved.content.clone());
    if !config.resolved.encoding.is_empty() {
        desired.insert("encoding".to_string(), vec![config.resolved.encoding.clone()]);
    }

    crate::instance_settings::apply_openmw_cfg_override_lines(
        &mut desired,
        &config.settings.openmw_cfg_overrides,
    );
    desired
}

fn data_paths_equal(left: &str, right: &str) -> bool {
    let normalize = |path: &str| path.trim().trim_matches('"').replace('/', "\\").to_lowercase();
    normalize(left) == normalize(right)
}

/// Apply a new seed over a player's values: each key takes the new seeded value unless the player
/// changed it from the last seed. Keys the seed no longer has are removed if the player kept them.
fn three_way<V: Clone + PartialEq>(
    current: &BTreeMap<String, V>,
    last_seed: &BTreeMap<String, V>,
    seed: &BTreeMap<String, V>,
) -> BTreeMap<String, V> {
    let mut result = current.clone();
    let keys: BTreeSet<&String> = last_seed.keys().chain(seed.keys()).collect();
    for key in keys {
        if current.get(key) != last_seed.get(key) {
            continue; // the player's own value
        }
        match seed.get(key) {
            Some(value) => {
                result.insert(key.clone(), value.clone());
            }
            None => {
                result.remove(key);
            }
        }
    }
    result
}

// ---------------------------------------------------------------------------------------------------
// settings.cfg

fn write_settings_cfg(
    config_dir: &Path,
    seeded: &Path,
    settings: &InstanceSettings,
) -> Result<(), String> {
    let path = config_dir.join(SETTINGS_CFG);
    let seed_path = seeded.join(format!("{SETTINGS_CFG}.json"));
    let seed = parse_settings_cfg(&format_settings_overlay(settings));
    let last_seed: SettingsMap = read_json(&seed_path)?.unwrap_or_default();
    let existing = read_text(&path)?;
    let current = existing.as_deref().map(parse_settings_cfg).unwrap_or_default();

    let mut result = current.clone();
    let sections: BTreeSet<&String> = last_seed.keys().chain(seed.keys()).collect();
    for section in sections {
        let empty = BTreeMap::new();
        let merged = three_way(
            current.get(section).unwrap_or(&empty),
            last_seed.get(section).unwrap_or(&empty),
            seed.get(section).unwrap_or(&empty),
        );
        if merged.is_empty() {
            result.remove(section);
        } else {
            result.insert(section.clone(), merged);
        }
    }

    // Leave a player's settings.cfg alone when nothing changes, so OpenMW's own layout is kept
    if existing.is_none() || result != current {
        write_text(&path, &render_settings_cfg(&result))?;
    }
    write_json(&seed_path, &seed)
}

// ---------------------------------------------------------------------------------------------------
// Synced files

fn write_files(config_dir: &Path, seeded: &Path, files: &[ClientConfigFile]) -> Result<(), String> {
    let seeded_files = seeded.join("files");
    std::fs::create_dir_all(&seeded_files).map_err(|e| e.to_string())?;

    for name in SYNCED_CLIENT_FILES {
        let path = config_dir.join(name);
        let seed_path = seeded_files.join(name);
        let new = files.iter().find(|file| file.name == *name).map(|file| &file.contents);
        let last = read_text(&seed_path)?;
        let current = read_text(&path)?;

        if current.is_some() && current != last {
            // The player's own version
        } else if let Some(contents) = new {
            write_text(&path, contents)?;
        } else if current.is_some() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }

        match new {
            Some(contents) => write_text(&seed_path, contents)?,
            None if seed_path.exists() => std::fs::remove_file(&seed_path).map_err(|e| e.to_string())?,
            None => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------------

fn read_text(path: &Path) -> Result<Option<String>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    std::fs::read_to_string(path)
        .map(Some)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))
}

fn write_text(path: &Path, contents: &str) -> Result<(), String> {
    std::fs::write(path, contents).map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    match read_text(path)? {
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("Invalid {}: {e}", path.display())),
        None => Ok(None),
    }
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let json = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    write_text(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance_settings::SettingValue;

    fn temp_dirs(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("nerevar-client-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        (root.clone(), root.join("tes3mp/config"), root.join("data"))
    }

    fn base() -> MultiStrMap {
        parse_cfg_contents(
            "encoding=win1252\ndata=\"C:\\Morrowind\\Data Files\"\nfallback-archive=Morrowind.bsa\nfallback=LightAttenuation_UseConstant,0\n",
        )
    }

    fn resolved(content: &[&str]) -> ResolvedOpenMwConfig {
        ResolvedOpenMwConfig {
            encoding: "win1252".into(),
            data_paths: vec!["\"C:\\Morrowind\\Data Files\"".into(), "\"C:\\mods\\Better Bodies\"".into()],
            content: content.iter().map(|c| c.to_string()).collect(),
        }
    }

    fn settings(view_distance: i64, overrides: &[&str]) -> InstanceSettings {
        let mut settings = InstanceSettings::default();
        settings.openmw_settings = BTreeMap::from([(
            "Camera".to_string(),
            BTreeMap::from([("viewing distance".to_string(), SettingValue::Integer(view_distance))]),
        )]);
        settings.openmw_cfg_overrides = overrides.iter().map(|o| o.to_string()).collect();
        settings
    }

    fn write(config_dir: &Path, data_dir: &Path, content: &[&str], settings: &InstanceSettings, files: &[ClientConfigFile]) {
        let base = base();
        let resolved = resolved(content);
        write_client_config(
            config_dir,
            data_dir,
            &ClientConfig { base: &base, resolved: &resolved, settings, files },
        )
        .unwrap();
    }

    fn openmw(config_dir: &Path) -> MultiStrMap {
        parse_cfg_contents(&std::fs::read_to_string(config_dir.join(OPENMW_CFG)).unwrap())
    }

    #[test]
    fn openmw_cfg_follows_load_order_and_keeps_player_values() {
        let (root, config_dir, data_dir) = temp_dirs("openmw");
        write(&config_dir, &data_dir, &["Morrowind.esm", "Better Bodies.esp"], &settings(7168, &["groundcover=Grass.esp"]), &[]);

        let cfg = openmw(&config_dir);
        assert_eq!(cfg["data"].len(), 2, "Data Files is listed once");
        assert_eq!(cfg["content"], vec!["Morrowind.esm", "Better Bodies.esp"]);
        assert_eq!(cfg["groundcover"], vec!["Grass.esp"]);
        assert_eq!(cfg["fallback-archive"], vec!["Morrowind.bsa"]);

        // The player adds an archive and their own setting
        let mut text = std::fs::read_to_string(config_dir.join(OPENMW_CFG)).unwrap();
        text = text.replace("fallback-archive=Morrowind.bsa", "fallback-archive=Morrowind.bsa\nfallback-archive=Extra.bsa");
        text.push_str("no-sound=1\n");
        std::fs::write(config_dir.join(OPENMW_CFG), text).unwrap();

        // The load order and the host's groundcover change
        write(&config_dir, &data_dir, &["Morrowind.esm"], &settings(7168, &["groundcover=Moss.esp"]), &[]);
        let cfg = openmw(&config_dir);
        assert_eq!(cfg["content"], vec!["Morrowind.esm"]);
        assert_eq!(cfg["groundcover"], vec!["Moss.esp"]);
        assert_eq!(cfg["fallback-archive"], vec!["Morrowind.bsa", "Extra.bsa"]);
        assert_eq!(cfg["no-sound"], vec!["1"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_are_seeded_then_left_to_the_player() {
        let (root, config_dir, data_dir) = temp_dirs("settings");
        write(&config_dir, &data_dir, &["Morrowind.esm"], &settings(7168, &[]), &[]);
        let path = config_dir.join(SETTINGS_CFG);
        assert!(std::fs::read_to_string(&path).unwrap().contains("viewing distance = 7168"));

        // A host change reaches a player who kept the seeded value
        write(&config_dir, &data_dir, &["Morrowind.esm"], &settings(8192, &[]), &[]);
        assert!(std::fs::read_to_string(&path).unwrap().contains("viewing distance = 8192"));

        // The player lowers it; later host changes don't override them
        let text = std::fs::read_to_string(&path).unwrap().replace("viewing distance = 8192", "viewing distance = 4096");
        std::fs::write(&path, format!("{text}\n[GUI]\nsubtitles = true\n")).unwrap();
        write(&config_dir, &data_dir, &["Morrowind.esm"], &settings(10000, &[]), &[]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("viewing distance = 4096"));
        assert!(text.contains("subtitles = true"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn synced_files_are_seeded_then_left_to_the_player() {
        let (root, config_dir, data_dir) = temp_dirs("files");
        let shaders = |contents: &str| vec![ClientConfigFile { name: "shaders.yaml".into(), contents: contents.into() }];
        let path = config_dir.join("shaders.yaml");

        write(&config_dir, &data_dir, &["Morrowind.esm"], &settings(7168, &[]), &shaders("bloom: 1"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bloom: 1");
        write(&config_dir, &data_dir, &["Morrowind.esm"], &settings(7168, &[]), &shaders("bloom: 2"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bloom: 2");

        std::fs::write(&path, "bloom: 0").unwrap();
        write(&config_dir, &data_dir, &["Morrowind.esm"], &settings(7168, &[]), &shaders("bloom: 3"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bloom: 0");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Installs the published TES3MP-NG v0.51.0, configures it with Nerevar's code from the
    /// Morrowind install in `NEREVAR_TEST_MORROWIND` (its Data Files folder; Steam's by default),
    /// and checks that an automatic client logs into the instance's own server. Opens a game window
    /// for up to a minute: `cargo test --lib -- --ignored --nocapture published_release_end_to_end`
    #[cfg(windows)]
    #[tokio::test]
    #[ignore]
    async fn published_release_end_to_end() {
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let morrowind = std::env::var("NEREVAR_TEST_MORROWIND").unwrap_or_else(|_| {
            r"C:\Program Files (x86)\Steam\steamapps\common\Morrowind\Data Files".to_string()
        });
        let root = std::env::temp_dir().join(format!("nerevar-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let tes3mp = root.join("tes3mp");
        let data_dir = root.join("data");

        let release = crate::github_getters::find_release_by_tag("v0.51.0").await.unwrap();
        crate::github_getters::install_release(&release, &tes3mp).await.unwrap();

        // The client config, from the Morrowind install like onboarding does
        let base_path = root.join("openmw.base.cfg");
        crate::openmw_ini_importer::setup_base_openmw_cfg_at(&base_path, Path::new(&morrowind)).unwrap();
        let base = crate::openmw_ini_importer::load_cfg_file(&base_path).unwrap();
        let resolved = ResolvedOpenMwConfig {
            encoding: "win1252".into(),
            data_paths: vec![],
            content: vec!["Morrowind.esm".into(), "Tribunal.esm".into(), "Bloodmoon.esm".into()],
        };
        let mut settings = InstanceSettings::default();
        settings.openmw_settings_cfg_overrides =
            "[Video]\nwindow mode = 2\nresolution x = 800\nresolution y = 600\n".into();
        write_client_config(
            &tes3mp.join("config"),
            &data_dir,
            &ClientConfig { base: &base, resolved: &resolved, settings: &settings, files: &[] },
        )
        .unwrap();

        // The instance's own server, never announced to the public master server
        crate::instance_setup::apply_server_defaults(
            &tes3mp,
            &crate::data::NewInstanceConfig {
                release_id: release.id.to_string(),
                instance_name: "e2e".into(),
                instance_description: String::new(),
                instance_root_path: root.to_string_lossy().into_owned(),
                instance_data_dir: data_dir.to_string_lossy().into_owned(),
                server_host_name: "Nerevar e2e".into(),
                max_players: 4,
                server_port: 25600,
                password: String::new(),
                master_server_enabled: false,
            },
        )
        .unwrap();

        let server_log = root.join("server.log");
        let mut server = Command::new(tes3mp.join("tes3mp-server.exe"))
            .current_dir(&tes3mp)
            .stdout(std::fs::File::create(&server_log).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_secs(3));
        let mut client = Command::new(tes3mp.join("openmw.exe"))
            .current_dir(&tes3mp)
            .args(["--tes3mp-autologin", "NerevarE2E", "--tes3mp-autologin-password", "nerevar-e2e"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let started = Instant::now();
        let mut logged_in = false;
        while started.elapsed() < Duration::from_secs(60) {
            let log = std::fs::read_to_string(&server_log).unwrap_or_default();
            if log.contains("NerevarE2E (0) is now the Lua world authority") {
                logged_in = true;
                break;
            }
            if let Ok(Some(status)) = client.try_wait() {
                println!("client exited early with {status}");
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let _ = client.kill();
        let _ = server.kill();
        std::thread::sleep(Duration::from_secs(1));

        let client_log = std::fs::read_dir(tes3mp.join("config"))
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().starts_with("tes3mp-client-"))
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
            .unwrap_or_default();
        println!("--- server log tail\n{}", tail(&std::fs::read_to_string(&server_log).unwrap_or_default(), 15));
        println!("--- client log tail\n{}", tail(&client_log, 15));
        assert!(logged_in, "the client didn't log in");
        assert!(client_log.contains(&tes3mp.join("config").join("openmw.cfg").display().to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    fn tail(text: &str, lines: usize) -> String {
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }

    #[test]
    fn collects_only_listed_files() {
        let (root, config_dir, _) = temp_dirs("collect");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(config_dir.join("shaders.yaml"), "chain: []").unwrap();
        std::fs::write(config_dir.join("input_v3.xml"), "<bindings/>").unwrap();
        let files = collect_client_files(&config_dir);
        assert_eq!(files, vec![ClientConfigFile { name: "shaders.yaml".into(), contents: "chain: []".into() }]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
