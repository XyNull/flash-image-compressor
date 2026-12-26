//! 日志模块 — 按日期写入 `log_dir/imgcompressor_YYYY-MM-DD.log`
//! （与 Python `logger.py` 同一文件命名口径）。

use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub struct Logger {
    log_dir: PathBuf,
    /// 缓存当前打开的日志文件（按日期切换时重开）。
    file: Mutex<Option<(String, fs::File)>>,
}

impl Logger {
    pub fn new(log_dir: impl Into<PathBuf>) -> Self {
        Self {
            log_dir: log_dir.into(),
            file: Mutex::new(None),
        }
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    pub fn info(&self, msg: &str) {
        self.write("INFO", msg);
    }

    pub fn warn(&self, msg: &str) {
        self.write("WARN", msg);
    }

    pub fn error(&self, msg: &str) {
        self.write("ERROR", msg);
    }

    fn write(&self, level: &str, msg: &str) {
        let now = Local::now();
        let day = now.format("%Y-%m-%d").to_string();
        let line = format!("[{}] [{}] {}\n", now.format("%Y-%m-%d %H:%M:%S"), level, msg);

        let mut guard = match self.file.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let need_open = match guard.as_ref() {
            Some((d, _)) => *d != day,
            None => true,
        };
        if need_open {
            if fs::create_dir_all(&self.log_dir).is_err() {
                return;
            }
            let path = self.log_dir.join(format!("imgcompressor_{day}.log"));
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(f) => *guard = Some((day, f)),
                Err(_) => return,
            }
        }
        if let Some((_, f)) = guard.as_mut() {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_dated_file() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("log_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log = Logger::new(&dir);
        log.info("hello 日志");
        log.warn("warn-line");
        let day = Local::now().format("%Y-%m-%d").to_string();
        let content = fs::read_to_string(dir.join(format!("imgcompressor_{day}.log"))).unwrap();
        assert!(content.contains("[INFO] hello 日志"));
        assert!(content.contains("[WARN] warn-line"));
        let _ = fs::remove_dir_all(&dir);
    }
}
