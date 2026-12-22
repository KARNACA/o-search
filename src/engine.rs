use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use arke_core::frecency::{Frecency, Visit};
use arke_core::fs::RealFs;
use arke_core::index::{DefaultExclusions, IndexHit, KnownFolders, RootDrive};
use arke_core::index_query::NameMatch;
use arke_core::index_service::{IndexOptions, IndexService, IndexSet, IndexStatus, RootStatus};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::config::{Config, IndexMode};
use crate::device::{
    DataPaths, DriveInfo, current_clock, discover_drives, expand_env_vars, logical_drives_mask,
    net_cache_filename, now_unix_secs, probe_network_reachable, reconcile_volume_serials,
    save_json_atomic,
};

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub path: PathBuf,
    pub name: String,
    pub parent: String,
    pub is_dir: bool,
    pub size: u64,
    #[allow(dead_code)]
    pub modified: Option<SystemTime>,
    pub highlights: Vec<Range<usize>>,
    pub score: u32,
    pub is_app_shortcut: bool,
}

#[derive(Clone, Debug)]
pub struct NetDriveStatus {
    pub root: PathBuf,
    pub unc: Option<String>,
    pub online: bool,
    pub probing: bool,
    pub count: Option<usize>,
    pub scanning: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct StatusSnapshot {
    pub drive_status: IndexStatus,
    pub apps_status: IndexStatus,
    pub net_statuses: Vec<NetDriveStatus>,
    pub total_count: Option<usize>,
    pub scanning: Option<usize>,
    pub local_scanning: Option<usize>,
    pub net_scanning: Option<usize>,
    #[allow(dead_code)]
    pub live: bool,
    #[allow(dead_code)]
    pub waiting: bool,
    #[allow(dead_code)]
    pub partial: bool,
    pub root_statuses: Vec<RootStatus>,
    #[allow(dead_code)]
    pub drives: Vec<DriveInfo>,
    pub effective_roots: Vec<PathBuf>,
    #[allow(dead_code)]
    pub effective_net_roots: Vec<(PathBuf, Option<String>)>,
    #[allow(dead_code)]
    pub effective_exclusions: Vec<PathBuf>,
    pub apps_roots: Vec<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedVisit {
    path: PathBuf,
    is_dir: bool,
    weight: f64,
    last: u64,
}

fn load_frecency(path: &Path) -> Frecency {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return Frecency::default(),
    };
    let saved: Vec<SavedVisit> = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Frecency::default(),
    };
    let visits = saved.into_iter().map(|v| Visit {
        path: v.path,
        is_dir: v.is_dir,
        weight: v.weight,
        last: v.last,
    });
    Frecency::from_visits(visits, now_unix_secs())
}

fn save_frecency(path: &Path, frecency: &Frecency) {
    let saved: Vec<SavedVisit> = frecency
        .visits()
        .map(|v| SavedVisit {
            path: v.path.clone(),
            is_dir: v.is_dir,
            weight: v.weight,
            last: v.last,
        })
        .collect();
    let _ = save_json_atomic(path, &saved);
}

fn lower_thread_priority() {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

fn normalize_key(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn is_path_within(child: &Path, parent: &Path) -> bool {
    let c = normalize_key(child);
    let p = normalize_key(parent);
    if c == p {
        return true;
    }
    if let Some(rest) = c.strip_prefix(&p) {
        return rest.starts_with('\\');
    }
    false
}

fn push_unique_existing(out: &mut Vec<PathBuf>, seen: &mut HashSet<String>, p: PathBuf) {
    if !p.exists() {
        return;
    }
    let key = normalize_key(&p);
    if seen.insert(key) {
        out.push(p);
    }
}

pub struct ComputedPlan {
    pub drives: Vec<DriveInfo>,
    pub roots: Vec<PathBuf>,
    pub root_drives: Vec<RootDrive>,
    pub network_roots: Vec<(PathBuf, Option<String>)>,
    pub exclusions: Vec<PathBuf>,
    pub apps_roots: Vec<PathBuf>,
}

fn is_unc_path(raw: &str) -> bool {
    raw.trim().starts_with(r"\\") || raw.trim().starts_with("//")
}

pub fn compute_plan(cfg: &Config, paths: &DataPaths) -> ComputedPlan {
    let drives = discover_drives(cfg.include_removable_drives, cfg.include_network_drives);
    let mut roots = Vec::new();
    let mut root_drives = Vec::new();
    let mut seen_roots = HashSet::new();
    let mut network_roots: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut seen_net = HashSet::new();

    match cfg.index_mode {
        IndexMode::AutoFixedDrives => {
            for d in &drives {
                if !d.included {
                    continue;
                }
                if d.is_network {
                    let key = d
                        .unc_target
                        .as_deref()
                        .map(|u| normalize_key(Path::new(u)))
                        .unwrap_or_else(|| normalize_key(&d.root));
                    if seen_net.insert(key) {
                        network_roots.push((d.root.clone(), d.unc_target.clone()));
                    }
                } else {
                    let key = normalize_key(&d.root);
                    if seen_roots.insert(key) {
                        roots.push(d.root.clone());
                        root_drives.push(d.root_drive());
                    }
                }
            }
            for raw in &cfg.extra_roots {
                if is_unc_path(raw) {
                    let p = expand_env_vars(raw);
                    let key = normalize_key(&p);
                    if seen_net.insert(key) {
                        let unc_str = p.to_string_lossy().into_owned();
                        network_roots.push((p, Some(unc_str)));
                    }
                    continue;
                }
                let p = expand_env_vars(raw);
                if !p.exists() {
                    continue;
                }
                let covered = roots.iter().any(|r| is_path_within(&p, r))
                    || network_roots.iter().any(|(r, _)| is_path_within(&p, r));
                if !covered {
                    let key = normalize_key(&p);
                    if seen_roots.insert(key) {
                        roots.push(p);
                        root_drives.push(RootDrive::Parallel);
                    }
                }
            }
        }
        IndexMode::Custom => {
            for raw in cfg.custom_roots.iter().chain(cfg.extra_roots.iter()) {
                let p = expand_env_vars(raw);
                if is_unc_path(raw) {
                    let key = normalize_key(&p);
                    if seen_net.insert(key) {
                        let unc_str = p.to_string_lossy().into_owned();
                        network_roots.push((p, Some(unc_str)));
                    }
                } else if p.exists() {
                    let key = normalize_key(&p);
                    if seen_roots.insert(key) {
                        roots.push(p);
                        root_drives.push(RootDrive::Parallel);
                    }
                }
            }
        }
    }

    // Build exclusions for the main drive index
    let mut exclusions = Vec::new();
    let mut seen_excl = HashSet::new();

    let sys_drive = std::env::var("SystemDrive")
        .unwrap_or_else(|_| "C:".to_owned())
        .trim_end_matches('\\')
        .to_owned();
    let sys_drive_root = PathBuf::from(format!("{sys_drive}\\"));

    // System drive OS noise exclusions
    if cfg.exclude_windows {
        let win_dir = std::env::var_os("SystemRoot")
            .or_else(|| std::env::var_os("windir"))
            .map(PathBuf::from)
            .unwrap_or_else(|| sys_drive_root.join("Windows"));
        push_unique_existing(&mut exclusions, &mut seen_excl, win_dir);
    }

    if cfg.exclude_appdata {
        let users_dir = sys_drive_root.join("Users");
        if let Ok(entries) = fs::read_dir(&users_dir) {
            for e in entries.flatten() {
                let appdata = e.path().join("AppData");
                if appdata.is_dir() {
                    push_unique_existing(&mut exclusions, &mut seen_excl, appdata);
                }
            }
        }
    }

    // Always exclude noisy OS/staging directories on the system drive
    for rel in [
        r"$Recycle.Bin",
        r"System Volume Information",
        r"Config.Msi",
        r"Recovery",
        r"MSOCache",
        r"OneDriveTemp",
        r"$SysReset",
        r"PerfLogs",
        r"adobeTemp",
    ] {
        push_unique_existing(&mut exclusions, &mut seen_excl, sys_drive_root.join(rel));
    }

    if let Some(pd) = std::env::var_os("ProgramData").map(PathBuf::from) {
        for rel in [
            r"Package Cache",
            r"Microsoft\Windows Defender",
            r"Microsoft\Search",
        ] {
            push_unique_existing(&mut exclusions, &mut seen_excl, pd.join(rel));
        }
    }

    // Non-system local drives: recycle bin, volume info, recovery
    for d in &drives {
        if !d.included || d.is_network {
            continue;
        }
        if normalize_key(&d.root) != normalize_key(&sys_drive_root) {
            for rel in [r"$Recycle.Bin", r"System Volume Information", r"Recovery"] {
                push_unique_existing(&mut exclusions, &mut seen_excl, d.root.join(rel));
            }
        }
    }

    // User-configured exclusions
    for raw in &cfg.excluded {
        let p = expand_env_vars(raw);
        push_unique_existing(&mut exclusions, &mut seen_excl, p);
    }

    // Always exclude o-search's own data directories to prevent self-watch rebuild loops
    push_unique_existing(&mut exclusions, &mut seen_excl, paths.base_dir.clone());
    push_unique_existing(&mut exclusions, &mut seen_excl, paths.device_dir.clone());

    // Build separate apps & shortcuts roots (never blocked by AppData exclusion!)
    let mut apps_roots = Vec::new();
    let mut seen_apps = HashSet::new();
    if let Some(pd) = std::env::var_os("ProgramData").map(PathBuf::from) {
        push_unique_existing(
            &mut apps_roots,
            &mut seen_apps,
            pd.join(r"Microsoft\Windows\Start Menu\Programs"),
        );
    }
    if let Some(ad) = std::env::var_os("APPDATA").map(PathBuf::from) {
        push_unique_existing(
            &mut apps_roots,
            &mut seen_apps,
            ad.join(r"Microsoft\Windows\Start Menu\Programs"),
        );
    }
    if cfg.include_local_programs {
        if let Some(lad) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            push_unique_existing(&mut apps_roots, &mut seen_apps, lad.join("Programs"));
        }
    }

    ComputedPlan {
        drives,
        roots,
        root_drives,
        network_roots,
        exclusions,
        apps_roots,
    }
}

struct NetDriveSlot {
    root: PathBuf,
    unc: Option<String>,
    #[allow(dead_code)]
    cache_path: PathBuf,
    online: AtomicBool,
    probing: AtomicBool,
    service: RwLock<Option<Arc<IndexService>>>,
}

struct InnerState {
    drives_set: Option<IndexSet>,
    apps_svc: Option<IndexService>,
    net_slots: Vec<Arc<NetDriveSlot>>,
    plan: ComputedPlan,
    last_drive_mask: u32,
}

pub struct SearchEngine {
    paths: DataPaths,
    cfg: RwLock<Config>,
    inner: RwLock<InnerState>,
    frecency: Mutex<Frecency>,
    on_change: Arc<dyn Fn() + Send + Sync>,
    stopped: Arc<AtomicBool>,
}

impl SearchEngine {
    pub fn start(
        paths: DataPaths,
        cfg: Config,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(on_change);
        let plan = compute_plan(&cfg, &paths);
        let invalidated = reconcile_volume_serials(&paths.device_dir, &paths.state_path, &plan.drives);
        if !invalidated.is_empty() {
            log::info!("invalidated drives due to volume serial change: {invalidated:?}");
        }
        let mask = logical_drives_mask();
        let (drives_set, apps_svc) = start_services(&paths, &cfg, &plan, Arc::clone(&on_change));
        let net_slots = start_network_services(&paths, &cfg, &plan, Arc::clone(&on_change));
        let frecency = load_frecency(&paths.frecency_path);

        let engine = Arc::new(Self {
            paths,
            cfg: RwLock::new(cfg),
            inner: RwLock::new(InnerState {
                drives_set,
                apps_svc,
                net_slots,
                plan,
                last_drive_mask: mask,
            }),
            frecency: Mutex::new(frecency),
            on_change,
            stopped: Arc::new(AtomicBool::new(false)),
        });

        // Background hot-plug drive watcher
        let weak = Arc::downgrade(&engine);
        let stopped = Arc::clone(&engine.stopped);
        let _ = std::thread::Builder::new()
            .name("o-search-hotplug".to_owned())
            .spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_secs(15));
                    if stopped.load(Ordering::Relaxed) {
                        return;
                    }
                    let Some(eng) = weak.upgrade() else {
                        return;
                    };
                    eng.check_hotplug();
                }
            });

        engine
    }

    pub fn config(&self) -> Config {
        self.cfg.read().clone()
    }

    #[allow(dead_code)]
    pub fn paths(&self) -> &DataPaths {
        &self.paths
    }

    fn check_hotplug(&self) {
        let cur_mask = logical_drives_mask();
        let changed = {
            let mut inner = self.inner.write();
            if cur_mask == inner.last_drive_mask {
                return;
            }
            inner.last_drive_mask = cur_mask;
            let cfg = self.cfg.read().clone();
            let new_plan = compute_plan(&cfg, &self.paths);
            let old_keys: Vec<String> = inner.plan.roots.iter().map(|p| normalize_key(p)).collect();
            let new_keys: Vec<String> = new_plan.roots.iter().map(|p| normalize_key(p)).collect();
            let old_net: Vec<String> = inner
                .plan
                .network_roots
                .iter()
                .map(|(p, u)| format!("{}|{:?}", normalize_key(p), u))
                .collect();
            let new_net: Vec<String> = new_plan
                .network_roots
                .iter()
                .map(|(p, u)| format!("{}|{:?}", normalize_key(p), u))
                .collect();
            old_keys != new_keys || old_net != new_net
        };
        if changed {
            log::info!("logical drives changed (mask {cur_mask:#x}), reloading index services");
            self.reload_services();
        }
    }

    #[allow(dead_code)]
    pub fn update_config(&self, new_cfg: Config) -> Result<(), String> {
        new_cfg.save(&self.paths.config_path)?;
        *self.cfg.write() = new_cfg;
        self.reload_services();
        Ok(())
    }

    pub fn reload_services(&self) {
        let cfg = self.cfg.read().clone();
        let plan = compute_plan(&cfg, &self.paths);
        reconcile_volume_serials(&self.paths.device_dir, &self.paths.state_path, &plan.drives);
        let mask = logical_drives_mask();
        let (drives_set, apps_svc) =
            start_services(&self.paths, &cfg, &plan, Arc::clone(&self.on_change));
        let net_slots =
            start_network_services(&self.paths, &cfg, &plan, Arc::clone(&self.on_change));

        let (old_drives, old_apps, old_net) = {
            let mut inner = self.inner.write();
            let od = std::mem::replace(&mut inner.drives_set, drives_set);
            let oa = std::mem::replace(&mut inner.apps_svc, apps_svc);
            let on = std::mem::replace(&mut inner.net_slots, net_slots);
            inner.plan = plan;
            inner.last_drive_mask = mask;
            (od, oa, on)
        };
        if let Some(d) = old_drives {
            d.save_changes();
        }
        if let Some(a) = old_apps {
            a.save_changes();
        }
        for slot in old_net {
            if let Some(svc) = slot.service.read().as_ref() {
                svc.save_changes();
            }
        }
        (self.on_change)();
    }

    pub fn rebuild(&self) {
        let inner = self.inner.read();
        if let Some(d) = &inner.drives_set {
            d.rebuild();
        }
        if let Some(a) = &inner.apps_svc {
            a.rebuild();
        }
        for slot in &inner.net_slots {
            if slot.online.load(Ordering::Relaxed) {
                if let Some(svc) = slot.service.read().as_ref() {
                    svc.rebuild();
                }
            }
        }
        (self.on_change)();
    }

    pub fn record_open(&self, path: &Path, is_dir: bool) {
        let enabled = self.cfg.read().frecency_enabled;
        if !enabled {
            return;
        }
        let mut frec = self.frecency.lock();
        frec.record(path, is_dir, now_unix_secs());
        save_frecency(&self.paths.frecency_path, &frec);
    }

    pub fn status_snapshot(&self) -> StatusSnapshot {
        let inner = self.inner.read();
        let drive_status = inner
            .drives_set
            .as_ref()
            .map_or_else(IndexStatus::default, IndexSet::status);
        let apps_status = inner
            .apps_svc
            .as_ref()
            .map_or_else(IndexStatus::default, IndexService::status);

        let mut net_statuses = Vec::with_capacity(inner.net_slots.len());
        let mut net_count_sum = 0usize;
        let mut net_has_count = false;
        let mut net_scan_sum = 0usize;
        let mut net_is_scanning = false;
        let mut net_live = false;
        let mut net_waiting = false;
        let mut net_partial = false;

        for slot in &inner.net_slots {
            let svc_status = slot.service.read().as_ref().map(|s| s.status());
            let (count, scanning) = match svc_status {
                Some(st) => {
                    if let Some(c) = st.count {
                        net_count_sum += c;
                        net_has_count = true;
                    }
                    if let Some(sc) = st.scanning {
                        net_scan_sum += sc;
                        net_is_scanning = true;
                    }
                    net_live |= st.live;
                    net_waiting |= st.waiting;
                    net_partial |= st.partial;
                    (st.count, st.scanning)
                }
                None => (None, None),
            };
            net_statuses.push(NetDriveStatus {
                root: slot.root.clone(),
                unc: slot.unc.clone(),
                online: slot.online.load(Ordering::Relaxed),
                probing: slot.probing.load(Ordering::Relaxed),
                count,
                scanning,
            });
        }

        let local_total = match (drive_status.count, apps_status.count) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let total_count = match (local_total, net_has_count) {
            (Some(l), true) => Some(l + net_count_sum),
            (Some(l), false) => Some(l),
            (None, true) => Some(net_count_sum),
            (None, false) => None,
        };
        let local_scanning = match (drive_status.scanning, apps_status.scanning) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let net_scanning = net_is_scanning.then_some(net_scan_sum);
        let scanning = match (local_scanning, net_scanning) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let root_statuses = inner
            .drives_set
            .as_ref()
            .map_or_else(Vec::new, IndexSet::root_status);

        StatusSnapshot {
            drive_status,
            apps_status,
            net_statuses,
            total_count,
            scanning,
            local_scanning,
            net_scanning,
            live: drive_status.live || apps_status.live || net_live,
            waiting: drive_status.waiting || apps_status.waiting || net_waiting,
            partial: drive_status.partial || apps_status.partial || net_partial,
            root_statuses,
            drives: inner.plan.drives.clone(),
            effective_roots: inner.plan.roots.clone(),
            effective_net_roots: inner.plan.network_roots.clone(),
            effective_exclusions: inner.plan.exclusions.clone(),
            apps_roots: inner.plan.apps_roots.clone(),
        }
    }

    /// Waits for local drives/apps first (typically <2.5s), then optionally waits up to
    /// `net_wait` for online network drives to complete or accumulate partial results.
    pub fn wait_until_ready(
        &self,
        local_timeout: Duration,
        net_wait: Duration,
        mut on_tick: impl FnMut(&StatusSnapshot),
    ) -> bool {
        let start = Instant::now();
        std::thread::sleep(Duration::from_millis(250));
        let mut local_ready = false;
        loop {
            let snap = self.status_snapshot();
            on_tick(&snap);
            if snap.local_scanning.is_none()
                && (snap.drive_status.count.is_some() || snap.effective_roots.is_empty())
                && (snap.apps_status.count.is_some() || snap.apps_roots.is_empty())
            {
                local_ready = true;
                break;
            }
            if start.elapsed() >= local_timeout {
                break;
            }
            std::thread::sleep(Duration::from_millis(350));
        }

        if local_ready && net_wait > Duration::ZERO && !self.inner.read().net_slots.is_empty() {
            let net_start = Instant::now();
            loop {
                let snap = self.status_snapshot();
                on_tick(&snap);
                let any_probing = snap.net_statuses.iter().any(|n| n.probing);
                let any_online_scanning = snap
                    .net_statuses
                    .iter()
                    .any(|n| n.online && (n.scanning.is_some() || n.count.is_none()));
                if !any_probing && !any_online_scanning {
                    break;
                }
                if net_start.elapsed() >= net_wait {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }

        if local_ready {
            std::thread::sleep(Duration::from_millis(300));
        }
        local_ready
    }

    pub fn search(&self, query: &str, cancel: &AtomicBool) -> Option<Vec<SearchHit>> {
        let cfg = self.cfg.read().clone();
        let trimmed = query.trim();

        if trimmed.is_empty() {
            if !cfg.frecency_enabled {
                return Some(Vec::new());
            }
            let snap = self.frecency.lock().snapshot(now_unix_secs());
            let mut hits = Vec::new();
            for item in snap.items().iter().take(20) {
                if !item.path.exists() {
                    continue;
                }
                let meta = fs::metadata(&item.path).ok();
                hits.push(hit_from_raw(
                    item.path.clone(),
                    item.is_dir,
                    meta.as_ref().map(|m| if item.is_dir { 0 } else { m.len() }).unwrap_or(0),
                    meta.and_then(|m| m.modified().ok()),
                    Vec::new(),
                    (item.value * 100.0) as u32,
                    is_start_menu_shortcut(&item.path),
                ));
            }
            return Some(hits);
        }

        let clock = current_clock();
        let limit = cfg.max_results.max(40) * 2;
        let show_hidden = cfg.show_hidden;

        let (drive_hits, app_hits, net_hits) = {
            let inner = self.inner.read();
            let dh = match &inner.drives_set {
                Some(set) => set.search_until(trimmed, clock, NameMatch::Any, limit, show_hidden, cancel)?,
                None => Vec::new(),
            };
            let ah = match &inner.apps_svc {
                Some(svc) => svc.search_until(trimmed, clock, NameMatch::Any, limit, show_hidden, cancel)?,
                None => Vec::new(),
            };
            let mut nh = Vec::new();
            for slot in &inner.net_slots {
                if let Some(svc) = slot.service.read().as_ref() {
                    let hits = svc.search_until(trimmed, clock, NameMatch::Any, limit, show_hidden, cancel)?;
                    nh.extend(hits);
                }
            }
            (dh, ah, nh)
        };

        if cancel.load(Ordering::Relaxed) {
            return None;
        }

        let frec_snap = if cfg.frecency_enabled {
            Some(self.frecency.lock().snapshot(now_unix_secs()))
        } else {
            None
        };

        let query_lower = trimmed.to_lowercase();
        let mut dedup: HashMap<String, SearchHit> = HashMap::new();
        for (is_apps, raw_hits) in [(true, app_hits), (false, drive_hits), (false, net_hits)] {
            for h in raw_hits {
                let key = normalize_key(&h.path);
                let is_shortcut = is_start_menu_shortcut(&h.path) || (is_apps && is_lnk(&h.path));
                let mut score = h.score();
                if is_shortcut {
                    score = score.saturating_add(app_shortcut_boost(&query_lower, &h.path));
                }
                if let Some(fsnap) = &frec_snap {
                    let fv = fsnap.value_of(&key);
                    if fv > 0.0 {
                        let boost = (fv * 40.0).min(240.0) as u32;
                        score = score.saturating_add(boost);
                    }
                }
                let converted = convert_hit(h, score, is_shortcut);
                match dedup.get(&key) {
                    Some(existing) if existing.score >= converted.score => {}
                    _ => {
                        dedup.insert(key, converted);
                    }
                }
            }
        }

        let mut out: Vec<SearchHit> = dedup.into_values().collect();
        out.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.is_app_shortcut.cmp(&a.is_app_shortcut))
                .then_with(|| a.name.len().cmp(&b.name.len()))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        out.truncate(cfg.max_results);
        Some(out)
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        let inner = self.inner.read();
        if let Some(d) = &inner.drives_set {
            d.save_changes();
        }
        if let Some(a) = &inner.apps_svc {
            a.save_changes();
        }
        for slot in &inner.net_slots {
            if let Some(svc) = slot.service.read().as_ref() {
                svc.save_changes();
            }
        }
        let frec = self.frecency.lock();
        save_frecency(&self.paths.frecency_path, &frec);
    }
}

fn is_lnk(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
}

fn is_start_menu_shortcut(path: &Path) -> bool {
    is_lnk(path)
        && path
            .to_string_lossy()
            .to_ascii_lowercase()
            .contains(r"\start menu\programs\")
}

/// Match-quality-aware boost for Start Menu app shortcuts so weak fuzzy matches
/// (e.g. "intime" in "Security Configuration Management.lnk") and uninstallers
/// are never boosted above real files or exact app matches.
pub fn app_shortcut_boost(query_lower: &str, path: &Path) -> u32 {
    if query_lower.is_empty() {
        return 0;
    }
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if stem.contains("uninstall") || stem.contains("卸载") {
        return 0;
    }
    if stem == query_lower || stem.starts_with(query_lower) {
        120
    } else if stem.contains(query_lower) {
        50
    } else {
        0
    }
}

fn convert_hit(h: IndexHit, score: u32, is_app_shortcut: bool) -> SearchHit {
    hit_from_raw(
        h.path,
        h.is_dir,
        h.size,
        h.modified,
        h.highlights,
        score,
        is_app_shortcut,
    )
}

fn hit_from_raw(
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: Option<SystemTime>,
    highlights: Vec<Range<usize>>,
    score: u32,
    is_app_shortcut: bool,
) -> SearchHit {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    SearchHit {
        path,
        name,
        parent,
        is_dir,
        size,
        modified,
        highlights,
        score,
        is_app_shortcut,
    }
}

fn start_services(
    paths: &DataPaths,
    cfg: &Config,
    plan: &ComputedPlan,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> (Option<IndexSet>, Option<IndexService>) {
    let fs: Arc<dyn arke_core::fs::Fs> = Arc::new(RealFs);
    let known = KnownFolders::of_this_user(vec![paths.base_dir.clone(), paths.device_dir.clone()]);
    let defaults = DefaultExclusions::new(&known, &cfg.default_exclusions_added_back);
    let thread_init: arke_core::index_service::ThreadInit = Arc::new(lower_thread_priority);
    let refresh_after = Duration::from_secs(cfg.refresh_after_hours.max(1) * 3600);
    let threads = cfg.effective_threads();

    let drives_set = if !plan.roots.is_empty() {
        let opts = IndexOptions {
            roots: plan.roots.clone(),
            drives: plan.root_drives.clone(),
            cache: Some(paths.device_dir.join("index.bin")),
            threads,
            thread_init: Arc::clone(&thread_init),
            refresh_after,
            journal: None,
            can_build: Arc::new(|| true),
            skip_build_dirs: cfg.skip_build_dirs,
            passive: false,
            excluded: plan.exclusions.clone(),
            defaults: defaults.clone(),
            max_items: None,
            incremental: cfg.incremental,
            private_bytes: || None,
        };
        let cb = Arc::clone(&on_change);
        Some(IndexSet::start(Arc::clone(&fs), opts, move || cb()))
    } else {
        None
    };

    let apps_svc = if !plan.apps_roots.is_empty() {
        let apps_opts = IndexOptions {
            roots: plan.apps_roots.clone(),
            drives: vec![RootDrive::Parallel; plan.apps_roots.len()],
            cache: Some(paths.device_dir.join("index-apps.bin")),
            threads: 2,
            thread_init,
            refresh_after,
            journal: None,
            can_build: Arc::new(|| true),
            skip_build_dirs: true,
            passive: false,
            // Intentionally empty so AppData exclusion on C:\ never hides Start Menu or Local\Programs
            excluded: Vec::new(),
            defaults: DefaultExclusions::new(&known, &[]),
            max_items: None,
            incremental: false,
            private_bytes: || None,
        };
        let cb = Arc::clone(&on_change);
        Some(IndexService::start(fs, apps_opts, move || cb()))
    } else {
        None
    };

    (drives_set, apps_svc)
}

fn start_network_services(
    paths: &DataPaths,
    cfg: &Config,
    plan: &ComputedPlan,
    on_change: Arc<dyn Fn() + Send + Sync>,
) -> Vec<Arc<NetDriveSlot>> {
    let mut slots = Vec::with_capacity(plan.network_roots.len());
    let threads = cfg.network_threads.clamp(1, 8);
    let refresh_after = Duration::from_secs(cfg.network_refresh_after_hours.max(1) * 3600);
    let max_items = (cfg.network_max_items_per_drive > 0).then_some(cfg.network_max_items_per_drive);
    let skip_build_dirs = cfg.skip_build_dirs;
    let user_excluded: Vec<PathBuf> = cfg
        .excluded
        .iter()
        .map(|raw| expand_env_vars(raw))
        .collect();

    for (root, unc) in &plan.network_roots {
        let cache_path = paths
            .device_dir
            .join(net_cache_filename(root, unc.as_deref()));
        let slot = Arc::new(NetDriveSlot {
            root: root.clone(),
            unc: unc.clone(),
            cache_path: cache_path.clone(),
            online: AtomicBool::new(false),
            probing: AtomicBool::new(true),
            service: RwLock::new(None),
        });
        slots.push(Arc::clone(&slot));

        let slot_bg = Arc::clone(&slot);
        let cb_bg = Arc::clone(&on_change);
        let excl_for_root: Vec<PathBuf> = user_excluded
            .iter()
            .filter(|e| is_path_within(e, root))
            .cloned()
            .collect();
        let _ = std::thread::Builder::new()
            .name("o-search-net-init".to_owned())
            .spawn(move || {
                let online = probe_network_reachable(&slot_bg.root, slot_bg.unc.as_deref());
                slot_bg.online.store(online, Ordering::Relaxed);
                slot_bg.probing.store(false, Ordering::Relaxed);
                log::info!(
                    "network drive {} ({:?}): {}",
                    slot_bg.root.display(),
                    slot_bg.unc.as_deref().unwrap_or("-"),
                    if online {
                        "online -> indexing (incremental)"
                    } else {
                        "offline -> passive cache only"
                    }
                );
                let fs: Arc<dyn arke_core::fs::Fs> = Arc::new(RealFs);
                let opts = IndexOptions {
                    roots: vec![slot_bg.root.clone()],
                    drives: Vec::new(),
                    cache: Some(cache_path),
                    threads,
                    thread_init: Arc::new(lower_thread_priority),
                    refresh_after,
                    journal: None,
                    can_build: Arc::new(|| true),
                    skip_build_dirs,
                    passive: !online,
                    excluded: excl_for_root,
                    defaults: DefaultExclusions::default(),
                    max_items,
                    incremental: true,
                    private_bytes: || None,
                };
                let cb_svc = Arc::clone(&cb_bg);
                let svc = Arc::new(IndexService::start(fs, opts, move || cb_svc()));
                *slot_bg.service.write() = Some(svc);
                cb_bg();
            });
    }
    slots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_shortcut_boost_respects_match_quality_and_uninstallers() {
        assert_eq!(
            app_shortcut_boost("rhino", Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Rhino 8\Rhino 8.lnk")),
            120
        );
        assert_eq!(
            app_shortcut_boost("rhino", Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\D5 LiveSync\Uninstall D5 LiveSync for Rhino.lnk")),
            0
        );
        assert_eq!(
            app_shortcut_boost("intime", Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Administrative Tools\Security Configuration Management.lnk")),
            0
        );
        assert_eq!(
            app_shortcut_boost("antigravity", Path::new(r"C:\Users\u\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Antigravity.lnk")),
            120
        );
        assert_eq!(
            app_shortcut_boost("cad", Path::new(r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\AutoCAD LT 2022.lnk")),
            50
        );
    }

    #[test]
    fn live_watch_detects_create_and_delete() {
        let base = std::env::temp_dir().join(format!("o_search_watch_{}", std::process::id()));
        let watch_root = base.join("watched");
        let data_dir = base.join("data");
        let dev_dir = data_dir.join("devices").join("TEST-WATCH");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&watch_root).unwrap();
        fs::create_dir_all(&dev_dir).unwrap();

        let paths = DataPaths {
            config_path: data_dir.join("config.json"),
            state_path: dev_dir.join("device_state.json"),
            frecency_path: dev_dir.join("frecency.json"),
            log_path: dev_dir.join("o-search.log"),
            device_id: "TEST-WATCH".to_owned(),
            device_dir: dev_dir,
            base_dir: data_dir,
            fallback_used: false,
            fallback_reason: None,
        };
        let cfg = Config {
            index_mode: IndexMode::Custom,
            custom_roots: vec![watch_root.to_string_lossy().into_owned()],
            include_local_programs: false,
            exclude_windows: false,
            exclude_appdata: false,
            incremental: false,
            ..Config::default()
        };

        let engine = SearchEngine::start(paths, cfg, || {});
        assert!(engine.wait_until_ready(Duration::from_secs(10), Duration::ZERO, |_| {}));

        let probe_name = "o_search_live_probe_98765.txt";
        let probe_path = watch_root.join(probe_name);
        fs::write(&probe_path, b"live-probe").unwrap();

        let cancel = AtomicBool::new(false);
        let t_create = Instant::now();
        let mut found = false;
        while t_create.elapsed() < Duration::from_secs(5) {
            let hits = engine.search("o_search_live_probe_98765", &cancel).unwrap_or_default();
            if hits.iter().any(|h| h.name == probe_name) {
                found = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        assert!(found, "live watch did not detect newly created file within 5s");

        fs::remove_file(&probe_path).unwrap();
        let t_del = Instant::now();
        let mut removed = false;
        while t_del.elapsed() < Duration::from_secs(5) {
            let hits = engine.search("o_search_live_probe_98765", &cancel).unwrap_or_default();
            if !hits.iter().any(|h| h.name == probe_name) {
                removed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        assert!(removed, "live watch did not detect deleted file within 5s");

        engine.shutdown();
        drop(engine);
        std::thread::sleep(Duration::from_millis(200));
        let _ = fs::remove_dir_all(&base);
    }
}
