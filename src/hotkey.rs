use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU,
    VK_Q, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HHOOK,
    HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW,
    PostThreadMessageW, RegisterClassW, RegisterWindowMessageW, SW_SHOWNOACTIVATE,
    SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW,
};
use windows::core::PCWSTR;

pub const WAKE_MSG_NAME: &str = "O-SEARCH.Wake.v2";
const WM_APP_WAKE: u32 = WM_APP + 77;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyEvent {
    Toggle,
    Hide,
    Quit,
}

/// Exact v0.1.2 double-tap Ctrl state machine:
/// fires immediately on the **2nd Ctrl key-down** after a clean 1st tap,
/// so wake-up feels instantaneous and zero-lag.
#[derive(Clone, Debug, Default)]
pub struct DoubleTapState {
    ctrl_down: bool,
    clean_press: bool,
    last_tap_up: Option<Instant>,
}

impl DoubleTapState {
    pub fn reset(&mut self) {
        self.ctrl_down = false;
        self.clean_press = false;
        self.last_tap_up = None;
    }

    /// Processes a low-level key event.
    /// Returns `true` when the 2nd clean Ctrl key-down completes a double-tap.
    pub fn on_key(
        &mut self,
        vk: u32,
        is_down: bool,
        injected: bool,
        other_modifiers_down: bool,
        now: Instant,
        tap_interval: Duration,
    ) -> bool {
        if injected {
            return false;
        }
        let is_ctrl = vk == u32::from(VK_CONTROL.0)
            || vk == u32::from(VK_LCONTROL.0)
            || vk == u32::from(VK_RCONTROL.0);

        if is_ctrl {
            if is_down {
                if self.ctrl_down {
                    // Key auto-repeat while held — ignore
                    return false;
                }
                self.ctrl_down = true;
                if !other_modifiers_down {
                    if let Some(prev_up) = self.last_tap_up {
                        if now.duration_since(prev_up) <= tap_interval {
                            self.last_tap_up = None;
                            self.clean_press = false;
                            return true;
                        }
                    }
                    self.clean_press = true;
                } else {
                    self.clean_press = false;
                }
                self.last_tap_up = None;
                return false;
            } else {
                if !self.ctrl_down {
                    return false;
                }
                self.ctrl_down = false;
                if self.clean_press && !other_modifiers_down {
                    self.last_tap_up = Some(now);
                } else {
                    self.last_tap_up = None;
                }
                self.clean_press = false;
                return false;
            }
        }

        // Any non-Ctrl key down cancels a pending tap (prevents Ctrl+C/V/Z false triggers)
        if is_down {
            self.clean_press = false;
            self.last_tap_up = None;
        }
        false
    }
}

static STATE: Mutex<DoubleTapState> = Mutex::new(DoubleTapState {
    ctrl_down: false,
    clean_press: false,
    last_tap_up: None,
});
static TAP_INTERVAL_MS: AtomicU64 = AtomicU64::new(420);
static WINDOW_VISIBLE: AtomicBool = AtomicBool::new(false);
static APP_HWND: AtomicIsize = AtomicIsize::new(0);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static STOPPED: AtomicBool = AtomicBool::new(false);
static WAKE_MSG_ID: AtomicU64 = AtomicU64::new(0);
static WAKE_TX: OnceLock<mpsc::SyncSender<HotkeyEvent>> = OnceLock::new();

pub fn set_tap_interval_ms(ms: u64) {
    TAP_INTERVAL_MS.store(ms.clamp(180, 1200), Ordering::Relaxed);
}

pub fn set_window_visible(visible: bool) {
    WINDOW_VISIBLE.store(visible, Ordering::Release);
}

#[allow(dead_code)]
pub fn is_window_visible() -> bool {
    WINDOW_VISIBLE.load(Ordering::Acquire)
}

pub fn set_app_hwnd(hwnd: isize) {
    APP_HWND.store(hwnd, Ordering::Release);
}

pub fn wake_message_id() -> u32 {
    let cached = WAKE_MSG_ID.load(Ordering::Relaxed);
    if cached != 0 {
        return cached as u32;
    }
    let name: Vec<u16> = WAKE_MSG_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let id = unsafe { RegisterWindowMessageW(PCWSTR(name.as_ptr())) };
    WAKE_MSG_ID.store(u64::from(id), Ordering::Relaxed);
    id
}

#[inline]
fn is_key_down_async(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

#[inline]
fn ctrl_async_down() -> bool {
    is_key_down_async(i32::from(VK_CONTROL.0))
        || is_key_down_async(i32::from(VK_LCONTROL.0))
        || is_key_down_async(i32::from(VK_RCONTROL.0))
}

#[inline]
fn alt_async_down() -> bool {
    is_key_down_async(i32::from(VK_MENU.0))
        || is_key_down_async(i32::from(VK_LMENU.0))
        || is_key_down_async(i32::from(VK_RMENU.0))
}

/// Exact v0.1.2 modifier_check helper: Shift (L/R), Alt (L/R), Win (L/R).
#[inline]
fn other_modifiers_async_down() -> bool {
    is_key_down_async(i32::from(VK_SHIFT.0))
        || is_key_down_async(i32::from(VK_LSHIFT.0))
        || is_key_down_async(i32::from(VK_RSHIFT.0))
        || alt_async_down()
        || is_key_down_async(i32::from(VK_LWIN.0))
        || is_key_down_async(i32::from(VK_RWIN.0))
}

/// Non-blocking send from WH_KEYBOARD_LL — NEVER locks on UI or calls request_repaint().
#[inline]
fn emit_nonblocking(ev: HotkeyEvent) {
    if let Some(tx) = WAKE_TX.get() {
        let _ = tx.try_send(ev);
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && !STOPPED.load(Ordering::Relaxed) {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        let injected = (info.flags.0 & LLKHF_INJECTED.0) != 0;
        let vk = info.vkCode;

        // 1. Anywhere-Esc: swallow plain Esc whenever O-SEARCH window is visible
        if is_down
            && vk == u32::from(VK_ESCAPE.0)
            && WINDOW_VISIBLE.load(Ordering::Acquire)
            && !ctrl_async_down()
            && !other_modifiers_async_down()
        {
            if let Some(mut guard) = STATE.try_lock() {
                guard.reset();
            }
            emit_nonblocking(HotkeyEvent::Hide);
            return LRESULT(1);
        }

        // 2. Global Quit: Ctrl+Alt+Q
        if is_down && vk == u32::from(VK_Q.0) && ctrl_async_down() && alt_async_down() {
            if let Some(mut guard) = STATE.try_lock() {
                guard.reset();
            }
            emit_nonblocking(HotkeyEvent::Quit);
            return LRESULT(1);
        }

        // 3. Global Double-Tap Ctrl (fires immediately on 2nd Ctrl key-down)
        if is_down || is_up {
            let interval = Duration::from_millis(TAP_INTERVAL_MS.load(Ordering::Relaxed));
            let other_mods = other_modifiers_async_down();
            let triggered = if let Some(mut guard) = STATE.try_lock() {
                guard.on_key(vk, is_down, injected, other_mods, Instant::now(), interval)
            } else {
                false
            };
            if triggered {
                emit_nonblocking(HotkeyEvent::Toggle);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn wake_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let wake_id = WAKE_MSG_ID.load(Ordering::Relaxed) as u32;
    if wake_id != 0 && msg == wake_id {
        emit_nonblocking(HotkeyEvent::Toggle);
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Starts v0.1.2's two-thread global hotkey architecture:
/// - `o-search-hotkey`: installs `WH_KEYBOARD_LL` (after `PeekMessageW`) and pumps messages.
/// - `o-search-hotkey-wake`: wakes a hidden `winit`/`eframe` HWND and forwards events to the UI.
pub fn start(
    tap_interval_ms: u64,
    on_event: impl Fn(HotkeyEvent) + Send + Sync + 'static,
) -> Result<(), String> {
    set_tap_interval_ms(tap_interval_ms);
    let _ = wake_message_id();
    STOPPED.store(false, Ordering::Relaxed);

    let (tx, rx) = mpsc::sync_channel::<HotkeyEvent>(32);
    let _ = WAKE_TX.set(tx);

    // Thread 1: Wake relay thread (decouples UI repaint & Win32 HWND wake from LL hook!)
    std::thread::Builder::new()
        .name("o-search-hotkey-wake".to_owned())
        .spawn(move || {
            while let Ok(ev) = rx.recv() {
                if STOPPED.load(Ordering::Relaxed) {
                    break;
                }
                let raw_hwnd = APP_HWND.load(Ordering::Acquire);
                if raw_hwnd != 0 {
                    let hwnd = HWND(raw_hwnd as *mut _);
                    // Ensure hidden winit/eframe event loop wakes immediately on Windows
                    if ev == HotkeyEvent::Toggle && !WINDOW_VISIBLE.load(Ordering::Acquire) {
                        unsafe {
                            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        }
                    }
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_APP_WAKE, WPARAM(0), LPARAM(0));
                    }
                }
                on_event(ev);
            }
        })
        .map_err(|e| format!("无法启动快捷键唤醒线程：{e}"))?;

    // Thread 2: Dedicated WH_KEYBOARD_LL message pump
    std::thread::Builder::new()
        .name("o-search-hotkey".to_owned())
        .spawn(move || {
            // Guarantee message queue exists before installing low-level hook (exact v0.1.2 pattern)
            let mut msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            }

            // Hidden message-only window for single-instance re-launch wake broadcast
            if let Ok(hmod) = unsafe { GetModuleHandleW(None) } {
                let class_name: Vec<u16> = "O-SEARCH.HotkeyWake\0".encode_utf16().collect();
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(wake_wnd_proc),
                    hInstance: hmod.into(),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                unsafe {
                    let _ = RegisterClassW(&wc);
                    let _ = CreateWindowExW(
                        Default::default(),
                        PCWSTR(class_name.as_ptr()),
                        PCWSTR(class_name.as_ptr()),
                        Default::default(),
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        Some(hmod.into()),
                        None,
                    );
                }
            }

            // Pass None for hmod (exact v0.1.2 call: SetWindowsHookExW(WH_KEYBOARD_LL, proc, NULL, 0))
            let hook: Result<HHOOK, _> =
                unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0) };
            let Ok(hook) = hook else {
                log::error!("failed to install WH_KEYBOARD_LL hook");
                return;
            };
            let tid = unsafe { GetCurrentThreadId() };
            HOOK_THREAD_ID.store(tid, Ordering::Release);
            log::info!("hotkey hook installed (tid={tid})");

            while !STOPPED.load(Ordering::Relaxed) {
                let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if ret.0 <= 0 {
                    break;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }

            HOOK_THREAD_ID.store(0, Ordering::Release);
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
            log::info!("hotkey hook removed");
        })
        .map_err(|e| format!("无法启动快捷键线程：{e}"))?;

    Ok(())
}

pub fn stop() {
    STOPPED.store(true, Ordering::Release);
    let tid = HOOK_THREAD_ID.swap(0, Ordering::AcqRel);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_tap_ctrl_fires_immediately_on_second_keydown() {
        let mut s = DoubleTapState::default();
        let t0 = Instant::now();
        let interval = Duration::from_millis(420);
        let lctrl = u32::from(VK_LCONTROL.0);

        assert!(!s.on_key(lctrl, true, false, false, t0, interval));
        assert!(!s.on_key(lctrl, false, false, false, t0 + Duration::from_millis(80), interval));
        // Second Ctrl key-down fires immediately without waiting for key-up!
        assert!(s.on_key(lctrl, true, false, false, t0 + Duration::from_millis(200), interval));
        // Releasing second Ctrl must NOT fire again
        assert!(!s.on_key(lctrl, false, false, false, t0 + Duration::from_millis(260), interval));
    }

    #[test]
    fn double_tap_ctrl_rejects_ctrl_c_modifiers_injected_and_timeout() {
        let t0 = Instant::now();
        let interval = Duration::from_millis(420);
        let lctrl = u32::from(VK_LCONTROL.0);

        // Ctrl+C cancels tap
        let mut s1 = DoubleTapState::default();
        s1.on_key(lctrl, true, false, false, t0, interval);
        s1.on_key(b'C' as u32, true, false, false, t0 + Duration::from_millis(30), interval);
        s1.on_key(lctrl, false, false, false, t0 + Duration::from_millis(80), interval);
        assert!(!s1.on_key(lctrl, true, false, false, t0 + Duration::from_millis(180), interval));

        // Other modifier (Shift/Alt/Win) held cancels tap
        let mut s2 = DoubleTapState::default();
        s2.on_key(lctrl, true, false, false, t0, interval);
        s2.on_key(lctrl, false, false, false, t0 + Duration::from_millis(60), interval);
        assert!(!s2.on_key(lctrl, true, false, true, t0 + Duration::from_millis(160), interval));

        // Injected keys ignored
        let mut s3 = DoubleTapState::default();
        s3.on_key(lctrl, true, true, false, t0, interval);
        s3.on_key(lctrl, false, true, false, t0 + Duration::from_millis(50), interval);
        assert!(!s3.on_key(lctrl, true, true, false, t0 + Duration::from_millis(150), interval));

        // Timeout past tap_interval does not trigger
        let mut s4 = DoubleTapState::default();
        s4.on_key(lctrl, true, false, false, t0, interval);
        s4.on_key(lctrl, false, false, false, t0 + Duration::from_millis(60), interval);
        assert!(!s4.on_key(lctrl, true, false, false, t0 + Duration::from_millis(600), interval));
    }
}
