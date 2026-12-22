use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::device::{DataPaths, save_json_atomic};

pub const CURRENT_SCHEMA_VERSION: u32 = 2;

fn default_true() -> bool {
    true
}

fn default_net_max_items() -> usize {
    2_000_000
}

fn default_net_refresh_hours() -> u64 {
    24
}

fn default_net_threads() -> usize {
    4
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexMode {
    #[default]
    AutoFixedDrives,
    Custom,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub index_mode: IndexMode,
    pub custom_roots: Vec<String>,
    pub extra_roots: Vec<String>,
    pub excluded: Vec<String>,
    pub include_removable_drives: bool,
    #[serde(default = "default_true")]
    pub include_network_drives: bool,
    #[serde(default = "default_net_max_items")]
    pub network_max_items_per_drive: usize,
    #[serde(default = "default_net_refresh_hours")]
    pub network_refresh_after_hours: u64,
    #[serde(default = "default_net_threads")]
    pub network_threads: usize,
    pub exclude_windows: bool,
    pub exclude_appdata: bool,
    pub include_local_programs: bool,
    pub skip_build_dirs: bool,
    pub show_hidden: bool,
    pub tap_interval_ms: u64,
    pub max_results: usize,
    pub refresh_after_hours: u64,
    pub incremental: bool,
    pub threads: usize,
    pub show_on_start: bool,
    pub show_tray_icon: bool,
    pub frecency_enabled: bool,
    pub default_exclusions_added_back: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            index_mode: IndexMode::AutoFixedDrives,
            custom_roots: Vec::new(),
            extra_roots: Vec::new(),
            excluded: Vec::new(),
            include_removable_drives: false,
            include_network_drives: true,
            network_max_items_per_drive: default_net_max_items(),
            network_refresh_after_hours: default_net_refresh_hours(),
            network_threads: default_net_threads(),
            exclude_windows: true,
            exclude_appdata: true,
            include_local_programs: true,
            skip_build_dirs: true,
            show_hidden: false,
            tap_interval_ms: 420,
            max_results: 80,
            refresh_after_hours: 12,
            incremental: false,
            threads: 0,
            show_on_start: true,
            show_tray_icon: true,
            frecency_enabled: true,
            default_exclusions_added_back: Vec::new(),
        }
    }
}

/// Legacy v0.1.2 configuration layout.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LegacyConfigV1 {
    roots: Vec<String>,
    excluded: Vec<String>,
    tap_interval_ms: Option<u64>,
    max_results: Option<usize>,
    show_hidden: Option<bool>,
    refresh_after_hours: Option<u64>,
    skip_build_dirs: Option<bool>,
    threads: Option<usize>,
    show_on_start: Option<bool>,
}

impl Config {
    pub fn effective_threads(&self) -> usize {
        if self.threads > 0 {
            self.threads.clamp(1, 16)
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8))
                .unwrap_or(4)
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        save_json_atomic(path, self)
    }

    pub fn load_or_migrate(paths: &DataPaths) -> (Self, Option<String>) {
        let cfg_path = &paths.config_path;
        if !cfg_path.exists() {
            let cfg = Self::default();
            let note = match cfg.save(cfg_path) {
                Ok(()) => Some("已创建默认跨设备配置 (schema v2)".to_owned()),
                Err(e) => Some(format!("警告: 无法写入默认配置: {e}")),
            };
            return (cfg, note);
        }

        let raw = match fs::read_to_string(cfg_path) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("failed to read config {}: {e}", cfg_path.display());
                return (Self::default(), Some(format!("读取配置失败，已使用默认值: {e}")));
            }
        };

        // Check JSON validity and schema_version first.
        let val: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => {
                let bak = paths.base_dir.join("config.corrupt.bak.json");
                let _ = fs::copy(cfg_path, &bak);
                let cfg = Self::default();
                let _ = cfg.save(cfg_path);
                let msg = format!(
                    "配置文件 JSON 损坏 ({e})，已备份至 config.corrupt.bak.json 并恢复默认配置"
                );
                log::warn!("{msg}");
                return (cfg, Some(msg));
            }
        };

        let schema_ver = val
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as u32;

        if schema_ver < CURRENT_SCHEMA_VERSION {
            let bak = paths.base_dir.join("config.v1.bak.json");
            if !bak.exists() {
                let _ = fs::copy(cfg_path, &bak);
            }
            let migrated = migrate_v1(&val);
            let _ = migrated.save(cfg_path);
            let removed = cleanup_legacy_root_caches(&paths.base_dir);
            let msg = format!(
                "已将旧版配置 (v{schema_ver}) 迁移至跨设备 schema v2 (备份: config.v1.bak.json，清理旧缓存 {removed} 个)"
            );
            log::info!("{msg}");
            return (migrated, Some(msg));
        }

        let missing_net_key = val.get("include_network_drives").is_none();
        match serde_json::from_value::<Self>(val) {
            Ok(mut cfg) => {
                cfg.schema_version = CURRENT_SCHEMA_VERSION;
                cfg.tap_interval_ms = cfg.tap_interval_ms.clamp(180, 1200);
                cfg.max_results = cfg.max_results.clamp(10, 500);
                cfg.network_threads = cfg.network_threads.clamp(1, 8);
                let note = if missing_net_key {
                    let _ = cfg.save(cfg_path);
                    Some("已为现有配置启用映射网络盘默认索引 (include_network_drives=true)".to_owned())
                } else {
                    None
                };
                (cfg, note)
            }
            Err(e) => {
                let bak = paths.base_dir.join("config.corrupt.bak.json");
                let _ = fs::copy(cfg_path, &bak);
                let cfg = Self::default();
                let _ = cfg.save(cfg_path);
                let msg = format!("配置文件字段无效 ({e})，已恢复默认配置");
                log::warn!("{msg}");
                (cfg, Some(msg))
            }
        }
    }
}

fn is_legacy_default_root(raw: &str) -> bool {
    let lower = raw.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase();
    if lower == "d:" || lower == "c:" {
        return true;
    }
    if lower.contains(r"\start menu\programs") {
        return true;
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let pl = profile.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase();
        if lower == pl {
            return true;
        }
    }
    // Also detect generic C:\Users\<name> roots from another PC
    if lower.starts_with(r"c:\users\") && lower[9..].split('\\').count() == 1 {
        return true;
    }
    false
}

fn is_legacy_default_exclusion(raw: &str) -> bool {
    let lower = raw.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase();
    lower.ends_with(r"\appdata")
        || lower.ends_with(r"\$recycle.bin")
        || lower.ends_with(r"\system volume information")
        || lower.contains(r"devtools\rust\cargo\registry")
}

fn migrate_v1(val: &serde_json::Value) -> Config {
    let legacy: LegacyConfigV1 = serde_json::from_value(val.clone()).unwrap_or_default();
    let mut cfg = Config::default();
    if let Some(v) = legacy.tap_interval_ms {
        cfg.tap_interval_ms = v.clamp(180, 1200);
    }
    if let Some(v) = legacy.max_results {
        cfg.max_results = v.clamp(10, 500);
    }
    if let Some(v) = legacy.show_hidden {
        cfg.show_hidden = v;
    }
    if let Some(v) = legacy.refresh_after_hours {
        cfg.refresh_after_hours = v;
    }
    if let Some(v) = legacy.skip_build_dirs {
        cfg.skip_build_dirs = v;
    }
    if let Some(v) = legacy.threads {
        cfg.threads = v;
    }
    if let Some(v) = legacy.show_on_start {
        cfg.show_on_start = v;
    }
    // Always set incremental = false when migrating from v1 (crucial completeness fix).
    cfg.incremental = false;
    cfg.index_mode = IndexMode::AutoFixedDrives;
    cfg.schema_version = CURRENT_SCHEMA_VERSION;

    for r in legacy.roots {
        if !r.trim().is_empty() && !is_legacy_default_root(&r) {
            cfg.extra_roots.push(r);
        }
    }
    for e in legacy.excluded {
        if !e.trim().is_empty() && !is_legacy_default_exclusion(&e) {
            cfg.excluded.push(e);
        }
    }
    cfg
}

fn cleanup_legacy_root_caches(base_dir: &Path) -> usize {
    let targets = [
        "index.arke",
        "index.arke.alt",
        "index.alt.arke",
        "index.walked",
        "index.delta",
        "index.ckp",
    ];
    let mut removed = 0usize;
    for name in targets {
        let p = base_dir.join(name);
        if p.exists() && fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_v1_preserves_prefs_and_custom_roots() {
        let raw = r#"{
            "roots": [
                "C:\\Users\\oldpc",
                "D:\\",
                "C:\\ProgramData\\Microsoft\\Windows\\Start Menu\\Programs",
                "C:\\Users\\oldpc\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs",
                "Z:\\SharedProject"
            ],
            "excluded": [
                "C:\\Users\\oldpc\\AppData",
                "D:\\$RECYCLE.BIN",
                "C:\\PrivateTemp"
            ],
            "tap_interval_ms": 380,
            "max_results": 60,
            "show_hidden": true,
            "refresh_after_hours": 6,
            "skip_build_dirs": false,
            "incremental": true,
            "threads": 4,
            "show_on_start": false
        }"#;
        let val: serde_json::Value = serde_json::from_str(raw).unwrap();
        let cfg = migrate_v1(&val);
        assert_eq!(cfg.schema_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(cfg.index_mode, IndexMode::AutoFixedDrives);
        assert!(!cfg.incremental);
        assert_eq!(cfg.tap_interval_ms, 380);
        assert_eq!(cfg.max_results, 60);
        assert!(cfg.show_hidden);
        assert_eq!(cfg.refresh_after_hours, 6);
        assert!(!cfg.skip_build_dirs);
        assert_eq!(cfg.threads, 4);
        assert!(!cfg.show_on_start);
        assert_eq!(cfg.extra_roots, vec![r"Z:\SharedProject".to_owned()]);
        assert_eq!(cfg.excluded, vec![r"C:\PrivateTemp".to_owned()]);
    }

    #[test]
    fn malformed_config_recovers_cleanly() {
        let tmp = std::env::temp_dir().join(format!("o_search_cfgtest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let paths = DataPaths {
            base_dir: tmp.clone(),
            config_path: tmp.join("config.json"),
            device_id: "TEST".to_owned(),
            device_dir: tmp.join("devices").join("TEST"),
            state_path: tmp.join("devices").join("TEST").join("device_state.json"),
            frecency_path: tmp.join("devices").join("TEST").join("frecency.json"),
            log_path: tmp.join("devices").join("TEST").join("o-search.log"),
            fallback_used: false,
            fallback_reason: None,
        };
        fs::write(&paths.config_path, b"{broken json").unwrap();
        let (cfg, note) = Config::load_or_migrate(&paths);
        assert_eq!(cfg.schema_version, CURRENT_SCHEMA_VERSION);
        assert!(note.is_some());
        assert!(tmp.join("config.corrupt.bak.json").exists());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn v2_config_without_network_key_defaults_true_and_persists() {
        let tmp = std::env::temp_dir().join(format!("o_search_netcfg_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let paths = DataPaths {
            base_dir: tmp.clone(),
            config_path: tmp.join("config.json"),
            device_id: "TEST".to_owned(),
            device_dir: tmp.join("devices").join("TEST"),
            state_path: tmp.join("devices").join("TEST").join("device_state.json"),
            frecency_path: tmp.join("devices").join("TEST").join("frecency.json"),
            log_path: tmp.join("devices").join("TEST").join("o-search.log"),
            fallback_used: false,
            fallback_reason: None,
        };
        fs::write(&paths.config_path, r#"{"schema_version": 2, "max_results": 75}"#).unwrap();
        let (cfg, note) = Config::load_or_migrate(&paths);
        assert!(cfg.include_network_drives);
        assert_eq!(cfg.network_max_items_per_drive, 2_000_000);
        assert_eq!(cfg.network_refresh_after_hours, 24);
        assert_eq!(cfg.network_threads, 4);
        assert_eq!(cfg.max_results, 75);
        assert!(note.is_some());
        let saved = fs::read_to_string(&paths.config_path).unwrap();
        assert!(saved.contains("include_network_drives"));
        let _ = fs::remove_dir_all(&tmp);
    }
}
