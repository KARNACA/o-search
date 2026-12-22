use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use egui::{
    Align, Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Key,
    Layout, Margin, RichText, ScrollArea, Stroke, TextEdit, TextFormat, TextureHandle,
    TextureOptions, ViewportCommand, text::LayoutJob,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, HWND_TOPMOST,
    IsWindow, SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowPos, ShowWindow,
};
use windows::core::PCWSTR;

use crate::engine::{SearchEngine, SearchHit, StatusSnapshot};
use crate::hotkey::{self, HotkeyEvent};
use crate::icons::IconLoader;

// Exact v0.1.2 window dimensions
pub const WINDOW_WIDTH: f32 = 780.0;
pub const WINDOW_HEIGHT: f32 = 576.0;
const ROW_HEIGHT: f32 = 56.0;
const FOOTER_HEIGHT: f32 = 26.0;
const HEADER_HEIGHT: f32 = 24.0;

// Exact v0.1.2 Obsidian-Emerald + Warm Gold design tokens
const BG_CANVAS: Color32 = Color32::from_rgb(8, 13, 11); // #080D0B
const BG_POPUP: Color32 = Color32::from_rgb(14, 23, 19); // #0E1713 elevated obsidian surface for hover card & menu
const BORDER_SUBTLE: Color32 = Color32::from_rgb(39, 59, 49); // #273B31
const TEXT_TOOLTIP_LABEL: Color32 = Color32::from_rgb(200, 213, 204); // #C8D5CC high-contrast label inside popup card
const SELECTION_BG: Color32 = Color32::from_rgb(31, 76, 57); // #1F4C39
const TEXT_PRIMARY: Color32 = Color32::from_rgb(231, 236, 228); // #E7ECE4
const TEXT_SECONDARY: Color32 = Color32::from_rgb(162, 178, 167); // #A2B2A7
const TEXT_MUTED: Color32 = Color32::from_rgb(113, 135, 122); // #71877A
const TEXT_LATENCY: Color32 = Color32::from_rgb(123, 165, 140); // #7BA58C
const HL_UNSEL: Color32 = Color32::from_rgb(177, 225, 196); // #B1E1C4
const ROW_SEL_BG: Color32 = Color32::from_rgb(202, 211, 201); // #CAD3C9
const ROW_SEL_TEXT: Color32 = Color32::from_rgb(8, 19, 14); // #08130E
const ROW_SEL_HL: Color32 = Color32::from_rgb(13, 94, 63); // #0D5E3F
const ROW_SEL_SUB: Color32 = Color32::from_rgb(69, 92, 79); // #455C4F
const ROW_HOVER_BG: Color32 = Color32::from_rgb(16, 27, 22); // subtle emerald wash
const DOT_READY: Color32 = Color32::from_rgb(105, 189, 147); // #69BD93
const ACCENT_GOLD: Color32 = Color32::from_rgb(214, 178, 115); // #D6B273

const INSTRUMENT_SANS_TTF: &[u8] = include_bytes!("../assets/InstrumentSans.ttf");

enum UiCommand {
    Toggle,
    Hide,
    Quit,
}

struct SearchReq {
    seq: u64,
    query: String,
    cancel: Arc<AtomicBool>,
}

struct SearchResp {
    seq: u64,
    hits: Vec<SearchHit>,
    elapsed_ms: f32,
}

pub struct OSearchApp {
    engine: Arc<SearchEngine>,
    hwnd: Option<isize>,
    prev_foreground: Option<isize>,
    cmd_rx: Receiver<UiCommand>,
    search_tx: Sender<SearchReq>,
    search_rx: Receiver<SearchResp>,
    icons: Option<IconLoader>,
    textures: HashMap<String, TextureHandle>,
    query: String,
    last_submitted_query: String,
    seq: u64,
    active_cancel: Arc<AtomicBool>,
    searching: bool,
    last_search_ms: Option<f32>,
    results: Vec<SearchHit>,
    selected: usize,
    scroll_to_selected: bool,
    visible: bool,
    focus_input: bool,
    select_all_on_focus: bool,
    status: StatusSnapshot,
    last_status_poll: Instant,
}

impl OSearchApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        engine: Arc<SearchEngine>,
        start_hidden: bool,
        _startup_note: Option<String>,
    ) -> Self {
        install_fonts(&cc.egui_ctx);
        apply_visuals(&cc.egui_ctx);

        // Capture native Win32 HWND so wake thread and show/hide can control visibility & focus directly
        let hwnd = cc.window_handle().ok().and_then(|wh| match wh.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        });
        if let Some(h) = hwnd {
            hotkey::set_app_hwnd(h);
        }
        hotkey::set_window_visible(!start_hidden);

        let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();

        // Exact v0.1.2 dual-thread global hotkey hook (double-tap Ctrl + anywhere-Esc + Ctrl+Alt+Q)
        let ctx_hk = cc.egui_ctx.clone();
        let tx_hk = cmd_tx;
        if let Err(e) = hotkey::start(engine.config().tap_interval_ms, move |ev| {
            let cmd = match ev {
                HotkeyEvent::Toggle => UiCommand::Toggle,
                HotkeyEvent::Hide => UiCommand::Hide,
                HotkeyEvent::Quit => UiCommand::Quit,
            };
            let _ = tx_hk.send(cmd);
            ctx_hk.request_repaint();
        }) {
            log::error!("hotkey start error: {e}");
        }

        // Background search worker
        let (search_tx, worker_rx) = mpsc::channel::<SearchReq>();
        let (resp_tx, search_rx) = mpsc::channel::<SearchResp>();
        let eng_worker = Arc::clone(&engine);
        let ctx_worker = cc.egui_ctx.clone();
        let _ = std::thread::Builder::new()
            .name("o-search-worker".to_owned())
            .spawn(move || {
                while let Ok(mut req) = worker_rx.recv() {
                    while let Ok(newer) = worker_rx.try_recv() {
                        req.cancel.store(true, Ordering::Relaxed);
                        req = newer;
                    }
                    if req.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    let t0 = Instant::now();
                    if let Some(hits) = eng_worker.search(&req.query, &req.cancel) {
                        let elapsed_ms = t0.elapsed().as_secs_f32() * 1000.0;
                        let _ = resp_tx.send(SearchResp {
                            seq: req.seq,
                            hits,
                            elapsed_ms,
                        });
                        ctx_worker.request_repaint();
                    }
                }
            });

        // Background native icon loader
        let ctx_ic = cc.egui_ctx.clone();
        let icons = IconLoader::new(move || ctx_ic.request_repaint());

        let status = engine.status_snapshot();
        let prev_foreground = if start_hidden {
            None
        } else {
            capture_other_foreground()
        };

        if start_hidden {
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::Visible(false));
            if let Some(h) = hwnd {
                unsafe {
                    let _ = ShowWindow(HWND(h as *mut _), SW_HIDE);
                }
            }
        } else {
            position_on_cursor_monitor(&cc.egui_ctx, WINDOW_WIDTH, WINDOW_HEIGHT);
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::Visible(true));
            cc.egui_ctx.send_viewport_cmd(ViewportCommand::Focus);
            if let Some(h) = hwnd {
                force_foreground_hwnd(h);
            }
        }

        let mut app = Self {
            engine,
            hwnd,
            prev_foreground,
            cmd_rx,
            search_tx,
            search_rx,
            icons,
            textures: HashMap::new(),
            query: String::new(),
            last_submitted_query: "\0".to_owned(),
            seq: 0,
            active_cancel: Arc::new(AtomicBool::new(false)),
            searching: false,
            last_search_ms: None,
            results: Vec::new(),
            selected: 0,
            scroll_to_selected: false,
            visible: !start_hidden,
            focus_input: !start_hidden,
            select_all_on_focus: false,
            status,
            last_status_poll: Instant::now(),
        };
        app.submit_search();
        app
    }

    fn show(&mut self, ctx: &egui::Context) {
        self.prev_foreground = capture_other_foreground();
        self.visible = true;
        hotkey::set_window_visible(true);
        position_on_cursor_monitor(ctx, WINDOW_WIDTH, WINDOW_HEIGHT);
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        if let Some(h) = self.hwnd {
            force_foreground_hwnd(h);
        }
        self.focus_input = true;
        self.select_all_on_focus = !self.query.is_empty();
        if self.query.trim().is_empty() {
            self.submit_search();
        }
    }

    fn hide(&mut self, ctx: &egui::Context) {
        self.visible = false;
        hotkey::set_window_visible(false);
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        if let Some(h) = self.hwnd {
            unsafe {
                let _ = ShowWindow(HWND(h as *mut _), SW_HIDE);
            }
        }
        if let Some(prev) = self.prev_foreground.take() {
            let phwnd = HWND(prev as *mut _);
            unsafe {
                if IsWindow(Some(phwnd)).as_bool() {
                    let _ = SetForegroundWindow(phwnd);
                }
            }
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        hotkey::set_window_visible(false);
        self.engine.shutdown();
        hotkey::stop();
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn submit_search(&mut self) {
        self.active_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.active_cancel = Arc::clone(&cancel);
        self.seq += 1;
        self.last_submitted_query = self.query.clone();
        self.searching = true;
        let _ = self.search_tx.send(SearchReq {
            seq: self.seq,
            query: self.query.clone(),
            cancel,
        });
    }

    fn open_hit(&mut self, ctx: &egui::Context, hit: &SearchHit) {
        self.engine.record_open(&hit.path, hit.is_dir);
        if shell_open(&hit.path).is_ok() {
            self.prev_foreground = None;
            self.hide(ctx);
        }
    }

    fn reveal_hit(&mut self, ctx: &egui::Context, hit: &SearchHit) {
        self.engine.record_open(&hit.path, hit.is_dir);
        if shell_reveal(&hit.path).is_ok() {
            self.prev_foreground = None;
            self.hide(ctx);
        }
    }
}

impl eframe::App for OSearchApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Drain global hotkey commands
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                UiCommand::Toggle => {
                    if self.visible {
                        self.hide(ctx);
                    } else {
                        self.show(ctx);
                    }
                }
                UiCommand::Hide => {
                    if self.visible {
                        self.hide(ctx);
                    }
                }
                UiCommand::Quit => {
                    self.quit(ctx);
                    return;
                }
            }
        }

        // 2. Drain search responses
        while let Ok(resp) = self.search_rx.try_recv() {
            if resp.seq == self.seq {
                self.results = resp.hits;
                self.last_search_ms = if self.query.trim().is_empty() {
                    None
                } else {
                    Some(resp.elapsed_ms)
                };
                self.selected = 0;
                self.searching = false;
                self.scroll_to_selected = true;
            }
        }

        // 3. Drain decoded native icons
        if let Some(loader) = &self.icons {
            for icon in loader.drain_ready() {
                let img = ColorImage::from_rgba_unmultiplied(
                    [icon.width as usize, icon.height as usize],
                    &icon.rgba,
                );
                let tex = ctx.load_texture(&icon.key, img, TextureOptions::LINEAR);
                self.textures.insert(icon.key, tex);
            }
        }

        // 4. Refresh index status
        let busy = self.status.local_scanning.is_some()
            || self.status.net_scanning.is_some()
            || self.status.net_statuses.iter().any(|n| n.probing);
        let poll_interval = if busy {
            Duration::from_millis(350)
        } else {
            Duration::from_millis(1200)
        };
        if self.last_status_poll.elapsed() >= poll_interval {
            let prev_count = self.status.total_count;
            let prev_local_scan = self.status.local_scanning;
            let prev_net_scan = self.status.net_scanning;
            self.status = self.engine.status_snapshot();
            self.last_status_poll = Instant::now();
            if !self.query.trim().is_empty()
                && ((prev_local_scan.is_some() && self.status.local_scanning.is_none())
                    || (prev_net_scan.is_some() && self.status.net_scanning.is_none())
                    || (self.results.is_empty() && prev_count != self.status.total_count))
            {
                self.submit_search();
            }
        }

        // When hidden, keep loop ultra-quiet
        if !self.visible {
            ctx.request_repaint_after(Duration::from_millis(400));
            return;
        }

        // 5. Fallback keyboard handling when window has focus
        let mut trigger_open = false;
        let mut trigger_reveal = false;
        let mut trigger_hide = false;
        ctx.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, Key::Escape) {
                trigger_hide = true;
            }
            if i.consume_key(egui::Modifiers::NONE, Key::F5) {
                self.engine.rebuild();
            }
            if !self.results.is_empty() {
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowDown) {
                    self.selected = (self.selected + 1) % self.results.len();
                    self.scroll_to_selected = true;
                }
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowUp) {
                    self.selected = if self.selected == 0 {
                        self.results.len() - 1
                    } else {
                        self.selected - 1
                    };
                    self.scroll_to_selected = true;
                }
                if i.consume_key(egui::Modifiers::NONE, Key::PageDown) {
                    self.selected = (self.selected + 8).min(self.results.len() - 1);
                    self.scroll_to_selected = true;
                }
                if i.consume_key(egui::Modifiers::NONE, Key::PageUp) {
                    self.selected = self.selected.saturating_sub(8);
                    self.scroll_to_selected = true;
                }
                if i.consume_key(egui::Modifiers::CTRL, Key::Enter) {
                    trigger_reveal = true;
                } else if i.consume_key(egui::Modifiers::NONE, Key::Enter) {
                    trigger_open = true;
                }
            }
        });

        if trigger_hide {
            self.hide(ctx);
            return;
        }
        if trigger_open {
            if let Some(hit) = self.results.get(self.selected).cloned() {
                self.open_hit(ctx, &hit);
                return;
            }
        } else if trigger_reveal {
            if let Some(hit) = self.results.get(self.selected).cloned() {
                self.reveal_hit(ctx, &hit);
                return;
            }
        }

        // 6. Exact v0.1.2 Obsidian-Emerald minimalist layout
        let frame = egui::Frame::new()
            .fill(BG_CANVAS)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .inner_margin(Margin {
                left: 18,
                right: 18,
                top: 14,
                bottom: 10,
            });

        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            // --- Top Header Row (24px): O-SEARCH on left, 收起 / 退出 on right ---
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), HEADER_HEIGHT),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let title_resp = ui.label(
                            RichText::new("O-SEARCH")
                                .font(FontId::proportional(12.5))
                                .color(TEXT_PRIMARY),
                        );
                        // Editorial hairline under/beside title
                        let rule_rect = egui::Rect::from_min_size(
                            egui::pos2(title_resp.rect.left(), title_resp.rect.bottom() + 1.0),
                            egui::vec2(title_resp.rect.width(), 1.0),
                        );
                        ui.painter().rect_filled(rule_rect, 0.0, TEXT_PRIMARY);
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if minimal_btn(ui, "退出")
                            .on_hover_text("退出 O-SEARCH（Ctrl+Alt+Q）")
                            .clicked()
                        {
                            self.quit(ctx);
                        }
                        if minimal_btn(ui, "收起").on_hover_text("收起（Esc）").clicked() {
                            self.hide(ctx);
                        }
                    });
                },
            );

            ui.add_space(10.0);

            // --- Search Input (frameless 18px with warm gold cursor & focus rule) ---
            let input_out = TextEdit::singleline(&mut self.query)
                .id(egui::Id::new("o_search_input"))
                .frame(false)
                .desired_width(f32::INFINITY)
                .font(FontId::proportional(18.0))
                .text_color(TEXT_PRIMARY)
                .hint_text(
                    RichText::new("搜索文件、文件夹或应用…")
                        .color(TEXT_MUTED)
                        .size(18.0),
                )
                .margin(Margin::symmetric(0, 6))
                .show(ui);

            let input_resp = input_out.response;
            let input_focused = input_resp.has_focus();

            if self.focus_input {
                input_resp.request_focus();
                self.focus_input = false;
                if self.select_all_on_focus {
                    let mut state = input_out.state;
                    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                        egui::text::CCursor::new(0),
                        egui::text::CCursor::new(self.query.chars().count()),
                    )));
                    state.store(ctx, input_resp.id);
                    self.select_all_on_focus = false;
                }
            }

            // Hairline rule below search input: warm gold when focused, subtle forest otherwise
            let rule_y = input_resp.rect.bottom() + 4.0;
            let rule_rect = egui::Rect::from_min_max(
                egui::pos2(input_resp.rect.left(), rule_y),
                egui::pos2(input_resp.rect.right(), rule_y + 1.0),
            );
            ui.painter().rect_filled(
                rule_rect,
                0.0,
                if input_focused {
                    ACCENT_GOLD
                } else {
                    BORDER_SUBTLE
                },
            );

            ui.add_space(10.0);

            if self.query != self.last_submitted_query {
                self.submit_search();
            }

            // --- Results Area ---
            let list_h = (ui.available_height() - FOOTER_HEIGHT - 8.0).max(140.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), list_h),
                Layout::top_down(Align::Min),
                |ui| {
                    self.render_results(ui, ctx);
                },
            );

            ui.add_space(4.0);

            // --- Bottom Hairline & Ultra-Thin Status Bar (26px) ---
            let (sep_rect, _) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
            ui.painter().rect_filled(sep_rect, 0.0, BORDER_SUBTLE);
            ui.add_space(3.0);
            self.render_footer(ui);
        });

        if busy {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        hotkey::set_window_visible(false);
        self.engine.shutdown();
        hotkey::stop();
    }
}

impl OSearchApp {
    fn render_results(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.results.is_empty() {
            let rect = ui.available_rect_before_wrap();
            let center_x = rect.center().x;
            let top_y = rect.top() + 64.0;
            if self.status.local_scanning.is_some() && self.status.total_count.is_none() {
                ui.painter().text(
                    egui::pos2(center_x, top_y),
                    egui::Align2::CENTER_CENTER,
                    "索引正在建立，结果会陆续出现…",
                    FontId::proportional(16.0),
                    TEXT_SECONDARY,
                );
            } else if self.searching {
                ui.painter().text(
                    egui::pos2(center_x, top_y),
                    egui::Align2::CENTER_CENTER,
                    "正在搜索…",
                    FontId::proportional(16.0),
                    TEXT_SECONDARY,
                );
            } else if !self.query.trim().is_empty() {
                ui.painter().text(
                    egui::pos2(center_x, top_y),
                    egui::Align2::CENTER_CENTER,
                    "没有匹配项",
                    FontId::proportional(16.0),
                    TEXT_PRIMARY,
                );
                ui.painter().text(
                    egui::pos2(center_x, top_y + 27.0),
                    egui::Align2::CENTER_CENTER,
                    "试试更短的关键词",
                    FontId::proportional(11.5),
                    TEXT_MUTED,
                );
            }
            return;
        }

        let mut clicked_open: Option<SearchHit> = None;
        let mut clicked_reveal: Option<SearchHit> = None;
        let mut copy_text: Option<String> = None;

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (idx, hit) in self.results.iter().enumerate() {
                    let is_sel = idx == self.selected;
                    let key = IconLoader::cache_key(&hit.path, hit.is_dir);
                    if let Some(loader) = &mut self.icons {
                        if !self.textures.contains_key(&key) {
                            loader.request(key.clone(), &hit.path);
                        }
                    }

                    let row_w = ui.available_width();
                    let (row_rect, resp) =
                        ui.allocate_exact_size(egui::vec2(row_w, ROW_HEIGHT), egui::Sense::click());

                    if is_sel {
                        ui.painter()
                            .rect_filled(row_rect, CornerRadius::same(6), ROW_SEL_BG);
                    } else if resp.hovered() {
                        ui.painter()
                            .rect_filled(row_rect, CornerRadius::same(6), ROW_HOVER_BG);
                    }

                    // Icon centered in 40px left slot
                    let icon_rect = egui::Rect::from_center_size(
                        egui::pos2(row_rect.left() + 20.0, row_rect.center().y),
                        egui::vec2(20.0, 20.0),
                    );
                    if let Some(tex) = self.textures.get(&key) {
                        ui.painter().image(
                            tex.id(),
                            icon_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        let glyph = if hit.is_dir { "■" } else { "·" };
                        ui.painter().text(
                            icon_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            glyph,
                            FontId::proportional(13.0),
                            if is_sel { ROW_SEL_SUB } else { TEXT_MUTED },
                        );
                    }

                    // Right-aligned size/type label (10.7px)
                    let meta_str = format_meta(hit);
                    let meta_color = if is_sel { ROW_SEL_SUB } else { TEXT_SECONDARY };
                    let meta_pos = egui::pos2(row_rect.right() - 12.0, row_rect.top() + 20.0);
                    ui.painter().text(
                        meta_pos,
                        egui::Align2::RIGHT_CENTER,
                        &meta_str,
                        FontId::proportional(10.7),
                        meta_color,
                    );

                    // Primary filename (17px) with exact emerald/mint match highlights
                    let name_color = if is_sel { ROW_SEL_TEXT } else { TEXT_PRIMARY };
                    let hl_color = if is_sel { ROW_SEL_HL } else { HL_UNSEL };
                    let job = build_highlight_job(&hit.name, &hit.highlights, name_color, hl_color);
                    let galley = ui.fonts(|f| f.layout_job(job));
                    ui.painter().galley(
                        egui::pos2(row_rect.left() + 42.0, row_rect.top() + 9.0),
                        galley,
                        name_color,
                    );

                    // Dimmed parent path at y+33 (11px)
                    let sub_color = if is_sel { ROW_SEL_SUB } else { TEXT_MUTED };
                    let parent_disp = truncate_middle(&hit.parent, 90);
                    ui.painter().text(
                        egui::pos2(row_rect.left() + 42.0, row_rect.top() + 39.0),
                        egui::Align2::LEFT_CENTER,
                        parent_disp,
                        FontId::proportional(11.0),
                        sub_color,
                    );

                    if is_sel && self.scroll_to_selected {
                        resp.scroll_to_me(Some(Align::Center));
                        self.scroll_to_selected = false;
                    }

                    if resp.clicked() {
                        self.selected = idx;
                        if ui.input(|i| i.modifiers.ctrl) {
                            clicked_reveal = Some(hit.clone());
                        } else {
                            clicked_open = Some(hit.clone());
                        }
                    }

                    // Exact v0.1.2 4-item right-click menu
                    resp.context_menu(|ui| {
                        if ui.button("打开").clicked() {
                            clicked_open = Some(hit.clone());
                            ui.close_menu();
                        }
                        if ui.button("在资源管理器中显示").clicked() {
                            clicked_reveal = Some(hit.clone());
                            ui.close_menu();
                        }
                        if ui.button("复制路径").clicked() {
                            copy_text = Some(hit.path.to_string_lossy().into_owned());
                            ui.close_menu();
                        }
                        if ui.button("复制文件名").clicked() {
                            copy_text = Some(hit.name.clone());
                            ui.close_menu();
                        }
                    });
                }
            });

        if let Some(h) = clicked_open {
            self.open_hit(ctx, &h);
        } else if let Some(h) = clicked_reveal {
            self.reveal_hit(ctx, &h);
        }
        if let Some(txt) = copy_text {
            ctx.copy_text(txt);
        }
    }

    fn render_footer(&self, ui: &mut egui::Ui) {
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), FOOTER_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let total = self.status.total_count;
                let any_scan = self.status.scanning;

                let (dot_color, text) = match (total, any_scan) {
                    (Some(n), Some(sc)) => (
                        ACCENT_GOLD,
                        format!("正在更新 · {} 项 · 已扫描 {} 项", fmt_num(n), fmt_num(sc)),
                    ),
                    (None, Some(sc)) => (
                        ACCENT_GOLD,
                        format!("正在建立索引 · 已扫描 {} 项", fmt_num(sc)),
                    ),
                    (Some(n), None) => (DOT_READY, format!("{} 项", fmt_num(n))),
                    (None, None) => (TEXT_MUTED, "正在准备索引…".to_owned()),
                };

                let (dot_rect, _) =
                    ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter()
                    .circle_filled(dot_rect.center(), 3.0, dot_color);

                ui.label(
                    RichText::new(text)
                        .font(FontId::proportional(11.5))
                        .color(TEXT_SECONDARY),
                );

                if let Some(ms) = self.last_search_ms {
                    ui.label(
                        RichText::new(format!("·  {ms:.1} ms"))
                            .font(FontId::proportional(11.5))
                            .color(TEXT_LATENCY),
                    );
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let avail = ui.available_width();
                    let hint_text = if avail >= 360.0 {
                        Some("ext:pdf · size:>10mb · dm:7d · type:image · folder: · dir\\name · !排除")
                    } else if avail >= 170.0 {
                        Some("ext:pdf · size:>10mb · dm:7d · 语法")
                    } else {
                        None
                    };
                    if let Some(text) = hint_text {
                        let resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(text)
                                        .font(FontId::proportional(10.8))
                                        .color(TEXT_MUTED),
                                )
                                .sense(egui::Sense::hover()),
                            )
                            .on_hover_cursor(egui::CursorIcon::Help);
                        resp.on_hover_ui(render_syntax_tooltip);
                    }
                });
            },
        );
    }
}

fn render_syntax_tooltip(ui: &mut egui::Ui) {
    ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
        egui::Frame::new()
            .inner_margin(Margin::symmetric(6, 4))
            .show(ui, |ui| {
                ui.set_max_width(470.0);
                ui.spacing_mut().item_spacing = egui::vec2(10.0, 5.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("高级搜索语法")
                            .font(FontId::proportional(12.0))
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new("空格自由组合 · 纯条件按最新排序")
                            .font(FontId::proportional(10.5))
                            .color(TEXT_SECONDARY),
                    );
                });

                let (rule_rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width().max(380.0), 1.0),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(rule_rect, 0.0, BORDER_SUBTLE);
                ui.add_space(4.0);

                let rows: [(&str, &str, &str); 9] = [
                    ("后缀格式", "ext:pdf   ext:pdf;docx   *.dwg", ""),
                    (
                        "文件大类",
                        "type:image   type:doc;video",
                        "（folder/doc/image/audio/video/archive/code/app）",
                    ),
                    ("对象类型", "file:   folder:", "（仅文件 / 仅文件夹）"),
                    (
                        "文件大小",
                        "size:>10mb   size:1mb..50mb   size:large",
                        "（empty..gigantic）",
                    ),
                    (
                        "修改日期",
                        "dm:today   dm:7d   dm:24h   dm:2w   dm:2026-01..2026-03",
                        "",
                    ),
                    ("路径联动", r"docs\report", "（\\ 前匹配目录，后匹配文件名）"),
                    ("通配符", "report*   a*b   ??.txt", ""),
                    ("精确/排除", "'精确   ^开头   结尾$   !排除   \"含空格\"", ""),
                    ("拼音直搜", "", "直接输入拼音或首字母匹配中文文件名"),
                ];

                egui::Grid::new("o_search_syntax_help")
                    .num_columns(2)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        for (label, code, note) in rows {
                            ui.label(
                                RichText::new(label)
                                    .font(FontId::proportional(11.0))
                                    .color(TEXT_TOOLTIP_LABEL),
                            );
                            let mut job = LayoutJob::default();
                            if !code.is_empty() {
                                job.append(
                                    code,
                                    0.0,
                                    TextFormat {
                                        font_id: FontId::proportional(11.0),
                                        color: HL_UNSEL,
                                        ..Default::default()
                                    },
                                );
                            }
                            if !note.is_empty() {
                                if !code.is_empty() {
                                    job.append(
                                        "  ",
                                        0.0,
                                        TextFormat {
                                            font_id: FontId::proportional(10.5),
                                            color: TEXT_SECONDARY,
                                            ..Default::default()
                                        },
                                    );
                                }
                                job.append(
                                    note,
                                    0.0,
                                    TextFormat {
                                        font_id: FontId::proportional(10.5),
                                        color: TEXT_SECONDARY,
                                        ..Default::default()
                                    },
                                );
                            }
                            ui.label(job);
                            ui.end_row();
                        }
                    });
            });
    });
}

fn minimal_btn(ui: &mut egui::Ui, label: &str) -> egui::Response {
    let text = RichText::new(label)
        .font(FontId::proportional(11.5))
        .color(TEXT_SECONDARY);
    ui.add(egui::Button::new(text).frame(false))
}

fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn format_meta(hit: &SearchHit) -> String {
    if hit.is_app_shortcut {
        return "应用".to_owned();
    }
    if hit.is_dir {
        return "文件夹".to_owned();
    }
    format_size(hit.size)
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.1} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_owned();
    }
    let keep_head = max_chars / 2 - 2;
    let keep_tail = max_chars - keep_head - 3;
    let head: String = chars[..keep_head].iter().collect();
    let tail: String = chars[chars.len() - keep_tail..].iter().collect();
    format!("{head}…{tail}")
}

fn build_highlight_job(
    name: &str,
    highlights: &[std::ops::Range<usize>],
    base_color: Color32,
    hl_color: Color32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let base_fmt = TextFormat {
        font_id: FontId::proportional(17.0),
        color: base_color,
        ..Default::default()
    };
    let hl_fmt = TextFormat {
        font_id: FontId::proportional(17.0),
        color: hl_color,
        ..Default::default()
    };
    let mut pos = 0usize;
    let mut ranges: Vec<std::ops::Range<usize>> = highlights
        .iter()
        .filter(|r| r.start < r.end && r.end <= name.len())
        .cloned()
        .collect();
    ranges.sort_by_key(|r| r.start);

    for r in ranges {
        if r.start < pos || !name.is_char_boundary(r.start) || !name.is_char_boundary(r.end) {
            continue;
        }
        if r.start > pos {
            job.append(&name[pos..r.start], 0.0, base_fmt.clone());
        }
        job.append(&name[r.start..r.end], 0.0, hl_fmt.clone());
        pos = r.end;
    }
    if pos < name.len() {
        job.append(&name[pos..], 0.0, base_fmt);
    }
    job
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    // Exact embedded v0.1.2 primary Latin font: Instrument Sans
    fonts.font_data.insert(
        "arke_instrument_sans".to_owned(),
        Arc::new(FontData::from_static(INSTRUMENT_SANS_TTF)),
    );
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "arke_instrument_sans".to_owned());
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, "arke_instrument_sans".to_owned());

    // Exact v0.1.2 CJK fallback chain
    for path in [
        r"C:\Windows\Fonts\NotoSansSC-Regular.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
    ] {
        if let Ok(bytes) = fs::read(path) {
            fonts
                .font_data
                .insert("cjk".to_owned(), Arc::new(FontData::from_owned(bytes)));
            let prop = fonts.families.entry(FontFamily::Proportional).or_default();
            prop.insert(1.min(prop.len()), "cjk".to_owned());
            let mono = fonts.families.entry(FontFamily::Monospace).or_default();
            mono.insert(1.min(mono.len()), "cjk".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn apply_visuals(ctx: &egui::Context) {
    // Lock theme to Dark so Windows Light Mode never switches egui popups/tooltips to white.
    ctx.set_theme(egui::Theme::Dark);
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG_CANVAS;
    v.window_fill = BG_POPUP;
    v.window_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.menu_corner_radius = CornerRadius::same(6);
    v.extreme_bg_color = BG_CANVAS;
    v.selection.bg_fill = SELECTION_BG;
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_GOLD);
    v.text_cursor.stroke = Stroke::new(1.5_f32, ACCENT_GOLD);
    v.widgets.noninteractive.bg_fill = BG_CANVAS;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.bg_fill = Color32::TRANSPARENT;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_SECONDARY);
    v.widgets.hovered.bg_fill = ROW_HOVER_BG;
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    ctx.set_visuals_of(egui::Theme::Dark, v.clone());
    ctx.set_visuals_of(egui::Theme::Light, v);
}

fn capture_other_foreground() -> Option<isize> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return None;
    }
    let mut fg_pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
    }
    if fg_pid == std::process::id() {
        None
    } else {
        Some(fg.0 as isize)
    }
}

/// Reliably summons and gives keyboard focus to the O-SEARCH window on Windows 10/11,
/// bypassing Foreground Lock Timeout via AttachThreadInput.
fn force_foreground_hwnd(raw: isize) {
    let hwnd = HWND(raw as *mut _);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(fg_tid, cur_tid, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(fg_tid, cur_tid, false);
        }
    }
}

/// Exact v0.1.2 monitor placement: centered X, 16% down from top of work area.
fn position_on_cursor_monitor(ctx: &egui::Context, width: f32, height: f32) {
    let mut pt = POINT::default();
    unsafe {
        if GetCursorPos(&mut pt).is_err() {
            return;
        }
    }
    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { !GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        return;
    }
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    let scale = (dpi_x as f32 / 96.0).max(0.5);

    let work = mi.rcWork;
    let work_w = (work.right - work.left) as f32 / scale;
    let work_h = (work.bottom - work.top) as f32 / scale;
    let origin_x = work.left as f32 / scale;
    let origin_y = work.top as f32 / scale;

    let x = origin_x + ((work_w - width) * 0.5).max(12.0);
    let y = origin_y + ((work_h - height - 16.0).max(0.0) * 0.16).max(12.0);
    ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(x, y)));
    ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(width, height)));
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn shell_open(path: &Path) -> Result<(), String> {
    let p_str = path.to_string_lossy();
    let op = to_wide_null("open");
    let target = to_wide_null(&p_str);
    let ret = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (ret.0 as isize) <= 32 {
        Err(format!("Windows 无法打开“{p_str}”（ShellExecute 返回 {}）", ret.0 as isize))
    } else {
        Ok(())
    }
}

pub fn shell_reveal(path: &Path) -> Result<(), String> {
    let p_str = path.to_string_lossy();
    let op = to_wide_null("open");
    let exe = to_wide_null("explorer.exe");
    let args = to_wide_null(&format!("/select,\"{p_str}\""));
    let ret = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(op.as_ptr()),
            PCWSTR(exe.as_ptr()),
            PCWSTR(args.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (ret.0 as isize) <= 32 {
        Err(format!("无法在资源管理器中定位“{p_str}”"))
    } else {
        Ok(())
    }
}

pub fn fmt_age_optional(t: Option<SystemTime>) -> String {
    match t {
        Some(st) => {
            let secs = st.elapsed().map(|d| d.as_secs()).unwrap_or(0);
            if secs < 60 {
                format!("{secs}s 前")
            } else if secs < 3600 {
                format!("{}m 前", secs / 60)
            } else {
                format!("{}h 前", secs / 3600)
            }
        }
        None => "-".to_owned(),
    }
}
