#![windows_subsystem = "windows"]

mod app;
mod config;
mod device;
mod engine;
mod hotkey;
mod icons;
mod logger;

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WPARAM};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{HWND_BROADCAST, PostMessageW};
use windows::core::PCWSTR;

use crate::app::{OSearchApp, WINDOW_HEIGHT, WINDOW_WIDTH};
use crate::config::Config;
use crate::device::{clear_all_device_caches, resolve_data_dir};
use crate::engine::{SearchEngine, compute_plan};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MUTEX_NAME: &str = "Local\\O-SEARCH.SingleInstance.v2";

#[derive(Default)]
struct CliArgs {
    hidden: bool,
    rebuild: bool,
    diagnose: bool,
    index_once: bool,
    verify_query: Option<String>,
    wait_network_secs: Option<u64>,
    data_dir: Option<PathBuf>,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut out = CliArgs::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        if arg == "--hidden" {
            out.hidden = true;
        } else if arg == "--rebuild" {
            out.rebuild = true;
        } else if arg == "--diagnose" || arg == "--status" {
            out.diagnose = true;
        } else if arg == "--index-once" {
            out.index_once = true;
        } else if arg == "--help" || arg == "-h" {
            out.help = true;
        } else if arg == "--version" || arg == "-V" {
            out.version = true;
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            if val.is_empty() {
                return Err("--data-dir= 后面需要一个目录路径".to_owned());
            }
            out.data_dir = Some(PathBuf::from(val));
        } else if arg == "--data-dir" {
            let val = it
                .next()
                .ok_or_else(|| "--data-dir 后面需要一个目录路径".to_owned())?;
            out.data_dir = Some(PathBuf::from(val));
        } else if let Some(val) = arg.strip_prefix("--verify-query=") {
            out.verify_query = Some(val.to_owned());
        } else if arg == "--verify-query" {
            let val = it
                .next()
                .ok_or_else(|| "--verify-query 后面需要一个搜索词".to_owned())?;
            out.verify_query = Some(val);
        } else if let Some(val) = arg.strip_prefix("--wait-network-secs=") {
            let secs = val
                .parse::<u64>()
                .map_err(|_| "--wait-network-secs= 需要一个非负整数".to_owned())?;
            out.wait_network_secs = Some(secs);
        } else if arg == "--wait-network-secs" {
            let val = it
                .next()
                .ok_or_else(|| "--wait-network-secs 后面需要一个秒数".to_owned())?;
            let secs = val
                .parse::<u64>()
                .map_err(|_| "--wait-network-secs 需要一个非负整数".to_owned())?;
            out.wait_network_secs = Some(secs);
        } else {
            return Err(format!("未知参数: {arg}（使用 --help 查看用法）"));
        }
    }
    Ok(out)
}

fn attach_parent_console_if_cli(args: &CliArgs) {
    if args.help || args.version || args.diagnose || args.index_once || args.verify_query.is_some() {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn out_line(s: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{s}");
    let _ = out.flush();
}

fn print_help() {
    out_line(&format!(
        "O-SEARCH {VERSION} — 基于 Arke 内核的跨设备便携式全盘文件启动器\n\
         \n\
         用法: o-search.exe [选项]\n\
         \n\
           (无选项)               启动并在鼠标所在屏幕显示搜索框（已运行时唤醒）\n\
           --hidden               启动时隐藏到后台；双击 Ctrl 呼出\n\
           --data-dir PATH        指定便携数据目录（默认: exe 同级 data，只读时自动回退 LOCALAPPDATA）\n\
           --rebuild              清理当前设备索引缓存并重建（保留 config.json）\n\
           --diagnose             输出设备 ID、磁盘探测、有效索引根/排除项与缓存状态后退出\n\
           --index-once           无界面执行完整索引构建、落盘并打印统计后退出\n\
           --verify-query QUERY   无界面加载/构建索引并输出前 10 条匹配结果\n\
           --wait-network-secs N  无界面等待网络盘扫描秒数（默认: --index-once 为 15）\n\
           --help                 显示此帮助\n\
           --version              显示版本\n\
         \n\
         快捷键:\n\
           双击 Ctrl              呼出 / 收起搜索框\n\
           Esc                    任意位置隐藏搜索框\n\
           Ctrl+Alt+Q             退出\n\
           Enter / 左键单击       打开选中项\n\
           Ctrl+Enter             在资源管理器中定位\n\
           F5                     重建索引"
    ));
}

fn show_error_dialog(msg: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let title: Vec<u16> = "O-SEARCH 无法继续\0".encode_utf16().collect();
    let body: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = MessageBoxW(None, PCWSTR(body.as_ptr()), PCWSTR(title.as_ptr()), MB_OK | MB_ICONERROR);
    }
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            unsafe {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
            out_line(&format!("错误: {e}"));
            std::process::exit(2);
        }
    };
    attach_parent_console_if_cli(&args);

    if args.version {
        out_line(&format!("O-SEARCH {VERSION}"));
        return;
    }
    if args.help {
        print_help();
        return;
    }

    let is_cli_mode = args.diagnose || args.index_once || args.verify_query.is_some();

    let paths = match resolve_data_dir(args.data_dir.clone()) {
        Ok(p) => p,
        Err(e) => {
            if is_cli_mode {
                out_line(&format!("错误: {e}"));
            } else {
                show_error_dialog(&e);
            }
            std::process::exit(1);
        }
    };

    logger::init(&paths.log_path);
    log::info!(
        "starting o-search {VERSION} device={} base_dir={} fallback={}",
        paths.device_id,
        paths.base_dir.display(),
        paths.fallback_used
    );

    let (cfg, migration_note) = Config::load_or_migrate(&paths);
    if let Some(note) = &migration_note {
        if is_cli_mode {
            out_line(&format!("[INFO] {note}"));
        }
    }

    if args.rebuild {
        match clear_all_device_caches(&paths.device_dir) {
            Ok(n) => {
                log::info!("cleared {n} device index cache files (--rebuild)");
                if is_cli_mode {
                    out_line(&format!("[INFO] 已清理当前设备缓存文件 {n} 个"));
                }
            }
            Err(e) => {
                log::warn!("failed to clear device caches: {e}");
            }
        }
    }

    // CLI: --diagnose
    if args.diagnose {
        let plan = compute_plan(&cfg, &paths);
        out_line(&format!("=== O-SEARCH {VERSION} 诊断报告 ==="));
        out_line(&format!("设备 ID       : {}", paths.device_id));
        out_line(&format!("数据根目录    : {}", paths.base_dir.display()));
        out_line(&format!("设备隔离目录  : {}", paths.device_dir.display()));
        out_line(&format!(
            "只读回退      : {}{}",
            paths.fallback_used,
            paths
                .fallback_reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        ));
        out_line(&format!(
            "配置          : schema v{} · mode={:?} · incremental={} · threads={} · skip_build_dirs={} · exclude_windows={} · exclude_appdata={} · include_local_programs={} · include_network_drives={} (max={}, refresh={}h, threads={})",
            cfg.schema_version,
            cfg.index_mode,
            cfg.incremental,
            cfg.effective_threads(),
            cfg.skip_build_dirs,
            cfg.exclude_windows,
            cfg.exclude_appdata,
            cfg.include_local_programs,
            cfg.include_network_drives,
            cfg.network_max_items_per_drive,
            cfg.network_refresh_after_hours,
            cfg.network_threads
        ));
        out_line("\n--- 逻辑磁盘探测 ---");
        for d in &plan.drives {
            let serial = d
                .volume_serial
                .map(|s| format!("{s:08X}"))
                .unwrap_or_else(|| "-".to_owned());
            let media = match d.is_ssd {
                Some(true) => "SSD",
                Some(false) => "HDD",
                None if d.is_network => "NET",
                None => "-",
            };
            let status = if d.included && d.is_network {
                format!(
                    "纳入索引 (网络盘 · unc={})",
                    d.unc_target.as_deref().unwrap_or("-")
                )
            } else if d.included {
                "纳入索引".to_owned()
            } else {
                format!("跳过 ({})", d.skip_reason.as_deref().unwrap_or("n/a"))
            };
            out_line(&format!(
                "  {:<4} {:<9} {:<6} {:<4} serial={:<8} label={:?} -> {}",
                d.root.display(),
                d.kind.as_str(),
                if d.fs_name.is_empty() { "-" } else { &d.fs_name },
                media,
                serial,
                d.volume_label,
                status
            ));
        }
        out_line("\n--- 有效主索引根 (本地) ---");
        for r in &plan.roots {
            out_line(&format!("  {}", r.display()));
        }
        out_line("\n--- 有效网络盘索引根 (独立异步层) ---");
        if plan.network_roots.is_empty() {
            out_line("  (无)");
        } else {
            for (r, u) in &plan.network_roots {
                out_line(&format!("  {}  ->  {}", r.display(), u.as_deref().unwrap_or("-")));
            }
        }
        out_line("\n--- 有效应用/快捷方式索引根 ---");
        for r in &plan.apps_roots {
            out_line(&format!("  {}", r.display()));
        }
        out_line("\n--- 有效排除项 ---");
        for e in &plan.exclusions {
            out_line(&format!("  {}", e.display()));
        }
        out_line("\n--- 缓存文件 ---");
        if let Ok(entries) = std::fs::read_dir(&paths.device_dir) {
            for e in entries.flatten() {
                let sz = e.metadata().map(|m| m.len()).unwrap_or(0);
                out_line(&format!("  {:<30} {:>12} bytes", e.file_name().to_string_lossy(), sz));
            }
        }
        if !args.index_once && args.verify_query.is_none() {
            return;
        }
    }

    // CLI: --index-once and/or --verify-query
    if args.index_once || args.verify_query.is_some() {
        let t0 = Instant::now();
        let has_uncached_net = cfg.include_network_drives && {
            let plan = compute_plan(&cfg, &paths);
            plan.network_roots.iter().any(|(r, u)| {
                let c = paths
                    .device_dir
                    .join(crate::device::net_cache_filename(r, u.as_deref()));
                !c.exists()
            })
        };
        let net_wait_secs = args.wait_network_secs.unwrap_or_else(|| {
            if args.index_once {
                15
            } else if has_uncached_net {
                8
            } else {
                0
            }
        });
        let engine = SearchEngine::start(paths, cfg, || {});
        let mut last_log = Instant::now();
        let ok = engine.wait_until_ready(
            Duration::from_secs(180),
            Duration::from_secs(net_wait_secs),
            |snap| {
                if last_log.elapsed() >= Duration::from_secs(2) {
                    last_log = Instant::now();
                    if let Some(s) = snap.local_scanning {
                        out_line(&format!("  [local] scanned={s} items..."));
                    } else if let Some(ns) = snap.net_scanning {
                        out_line(&format!("  [network] scanned={ns} items across {} shares...", snap.net_statuses.len()));
                    }
                }
            },
        );
        let snap = engine.status_snapshot();
        let dt = t0.elapsed().as_secs_f64();
        out_line(&format!(
            "\n索引完成: ok={ok} 耗时={dt:.2}s 总计={} 项 (local_drives={}, apps={}, net_drives={})",
            snap.total_count.unwrap_or(0),
            snap.drive_status.count.unwrap_or(0),
            snap.apps_status.count.unwrap_or(0),
            snap.net_statuses.iter().filter_map(|n| n.count).sum::<usize>()
        ));
        for rs in &snap.root_statuses {
            out_line(&format!(
                "  local={} items={} changed={}",
                rs.root.display(),
                rs.items.map(|n| n.to_string()).unwrap_or_else(|| "?".to_owned()),
                app::fmt_age_optional(rs.changed_at)
            ));
        }
        for ns in &snap.net_statuses {
            out_line(&format!(
                "  net={} unc={} online={} probing={} count={} scanning={}",
                ns.root.display(),
                ns.unc.as_deref().unwrap_or("-"),
                ns.online,
                ns.probing,
                ns.count.map(|n| n.to_string()).unwrap_or_else(|| "-".to_owned()),
                ns.scanning.map(|n| n.to_string()).unwrap_or_else(|| "-".to_owned())
            ));
        }

        if let Some(q) = &args.verify_query {
            out_line(&format!("\n--- 查询: {q:?} ---"));
            let cancel = AtomicBool::new(false);
            let tq = Instant::now();
            let hits = engine.search(q, &cancel).unwrap_or_default();
            out_line(&format!("  匹配 {} 条 (耗时 {:.2} ms)", hits.len(), tq.elapsed().as_secs_f64() * 1000.0));
            for (i, h) in hits.iter().take(10).enumerate() {
                let tag = if h.is_app_shortcut {
                    "[APP]"
                } else if h.is_dir {
                    "[DIR]"
                } else {
                    "[FILE]"
                };
                out_line(&format!(
                    "  {:2}. {:<6} score={:<5} {}",
                    i + 1,
                    tag,
                    h.score,
                    h.path.display()
                ));
            }
        }

        engine.shutdown();
        // Give Arke background writer threads a moment to flush saved index file
        std::thread::sleep(Duration::from_millis(600));
        return;
    }

    // GUI mode: enforce single instance per user session
    let mutex_name: Vec<u16> = MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    let hmutex = unsafe { CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())) };
    let already_running = unsafe { GetLastError() == ERROR_ALREADY_EXISTS };
    if already_running {
        if !args.hidden {
            let msg_id = hotkey::wake_message_id();
            if msg_id != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND_BROADCAST), msg_id, WPARAM(0), LPARAM(0));
                }
            }
        }
        if let Ok(h) = hmutex {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        return;
    }

    let start_hidden = args.hidden || !cfg.show_on_start;
    let engine = SearchEngine::start(paths, cfg, || {});

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("O-SEARCH")
            .with_inner_size([WINDOW_WIDTH, WINDOW_HEIGHT])
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_transparent(false)
            .with_visible(!start_hidden),
        centered: false,
        ..Default::default()
    };

    let res = eframe::run_native(
        "O-SEARCH",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(OSearchApp::new(
                cc,
                Arc::clone(&engine),
                start_hidden,
                migration_note,
            )))
        }),
    );

    if let Err(e) = res {
        log::error!("eframe startup failed: {e}");
        show_error_dialog(&format!("图形界面启动失败: {e}"));
    }

    if let Ok(h) = hmutex {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
}
