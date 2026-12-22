use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use arke_core::index::RootDrive;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetLogicalDriveStringsW,
    GetLogicalDrives, GetVolumeInformationW, OPEN_EXISTING,
};
use windows::Win32::System::Diagnostics::Debug::{
    SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX, SetThreadErrorMode, THREAD_ERROR_MODE,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
    STORAGE_PROPERTY_QUERY, StorageDeviceSeekPenaltyProperty,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows::core::{PCWSTR, PWSTR};

const DRIVE_UNKNOWN: u32 = 0;
const DRIVE_NO_ROOT_DIR: u32 = 1;
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;
const DRIVE_CDROM: u32 = 5;
const DRIVE_RAMDISK: u32 = 6;

#[derive(Clone, Debug)]
pub struct DataPaths {
    pub base_dir: PathBuf,
    pub config_path: PathBuf,
    pub device_id: String,
    pub device_dir: PathBuf,
    pub state_path: PathBuf,
    pub frecency_path: PathBuf,
    pub log_path: PathBuf,
    pub fallback_used: bool,
    pub fallback_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveKind {
    Fixed,
    Removable,
    Remote,
    CdRom,
    RamDisk,
    Unknown,
}

impl DriveKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "Fixed",
            Self::Removable => "Removable",
            Self::Remote => "Remote",
            Self::CdRom => "CD-ROM",
            Self::RamDisk => "RAMDisk",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DriveInfo {
    pub root: PathBuf,
    pub letter: char,
    pub kind: DriveKind,
    pub volume_label: String,
    pub fs_name: String,
    pub volume_serial: Option<u32>,
    pub is_ssd: Option<bool>,
    pub unc_target: Option<String>,
    pub is_network: bool,
    #[allow(dead_code)]
    pub ready: bool,
    pub included: bool,
    pub skip_reason: Option<String>,
}

impl DriveInfo {
    pub fn root_drive(&self) -> RootDrive {
        match self.is_ssd {
            Some(false) => RootDrive::Seeking(format!("drive-{}", self.letter.to_ascii_lowercase())),
            _ => RootDrive::Parallel,
        }
    }

    pub fn drive_key(&self) -> String {
        self.letter.to_ascii_lowercase().to_string()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct DeviceState {
    #[serde(default)]
    volume_serials: HashMap<String, u32>,
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn wide_slice_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// FNV-1a 64-bit hash (deterministic across platforms and Rust versions).
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub fn sanitize_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "UNKNOWN-PC".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn read_machine_guid() -> Option<String> {
    let subkey = to_wide_null(r"SOFTWARE\Microsoft\Cryptography");
    let value_name = to_wide_null("MachineGuid");
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let mut buf = vec![0u8; 512];
    let mut len = buf.len() as u32;
    let mut val_type = REG_VALUE_TYPE(0);
    let qstatus = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if qstatus != ERROR_SUCCESS || len < 2 {
        return None;
    }
    let u16_slice: Vec<u16> = buf[..(len as usize)]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = wide_slice_to_string(&u16_slice).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

fn system_drive_serial() -> Option<u32> {
    let _guard = ErrorModeGuard::suppress_dialogs();
    let sys_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_owned());
    let root = format!("{}\\", sys_drive.trim_end_matches('\\'));
    let wide = to_wide_null(&root);
    let mut serial = 0u32;
    let ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide.as_ptr()),
            None,
            Some(&mut serial),
            None,
            None,
            None,
        )
    };
    ok.ok().map(|()| serial)
}

pub fn compute_device_id() -> String {
    if let Ok(ov) = std::env::var("O_SEARCH_DEVICE_ID_OVERRIDE") {
        let trimmed = ov.trim();
        if !trimmed.is_empty() {
            return sanitize_id(trimmed);
        }
    }
    let computer = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "PC".to_owned());
    let user = std::env::var("USERNAME").unwrap_or_default();
    let machine_id = read_machine_guid()
        .or_else(|| system_drive_serial().map(|s| format!("vol:{s:08x}")))
        .unwrap_or_else(|| "noguid".to_owned());
    let fingerprint_input = format!(
        "{}|{}|{}",
        computer.to_ascii_uppercase(),
        user.to_ascii_lowercase(),
        machine_id.to_ascii_lowercase()
    );
    let hash32 = (fnv1a64(fingerprint_input.as_bytes()) & 0xFFFF_FFFF) as u32;
    format!("{}-{hash32:08x}", sanitize_id(&computer))
}

pub fn resolve_data_dir(cli_override: Option<PathBuf>) -> Result<DataPaths, String> {
    let exe_dir = std::env::current_exe()
        .map_err(|e| format!("无法确定可执行文件路径: {e}"))?
        .parent()
        .ok_or_else(|| "无法确定可执行文件目录".to_owned())?
        .to_path_buf();

    let (base_dir, fallback_used, fallback_reason) = if let Some(override_dir) = cli_override {
        fs::create_dir_all(&override_dir)
            .map_err(|e| format!("无法创建指定数据目录 {}: {e}", override_dir.display()))?;
        (override_dir, false, None)
    } else {
        let portable_dir = exe_dir.join("data");
        match ensure_writable_dir(&portable_dir) {
            Ok(()) => (portable_dir, false, None),
            Err(portable_err) => {
                let local_appdata = std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .ok_or_else(|| {
                        format!(
                            "便携数据目录不可写 ({portable_err}) 且未找到 LOCALAPPDATA"
                        )
                    })?;
                let fb = local_appdata.join("o-search").join("data");
                fs::create_dir_all(&fb)
                    .map_err(|e| format!("无法创建回退数据目录 {}: {e}", fb.display()))?;
                (fb, true, Some(portable_err))
            }
        }
    };

    let device_id = compute_device_id();
    let device_dir = base_dir.join("devices").join(&device_id);
    fs::create_dir_all(&device_dir)
        .map_err(|e| format!("无法创建设备数据目录 {}: {e}", device_dir.display()))?;

    Ok(DataPaths {
        config_path: base_dir.join("config.json"),
        state_path: device_dir.join("device_state.json"),
        frecency_path: device_dir.join("frecency.json"),
        log_path: device_dir.join("o-search.log"),
        device_id,
        device_dir,
        base_dir,
        fallback_used,
        fallback_reason,
    })
}

fn ensure_writable_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let probe = dir.join(format!(".write_probe_{}.tmp", std::process::id()));
    fs::write(&probe, b"ok").map_err(|e| format!("{} 只读/不可写: {e}", dir.display()))?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

/// RAII guard suppressing Windows "Please insert disk into drive X:" modal dialogs.
pub struct ErrorModeGuard {
    prev: THREAD_ERROR_MODE,
}

impl ErrorModeGuard {
    pub fn suppress_dialogs() -> Self {
        let mut prev = THREAD_ERROR_MODE(0);
        let desired = SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX;
        unsafe {
            let _ = SetThreadErrorMode(desired, Some(&mut prev));
        }
        Self { prev }
    }
}

impl Drop for ErrorModeGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = SetThreadErrorMode(self.prev, None);
        }
    }
}

/// Returns current logical drives bitmask (used for fast hot-plug polling).
pub fn logical_drives_mask() -> u32 {
    unsafe { GetLogicalDrives() }
}

/// Queries whether a drive letter (e.g. 'C') has no seek penalty (SSD).
/// Uses dwDesiredAccess = 0, so it works without Administrator rights.
fn query_is_ssd(letter: char) -> Option<bool> {
    let device_path = format!(r"\\.\{letter}:");
    let wide = to_wide_null(&device_path);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        )
    }
    .ok()?;

    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0; 1],
    };
    let mut desc = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            Some(&raw const query as *const _),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            Some(&raw mut desc as *mut _),
            size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            Some(&mut returned),
            None,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    ok.ok().map(|()| !desc.IncursSeekPenalty)
}

/// Reads Windows' stored mapping for drive letter `letter` via `WNetGetConnectionW`.
/// Pure local mount-table query: zero network packets, safe on UI and `--diagnose`.
pub fn query_wnet_connection(letter: char) -> (u32, Option<String>) {
    let local = to_wide_null(&format!("{letter}:"));
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let err = unsafe {
        WNetGetConnectionW(
            PCWSTR(local.as_ptr()),
            Some(PWSTR(buf.as_mut_ptr())),
            &raw mut len,
        )
    };
    let unc = if err == ERROR_SUCCESS || err.0 == 1201 {
        let s = wide_slice_to_string(&buf);
        (!s.trim().is_empty()).then_some(s)
    } else {
        None
    };
    (err.0, unc)
}

/// Checks whether a network root is reachable right now (background thread ONLY!).
/// Uses a fast 1.5s TCP:445 probe on the UNC server host so offline laptops off VPN
/// never stall on a 20-second SMB timeout.
pub fn probe_network_reachable(root: &Path, unc: Option<&str>) -> bool {
    let _guard = ErrorModeGuard::suppress_dialogs();
    if let Some(u) = unc {
        if let Some(rest) = u.strip_prefix(r"\\") {
            let server = rest.split('\\').next().unwrap_or("").trim();
            if !server.is_empty() {
                let target = format!("{server}:445");
                let Ok(addrs) = target.to_socket_addrs() else {
                    return false;
                };
                let timeout = Duration::from_millis(1500);
                let mut any_ok = false;
                for addr in addrs {
                    if TcpStream::connect_timeout(&addr, timeout).is_ok() {
                        any_ok = true;
                        break;
                    }
                }
                if !any_ok {
                    return false;
                }
            }
        }
    }
    fs::read_dir(root).is_ok()
}

/// Deterministic UNC-aware cache filename for a network drive.
/// Remapping `W:\` from `\\srv1\a` to `\\srv2\b` automatically uses a separate cache.
pub fn net_cache_filename(root: &Path, unc: Option<&str>) -> String {
    let root_norm = root
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let input = match unc.map(|s| s.replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase()) {
        Some(u) if !u.is_empty() && u != root_norm => format!("{root_norm}|{u}"),
        _ => root_norm,
    };
    let hash = fnv1a64(input.as_bytes());
    format!("index-net-{hash:016x}.bin")
}

/// Ensures two mapped drive letters pointing at the same UNC share are only walked once.
pub fn deduplicate_network_drives(drives: &mut [DriveInfo]) {
    let mut seen_unc = HashSet::new();
    for d in drives.iter_mut() {
        if !d.is_network || !d.included {
            continue;
        }
        let key = d
            .unc_target
            .as_deref()
            .map(|u| u.replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase());
        if let Some(k) = key {
            if !seen_unc.insert(k) {
                d.included = false;
                d.skip_reason = Some("duplicate share target".to_owned());
            }
        }
    }
}

pub fn discover_drives(include_removable: bool, include_network: bool) -> Vec<DriveInfo> {
    let _guard = ErrorModeGuard::suppress_dialogs();
    let needed = unsafe { GetLogicalDriveStringsW(None) };
    if needed == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; needed as usize + 2];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) };
    if len == 0 {
        return Vec::new();
    }

    let mut result = Vec::new();
    for slice in buf[..len as usize].split(|&c| c == 0) {
        if slice.is_empty() {
            continue;
        }
        let root_str = String::from_utf16_lossy(slice);
        let Some(first) = root_str.chars().next() else {
            continue;
        };
        if !first.is_ascii_alphabetic() {
            continue;
        }
        let letter = first.to_ascii_uppercase();
        let root = PathBuf::from(&root_str);
        let wide = to_wide_null(&root_str);
        let dtype = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
        let kind = match dtype {
            DRIVE_FIXED => DriveKind::Fixed,
            DRIVE_REMOVABLE => DriveKind::Removable,
            DRIVE_REMOTE => DriveKind::Remote,
            DRIVE_CDROM => DriveKind::CdRom,
            DRIVE_RAMDISK => DriveKind::RamDisk,
            DRIVE_UNKNOWN | DRIVE_NO_ROOT_DIR => DriveKind::Unknown,
            _ => DriveKind::Unknown,
        };

        let mut volume_label = String::new();
        let mut fs_name = String::new();
        let mut volume_serial = None;
        let mut ready = false;
        let mut is_ssd = None;
        let mut unc_target = None;
        let mut is_network = false;
        let mut included = false;
        let mut skip_reason = None;

        match kind {
            DriveKind::Fixed | DriveKind::Removable => {
                let want = kind == DriveKind::Fixed || include_removable;
                let mut label_buf = [0u16; 261];
                let mut fs_buf = [0u16; 64];
                let mut serial = 0u32;
                let vol_ok = unsafe {
                    GetVolumeInformationW(
                        PCWSTR(wide.as_ptr()),
                        Some(&mut label_buf),
                        Some(&mut serial),
                        None,
                        None,
                        Some(&mut fs_buf),
                    )
                };
                if vol_ok.is_ok() {
                    volume_label = wide_slice_to_string(&label_buf);
                    fs_name = wide_slice_to_string(&fs_buf);
                    volume_serial = Some(serial);
                    if fs::read_dir(&root).is_ok() {
                        ready = true;
                        if want {
                            included = true;
                            is_ssd = query_is_ssd(letter);
                        } else {
                            skip_reason =
                                Some("removable drive (enable include_removable_drives)".to_owned());
                        }
                    } else {
                        skip_reason = Some("drive root unreadable".to_owned());
                    }
                } else {
                    skip_reason = Some("no media / not ready".to_owned());
                }
            }
            DriveKind::Remote => {
                is_network = true;
                let (rc, unc) = query_wnet_connection(letter);
                unc_target = unc;
                ready = rc == 0;
                if include_network {
                    included = true;
                } else {
                    skip_reason =
                        Some("network drive (enable include_network_drives)".to_owned());
                }
            }
            DriveKind::CdRom => {
                skip_reason = Some("optical drive".to_owned());
            }
            DriveKind::RamDisk => {
                skip_reason = Some("RAM disk".to_owned());
            }
            DriveKind::Unknown => {
                skip_reason = Some("unknown drive type".to_owned());
            }
        }

        result.push(DriveInfo {
            root,
            letter,
            kind,
            volume_label,
            fs_name,
            volume_serial,
            is_ssd,
            unc_target,
            is_network,
            ready,
            included,
            skip_reason,
        });
    }
    deduplicate_network_drives(&mut result);
    result
}

/// Checks saved volume serials for each drive letter. If a drive's serial changed
/// (reformatted/swapped disk/different USB stick), deletes ONLY that drive's cached
/// index files so `IndexSet` cleanly rebuilds it. Returns list of invalidated drive keys.
pub fn reconcile_volume_serials(
    device_dir: &Path,
    state_path: &Path,
    drives: &[DriveInfo],
) -> Vec<String> {
    let mut state: DeviceState = fs::read_to_string(state_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut invalidated = Vec::new();
    let mut dirty = false;
    for d in drives {
        if !d.included || d.is_network {
            continue;
        }
        let Some(serial) = d.volume_serial else {
            continue;
        };
        let key = d.drive_key();
        match state.volume_serials.get(&key).copied() {
            Some(prev) if prev != serial => {
                log::warn!(
                    "drive {}: volume serial changed ({prev:08x} -> {serial:08x}), invalidating cache",
                    d.letter
                );
                clear_drive_cache_files(device_dir, &key);
                state.volume_serials.insert(key.clone(), serial);
                invalidated.push(key);
                dirty = true;
            }
            None => {
                state.volume_serials.insert(key, serial);
                dirty = true;
            }
            Some(_) => {}
        }
    }

    if dirty || !state_path.exists() {
        let _ = save_json_atomic(state_path, &state);
    }
    invalidated
}

pub fn clear_drive_cache_files(device_dir: &Path, drive_key: &str) {
    let prefix = format!("index-drive-{drive_key}.");
    if let Ok(entries) = fs::read_dir(device_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with(&prefix) {
                let _ = fs::remove_file(e.path());
            }
        }
    }
}

pub fn clear_all_device_caches(device_dir: &Path) -> Result<usize, String> {
    let mut removed = 0usize;
    let entries = fs::read_dir(device_dir)
        .map_err(|e| format!("无法读取设备目录 {}: {e}", device_dir.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("index-") || name.starts_with("index.") {
            if fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

pub fn save_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建目录 {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(value).map_err(|e| format!("序列化失败: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes()).map_err(|e| format!("写入临时文件失败 {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("原子替换失败 {}: {e}", path.display()))?;
    Ok(())
}

/// Expands `%VAR%` environment variables (case-insensitive on Windows).
pub fn expand_env_vars(raw: &str) -> PathBuf {
    let env_map: HashMap<String, String> = std::env::vars()
        .map(|(k, v)| (k.to_ascii_uppercase(), v))
        .collect();
    expand_env_vars_with(raw, &env_map)
}

pub fn expand_env_vars_with(raw: &str, env_map: &HashMap<String, String>) -> PathBuf {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '%') {
                let end = i + 1 + end_rel;
                if end > i + 1 {
                    let var_name: String = chars[i + 1..end].iter().collect();
                    let key = var_name.to_ascii_uppercase();
                    if let Some(val) = env_map.get(&key) {
                        out.push_str(val);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    PathBuf::from(out)
}

/// Returns current `(unix_seconds, utc_offset_seconds)` using Win32 local timezone info.
pub fn current_clock() -> arke_core::index_query::Clock {
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tzi = TIME_ZONE_INFORMATION::default();
    let state = unsafe { GetTimeZoneInformation(&mut tzi) };
    // Bias is in minutes: UTC = local + bias => offset = -bias * 60
    let mut bias_min = i64::from(tzi.Bias);
    if state == 1 {
        bias_min += i64::from(tzi.StandardBias);
    } else if state == 2 {
        bias_min += i64::from(tzi.DaylightBias);
    }
    arke_core::index_query::Clock {
        now,
        utc_offset: -bias_min * 60,
    }
}

pub fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_env_vars_case_insensitive() {
        let mut map = HashMap::new();
        map.insert("USERPROFILE".to_owned(), r"C:\Users\alice".to_owned());
        map.insert("APPDATA".to_owned(), r"C:\Users\alice\AppData\Roaming".to_owned());
        assert_eq!(
            expand_env_vars_with(r"%userprofile%\Desktop", &map),
            PathBuf::from(r"C:\Users\alice\Desktop")
        );
        assert_eq!(
            expand_env_vars_with(r"%AppData%\Microsoft", &map),
            PathBuf::from(r"C:\Users\alice\AppData\Roaming\Microsoft")
        );
        assert_eq!(
            expand_env_vars_with(r"%UNKNOWN%\foo", &map),
            PathBuf::from(r"%UNKNOWN%\foo")
        );
    }

    #[test]
    fn device_id_override_and_determinism() {
        let id1 = sanitize_id("PC LAB 01/test");
        assert_eq!(id1, "PC-LAB-01-test");
        assert_eq!(fnv1a64(b"hello"), fnv1a64(b"hello"));
        assert_ne!(fnv1a64(b"pc-a"), fnv1a64(b"pc-b"));
    }

    #[test]
    fn volume_serial_change_invalidates_only_changed_drive() {
        let tmp = std::env::temp_dir().join(format!("o_search_voltest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let state_path = tmp.join("device_state.json");
        fs::write(tmp.join("index-drive-c.bin"), b"c-data").unwrap();
        fs::write(tmp.join("index-drive-d.bin"), b"d-data").unwrap();
        fs::write(tmp.join("index-drive-d.alt.bin"), b"d-alt").unwrap();

        let drives_v1 = vec![
            DriveInfo {
                root: PathBuf::from(r"C:\"),
                letter: 'C',
                kind: DriveKind::Fixed,
                volume_label: String::new(),
                fs_name: "NTFS".to_owned(),
                volume_serial: Some(0x1111_2222),
                is_ssd: Some(true),
                unc_target: None,
                is_network: false,
                ready: true,
                included: true,
                skip_reason: None,
            },
            DriveInfo {
                root: PathBuf::from(r"D:\"),
                letter: 'D',
                kind: DriveKind::Fixed,
                volume_label: String::new(),
                fs_name: "NTFS".to_owned(),
                volume_serial: Some(0x3333_4444),
                is_ssd: Some(true),
                unc_target: None,
                is_network: false,
                ready: true,
                included: true,
                skip_reason: None,
            },
        ];
        assert!(reconcile_volume_serials(&tmp, &state_path, &drives_v1).is_empty());

        let mut drives_v2 = drives_v1;
        drives_v2[1].volume_serial = Some(0x9999_AAAA);
        let inv = reconcile_volume_serials(&tmp, &state_path, &drives_v2);
        assert_eq!(inv, vec!["d".to_owned()]);
        assert!(tmp.join("index-drive-c.bin").exists());
        assert!(!tmp.join("index-drive-d.bin").exists());
        assert!(!tmp.join("index-drive-d.alt.bin").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn net_cache_filename_distinguishes_remapped_unc() {
        let a = net_cache_filename(Path::new(r"W:\"), Some(r"\\srv1\shareA"));
        let b = net_cache_filename(Path::new(r"W:\"), Some(r"\\srv2\shareB"));
        let a_upper = net_cache_filename(Path::new(r"w:\"), Some(r"\\SRV1\SHAREa\"));
        assert_ne!(a, b);
        assert_eq!(a, a_upper);
        assert!(a.starts_with("index-net-") && a.ends_with(".bin"));
    }

    #[test]
    fn deduplicate_network_drives_skips_same_unc() {
        let mut drives = vec![
            DriveInfo {
                root: PathBuf::from(r"W:\"),
                letter: 'W',
                kind: DriveKind::Remote,
                volume_label: String::new(),
                fs_name: String::new(),
                volume_serial: None,
                is_ssd: None,
                unc_target: Some(r"\\fileserver.local\share\proj_a".to_owned()),
                is_network: true,
                ready: true,
                included: true,
                skip_reason: None,
            },
            DriveInfo {
                root: PathBuf::from(r"Z:\"),
                letter: 'Z',
                kind: DriveKind::Remote,
                volume_label: String::new(),
                fs_name: String::new(),
                volume_serial: None,
                is_ssd: None,
                unc_target: Some(r"\\FILESERVER.LOCAL\SHARE\PROJ_A\".to_owned()),
                is_network: true,
                ready: true,
                included: true,
                skip_reason: None,
            },
        ];
        deduplicate_network_drives(&mut drives);
        assert!(drives[0].included);
        assert!(!drives[1].included);
        assert_eq!(drives[1].skip_reason.as_deref(), Some("duplicate share target"));
    }
}
