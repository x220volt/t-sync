use crate::config::get_log_path;
use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct AppLogger {
    inner: Arc<Mutex<LoggerState>>,
}

struct LoggerState {
    path: PathBuf,
    max_bytes: u64,
    backup_count: u32,
}

impl AppLogger {
    pub fn new(max_mb: u32, backup_count: u32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LoggerState {
                path: get_log_path(),
                max_bytes: u64::from(max_mb.max(1)) * 1024 * 1024,
                backup_count,
            })),
        }
    }

    pub fn reconfigure(&self, max_mb: u32, backup_count: u32) {
        if let Ok(mut st) = self.inner.lock() {
            st.max_bytes = u64::from(max_mb.max(1)) * 1024 * 1024;
            st.backup_count = backup_count;
        }
    }

    pub fn info(&self, msg: &str) {
        self.write_line("INFO", msg);
    }

    pub fn warn(&self, msg: &str) {
        self.write_line("WARN", msg);
    }

    pub fn error(&self, msg: &str) {
        self.write_line("ERROR", msg);
    }

    fn write_line(&self, level: &str, msg: &str) {
        let Ok(st) = self.inner.lock() else {
            return;
        };

        let ts = Local::now().format("%Y-%m-%d %H:%M:%S");
        let line = format!("{ts} [{level}] {msg}\n");

        // Rotate before writing if file size would exceed max_bytes
        if let Ok(meta) = fs::metadata(&st.path) {
            if meta.len() + (line.len() as u64) > st.max_bytes {
                Self::rotate_files(&st.path, st.backup_count);
            }
        }

        if let Some(parent) = st.path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&st.path) {
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn rotate_files(base: &PathBuf, backup_count: u32) {
        if backup_count == 0 {
            let _ = fs::remove_file(base);
            return;
        }
        // Shift .N-1 -> .N down to .1 -> .2
        for i in (1..backup_count).rev() {
            let src = PathBuf::from(format!("{}.{}", base.display(), i));
            let dst = PathBuf::from(format!("{}.{}", base.display(), i + 1));
            if src.exists() {
                let _ = fs::remove_file(&dst);
                let _ = fs::rename(&src, &dst);
            }
        }
        let first_backup = PathBuf::from(format!("{}.1", base.display()));
        let _ = fs::remove_file(&first_backup);
        let _ = fs::rename(base, &first_backup);
    }

    pub fn read_tail_lines(&self, max_lines: usize) -> (u64, String) {
        let path = get_log_path();
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        match fs::read_to_string(&path) {
            Ok(content) => {
                let lines: Vec<&str> = content.lines().collect();
                let start = lines.len().saturating_sub(max_lines);
                let newest_first: Vec<&str> = lines[start..].iter().copied().rev().collect();
                (size, newest_first.join("\n"))
            }
            Err(_) => (0, "(로그 파일이 아직 없습니다)".to_string()),
        }
    }
}
