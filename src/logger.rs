use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct FileLogger {
    path: Mutex<Option<PathBuf>>,
    file: Mutex<Option<File>>,
}

impl FileLogger {
    const fn new() -> Self {
        Self {
            path: Mutex::new(None),
            file: Mutex::new(None),
        }
    }

    fn set_path(&self, log_path: PathBuf) {
        if let Some(parent) = log_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        rotate_if_needed(&log_path);
        let opened = OpenOptions::new().create(true).append(true).open(&log_path).ok();
        *self.path.lock() = Some(log_path);
        *self.file.lock() = opened;
    }

    fn write_line(&self, level: log::Level, target: &str, msg: &str) {
        let mut guard = self.file.lock();
        if let Some(file) = guard.as_mut() {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(file, "[{ts}] {level:<5} {target}: {msg}");
            let _ = file.flush();
            if file.metadata().map(|m| m.len()).unwrap_or(0) > MAX_LOG_BYTES {
                drop(guard);
                if let Some(p) = self.path.lock().clone() {
                    self.set_path(p);
                }
            }
        }
    }
}

fn rotate_if_needed(path: &Path) {
    let too_big = fs::metadata(path).map(|m| m.len() > MAX_LOG_BYTES).unwrap_or(false);
    if too_big {
        let old = path.with_file_name("o-search.old.log");
        let _ = fs::remove_file(&old);
        let _ = fs::rename(path, &old);
    }
}

static LOGGER: FileLogger = FileLogger::new();

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let msg = format!("{}", record.args());
            self.write_line(record.level(), record.target(), &msg);
        }
    }

    fn flush(&self) {
        if let Some(f) = self.file.lock().as_mut() {
            let _ = f.flush();
        }
    }
}

pub fn init(log_path: &Path) {
    LOGGER.set_path(log_path.to_path_buf());
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(log::LevelFilter::Info);
}
