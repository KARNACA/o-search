use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc::{self, Sender};

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDIBits, GetObjectW, BITMAP,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::PCWSTR;

const MAX_CACHE_ENTRIES: usize = 512;

pub struct IconData {
    pub key: String,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct IconRequest {
    pub key: String,
    pub path: String,
}

pub struct IconLoader {
    tx: Sender<IconRequest>,
    rx: mpsc::Receiver<IconData>,
    requested: HashMap<String, bool>,
}

impl IconLoader {
    pub fn new(on_ready: impl Fn() + Send + Sync + 'static) -> Option<Self> {
        let (req_tx, req_rx) = mpsc::channel::<IconRequest>();
        let (res_tx, res_rx) = mpsc::channel::<IconData>();

        std::thread::Builder::new()
            .name("o-search-icons".to_owned())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }
                while let Ok(req) = req_rx.recv() {
                    if let Some((w, h, rgba)) = load_shell_icon(&req.path) {
                        if res_tx
                            .send(IconData {
                                key: req.key,
                                width: w,
                                height: h,
                                rgba,
                            })
                            .is_err()
                        {
                            break;
                        }
                        on_ready();
                    }
                }
                unsafe {
                    CoUninitialize();
                }
            })
            .ok()?;

        Some(Self {
            tx: req_tx,
            rx: res_rx,
            requested: HashMap::new(),
        })
    }

    pub fn cache_key(path: &Path, is_dir: bool) -> String {
        if is_dir {
            return "__DIR__".to_owned();
        }
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if matches!(ext.as_str(), "exe" | "lnk" | "ico" | "url") {
            path.to_string_lossy().to_ascii_lowercase()
        } else {
            format!("ext:{ext}")
        }
    }

    pub fn request(&mut self, key: String, path: &Path) {
        if self.requested.len() >= MAX_CACHE_ENTRIES {
            self.requested.clear();
        }
        if self.requested.contains_key(&key) {
            return;
        }
        self.requested.insert(key.clone(), true);
        let _ = self.tx.send(IconRequest {
            key,
            path: path.to_string_lossy().into_owned(),
        });
    }

    pub fn drain_ready(&self) -> Vec<IconData> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

fn load_shell_icon(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    let wide: Vec<u16> = OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut shfi = SHFILEINFOW::default();
    let flags = SHGFI_ICON | SHGFI_SMALLICON;
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            Default::default(),
            Some(&mut shfi),
            size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if res == 0 || shfi.hIcon.is_invalid() {
        return None;
    }
    let out = hicon_to_rgba(shfi.hIcon);
    unsafe {
        let _ = DestroyIcon(shfi.hIcon);
    }
    out
}

fn hicon_to_rgba(hicon: HICON) -> Option<(u32, u32, Vec<u8>)> {
    let mut info = ICONINFO::default();
    unsafe { GetIconInfo(hicon, &mut info).ok()? };

    let result = (|| {
        if info.hbmColor.is_invalid() {
            return None;
        }
        let mut bm = BITMAP::default();
        let got = unsafe {
            GetObjectW(
                info.hbmColor.into(),
                size_of::<BITMAP>() as i32,
                Some(&raw mut bm as *mut _),
            )
        };
        if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return None;
        }
        let w = bm.bmWidth as u32;
        let h = bm.bmHeight as u32;

        let hdc = unsafe { CreateCompatibleDC(None) };
        if hdc.is_invalid() {
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let lines = unsafe {
            GetDIBits(
                hdc,
                info.hbmColor,
                0,
                h,
                Some(pixels.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        unsafe {
            let _ = DeleteDC(hdc);
        }
        if lines == 0 {
            return None;
        }
        // BGRA -> RGBA
        let mut any_alpha = false;
        for chunk in pixels.chunks_exact_mut(4) {
            chunk.swap(0, 2);
            if chunk[3] != 0 {
                any_alpha = true;
            }
        }
        if !any_alpha {
            for chunk in pixels.chunks_exact_mut(4) {
                chunk[3] = 255;
            }
        }
        Some((w, h, pixels))
    })();

    unsafe {
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(info.hbmColor.into());
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(info.hbmMask.into());
        }
    }
    result
}
