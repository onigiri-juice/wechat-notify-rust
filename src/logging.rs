//! 日志：stderr + 文件双输出，文件按 512KB × 3 轮转。
//!
//! 与 Python 版 `logging.RotatingFileHandler(maxBytes=512*1024, backupCount=2)` 语义一致：
//! 写入前若「当前大小 + 本次长度」达到上限，则 `daemon.log → .1 → .2` 依次滚动。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::format::Writer as FmtWriter;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

const MAX_BYTES: u64 = 512 * 1024;
const BACKUPS: usize = 2;

/// 初始化全局订阅器。`log_path` 为空表示只输出到 stderr。
pub fn init(level: tracing::Level, log_path: Option<PathBuf>) {
    let writer = SharedWriter::new(log_path);

    // 默认过滤：业务模块按配置级别；zbus 太吵，非 DEBUG 时压到 warn。
    let mut directives = level.to_string().to_ascii_lowercase();
    if level != tracing::Level::DEBUG {
        directives.push_str(",zbus=warn,glib=warn,gtk=warn");
    }
    let filter = EnvFilter::try_new(directives).unwrap_or_else(|_| EnvFilter::new("info"));

    let event_format = tracing_subscriber::fmt::format()
        .with_timer(HmsTimer)
        .with_target(true)
        .with_level(true)
        .with_ansi(false);

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .event_format(event_format)
        .try_init();
}

/// 本地时间 `HH:MM:SS`（不引入 chrono，直接用 libc）。
struct HmsTimer;

impl FormatTime for HmsTimer {
    fn format_time(&self, w: &mut FmtWriter<'_>) -> std::fmt::Result {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as libc::time_t)
            .unwrap_or(0);
        // SAFETY: localtime_r 只写入我们提供的 tm，且 tm 已零初始化。
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
        if ok {
            write!(w, "{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
        } else {
            write!(w, "--:--:--")
        }
    }
}

// ------------------------------------------------------------------ 输出端

#[derive(Clone)]
struct SharedWriter {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    file: Option<RotatingFile>,
    /// 文件写失败只提示一次，避免刷屏
    warned: bool,
}

impl SharedWriter {
    fn new(log_path: Option<PathBuf>) -> Self {
        let file = log_path.and_then(|p| match RotatingFile::open(&p, MAX_BYTES, BACKUPS) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("日志文件不可用，仅输出到 stderr: {e}");
                None
            }
        });
        Self {
            inner: Arc::new(Mutex::new(Inner {
                file,
                warned: false,
            })),
        }
    }
}

impl<'a> MakeWriter<'a> for SharedWriter {
    type Writer = SharedWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // stderr 始终输出
        let _ = io::stderr().write_all(buf);
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(file) = inner.file.as_mut() {
            if let Err(e) = file.write_all(buf) {
                if !inner.warned {
                    inner.warned = true;
                    eprintln!("写日志文件失败（后续静默）: {e}");
                }
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(file) = inner.file.as_mut() {
            file.file.flush()?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ 轮转文件

struct RotatingFile {
    path: PathBuf,
    file: File,
    size: u64,
    max_bytes: u64,
    backups: usize,
}

impl RotatingFile {
    fn open(path: &Path, max_bytes: u64, backups: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_path_buf(),
            file,
            size,
            max_bytes,
            backups,
        })
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        // 与 Python RotatingFileHandler 一致：已写过内容且本次会超限才滚动
        if self.size > 0 && self.size + buf.len() as u64 >= self.max_bytes {
            self.rotate()?;
        }
        self.file.write_all(buf)?;
        self.size += buf.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        // .1 → .2，最旧的一份丢弃
        for i in (1..self.backups).rev() {
            let _ = std::fs::rename(backup_path(&self.path, i), backup_path(&self.path, i + 1));
        }
        let _ = std::fs::rename(&self.path, backup_path(&self.path, 1));
        self.file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

fn backup_path(path: &Path, i: usize) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{i}"));
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wechat-notify-log-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotates_and_keeps_two_backups() {
        let dir = temp_dir("rotate");
        let path = dir.join("daemon.log");
        let mut f = RotatingFile::open(&path, 100, 2).unwrap();

        f.write_all(&[b'a'; 60]).unwrap();
        f.write_all(&[b'b'; 60]).unwrap(); // 触发 .1
        f.write_all(&[b'c'; 60]).unwrap(); // 触发 .1 滚动到 .2

        assert_eq!(std::fs::metadata(&path).unwrap().len(), 60);
        assert_eq!(std::fs::metadata(backup_path(&path, 1)).unwrap().len(), 60);
        assert_eq!(std::fs::metadata(backup_path(&path, 2)).unwrap().len(), 60);

        let newest = std::fs::read(&path).unwrap();
        let older = std::fs::read(backup_path(&path, 1)).unwrap();
        let oldest = std::fs::read(backup_path(&path, 2)).unwrap();
        assert_eq!(newest[0], b'c');
        assert_eq!(older[0], b'b');
        assert_eq!(oldest[0], b'a');

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn append_resumes_existing_size() {
        let dir = temp_dir("append");
        let path = dir.join("daemon.log");
        std::fs::write(&path, [b'x'; 60]).unwrap();

        let mut f = RotatingFile::open(&path, 100, 2).unwrap();
        assert_eq!(f.size, 60);
        f.write_all(&[b'y'; 30]).unwrap(); // 60 + 30 < 100，不滚动
        assert!(!backup_path(&path, 1).exists());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 90);

        let _ = std::fs::remove_dir_all(dir);
    }
}
