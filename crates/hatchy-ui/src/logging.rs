//! 启动器结构化日志持久化与定期自动清理模块。
//!
//! 职责：
//! - 将启动器运行期间的 `tracing` 日志按自然日（UTC）写入 `.hatchy/logs/hatchy-YYYY-MM-DD.log`
//! - 启动时自动清理超期（默认 7 天前）及超出上限（默认 30 个）的历史日志文件
//! - 跨天滚动写入与后台每 6 小时定时任务双重触发定期删除，避免长期占用磁盘
//! - Debug 模式同时输出控制台彩色日志与纯文本日志文件；Release 模式专注落盘无多余开销

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing::info;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// 启动器日志文件名前缀。
const LOG_FILE_PREFIX: &str = "hatchy-";
/// 启动器日志文件名后缀。
const LOG_FILE_SUFFIX: &str = ".log";
/// 日志默认保留天数（超过该天数的历史日志自动删除）。
pub const DEFAULT_LOG_RETENTION_DAYS: u64 = 7;
/// 日志目录最多保留的日志文件数量上限。
pub const DEFAULT_MAX_LOG_FILES: usize = 30;
/// 后台定时清理检查间隔（每 6 小时检查一次）。
pub const PERIODIC_CLEANUP_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// 解析启动器默认日志目录：`<当前工作目录>/.hatchy/logs`（与 `AppState::data_dir` 保持一致）。
pub fn default_launcher_logs_dir() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    cwd.join(".hatchy").join("logs")
}

/// 初始化桌面端结构化日志系统：落盘 `.hatchy/logs/hatchy-YYYY-MM-DD.log` 并立即清理过期旧日志。
pub fn init_launcher_logging() -> PathBuf {
    init_launcher_logging_in_dir(default_launcher_logs_dir())
}

/// 在指定日志目录初始化结构化日志系统（供无头自举更新器将日志精确写入 `<work-dir>/.hatchy/logs`）。
pub fn init_launcher_logging_in_dir(logs_dir: PathBuf) -> PathBuf {
    let _ = fs::create_dir_all(&logs_dir);
    let cleaned =
        cleanup_expired_logs(&logs_dir, DEFAULT_LOG_RETENTION_DAYS, DEFAULT_MAX_LOG_FILES);

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("hatchy=info,hatchy_core=info,hatchy_storage=info"));

    let file_writer = DailyLogMakeWriter::new(
        logs_dir.clone(),
        DEFAULT_LOG_RETENTION_DAYS,
        DEFAULT_MAX_LOG_FILES,
    );

    let file_layer = tracing_subscriber::fmt::layer()
        .with_writer(file_writer)
        .with_ansi(false)
        .with_target(true)
        .compact();

    #[cfg(debug_assertions)]
    {
        let stdout_layer = tracing_subscriber::fmt::layer()
            .with_target(false)
            .compact();
        tracing_subscriber::registry()
            .with(filter)
            .with(stdout_layer)
            .with(file_layer)
            .init();
    }

    #[cfg(not(debug_assertions))]
    {
        tracing_subscriber::registry()
            .with(filter)
            .with(file_layer)
            .init();
    }

    info!(
        logs_dir = %logs_dir.display(),
        retention_days = DEFAULT_LOG_RETENTION_DAYS,
        cleaned_old_logs = cleaned,
        "启动器文件日志已启用（按日保存并自动清理过期日志）"
    );

    logs_dir
}

/// 在后台 Tokio 运行时中周期性清理过期启动器日志（防止常驻多天不重启时遗留旧日志）。
pub async fn run_periodic_log_cleanup(logs_dir: PathBuf) {
    let mut ticker = tokio::time::interval(PERIODIC_CLEANUP_INTERVAL);
    // 跳过首次立即触发（启动初始化时已清理过一次）
    ticker.tick().await;
    loop {
        ticker.tick().await;
        let dir = logs_dir.clone();
        if let Ok(removed) = tokio::task::spawn_blocking(move || {
            cleanup_expired_logs(&dir, DEFAULT_LOG_RETENTION_DAYS, DEFAULT_MAX_LOG_FILES)
        })
        .await
            && removed > 0
        {
            info!(
                removed,
                logs_dir = %logs_dir.display(),
                "后台定时清理过期启动器日志完成"
            );
        }
    }
}

/// 清理日志目录中超期或超出数量上限的 `hatchy-YYYY-MM-DD.log` 文件，返回已删除文件数量。
pub fn cleanup_expired_logs(logs_dir: &Path, retention_days: u64, max_files: usize) -> usize {
    cleanup_expired_logs_at(logs_dir, current_utc_day(), retention_days, max_files)
}

fn cleanup_expired_logs_at(
    logs_dir: &Path,
    today_day: i64,
    retention_days: u64,
    max_files: usize,
) -> usize {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return 0;
    };

    let retention = retention_days.max(1) as i64;
    let cutoff_day = today_day - retention;
    let mut removed = 0usize;
    let mut kept: Vec<(i64, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(file_day) = parse_log_filename_day(name) else {
            // 仅操作符合 hatchy-YYYY-MM-DD.log 规范的文件，避免误删用户的其他文件
            continue;
        };

        if file_day <= cutoff_day {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        } else {
            kept.push((file_day, path));
        }
    }

    if max_files > 0 && kept.len() > max_files {
        kept.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let overflow = kept.len() - max_files;
        for (_, path) in kept.into_iter().take(overflow) {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }

    removed
}

/// 按自然日自动滚动的线程安全 `MakeWriter` 实现。
#[derive(Clone)]
struct DailyLogMakeWriter {
    state: Arc<Mutex<DailyLogState>>,
}

struct DailyLogState {
    logs_dir: PathBuf,
    retention_days: u64,
    max_files: usize,
    current_day: Option<i64>,
    file: Option<File>,
}

impl DailyLogMakeWriter {
    fn new(logs_dir: PathBuf, retention_days: u64, max_files: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(DailyLogState {
                logs_dir,
                retention_days,
                max_files,
                current_day: None,
                file: None,
            })),
        }
    }
}

impl<'a> MakeWriter<'a> for DailyLogMakeWriter {
    type Writer = DailyLogGuardWriter;

    fn make_writer(&'a self) -> Self::Writer {
        DailyLogGuardWriter {
            state: Arc::clone(&self.state),
        }
    }
}

struct DailyLogGuardWriter {
    state: Arc<Mutex<DailyLogState>>,
}

impl Write for DailyLogGuardWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Ok(mut guard) = self.state.lock() {
            let today = current_utc_day();
            if guard.current_day != Some(today) || guard.file.is_none() {
                let rolled_over = guard.current_day.is_some();
                let _ = fs::create_dir_all(&guard.logs_dir);
                let filename = format_log_filename(today);
                let path = guard.logs_dir.join(filename);
                guard.file = OpenOptions::new().create(true).append(true).open(path).ok();
                guard.current_day = Some(today);
                if rolled_over {
                    let _ = cleanup_expired_logs_at(
                        &guard.logs_dir,
                        today,
                        guard.retention_days,
                        guard.max_files,
                    );
                }
            }
            if let Some(file) = guard.file.as_mut() {
                let _ = file.write_all(buf);
                let _ = file.flush();
            }
        }
        // 日志落盘失败时静默降级，绝不中断主流程
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut guard) = self.state.lock()
            && let Some(file) = guard.file.as_mut()
        {
            let _ = file.flush();
        }
        Ok(())
    }
}

fn current_utc_day() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    (secs / 86_400) as i64
}

fn format_log_filename(day: i64) -> String {
    let (y, m, d) = days_to_ymd(day);
    format!("{LOG_FILE_PREFIX}{y:04}-{m:02}-{d:02}{LOG_FILE_SUFFIX}")
}

fn parse_log_filename_day(filename: &str) -> Option<i64> {
    let body = filename
        .strip_prefix(LOG_FILE_PREFIX)?
        .strip_suffix(LOG_FILE_SUFFIX)?;
    if body.len() != 10 {
        return None;
    }
    let bytes = body.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i32 = body[0..4].parse().ok()?;
    let month: u32 = body[5..7].parse().ok()?;
    let day: u32 = body[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let serial = ymd_to_days(year, month, day);
    // 反向校验以拒绝如 2026-02-31 之类的无效日期
    if days_to_ymd(serial) != (year, month, day) {
        return None;
    }
    Some(serial)
}

/// Howard Hinnant 公历转换：自 1970-01-01 起的天数 -> `(年, 月, 日)`。
fn days_to_ymd(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year as i32, m as u32, d as u32)
}

/// Howard Hinnant 公历转换：`(年, 月, 日)` -> 自 1970-01-01 起的天数。
fn ymd_to_days(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(m);
    let d = u64::from(d);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_serial_and_filename_roundtrip_handles_leap_years() {
        let leap_day = ymd_to_days(2024, 2, 29);
        assert_eq!(days_to_ymd(leap_day), (2024, 2, 29));
        assert_eq!(format_log_filename(leap_day), "hatchy-2024-02-29.log");
        assert_eq!(
            parse_log_filename_day("hatchy-2024-02-29.log"),
            Some(leap_day)
        );

        // 非闰年 2 月 29 日应被拒绝
        assert_eq!(parse_log_filename_day("hatchy-2026-02-29.log"), None);
        assert_eq!(parse_log_filename_day("other.log"), None);
        assert_eq!(parse_log_filename_day("hatchy-latest.log"), None);
    }

    #[test]
    fn cleanup_expired_logs_deletes_old_and_keeps_recent_and_unrelated() {
        let tmp =
            std::env::temp_dir().join(format!("hatchy_log_cleanup_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("创建测试日志目录");

        let today = ymd_to_days(2026, 12, 7);
        // 过期文件（8 天前、15 天前）
        fs::write(tmp.join(format_log_filename(today - 8)), "old8").unwrap();
        fs::write(tmp.join(format_log_filename(today - 15)), "old15").unwrap();
        // 保留期内文件（今天、昨天、6 天前）
        fs::write(tmp.join(format_log_filename(today)), "today").unwrap();
        fs::write(tmp.join(format_log_filename(today - 1)), "d1").unwrap();
        fs::write(tmp.join(format_log_filename(today - 6)), "d6").unwrap();
        // 无关文件，绝不能被误删
        fs::write(tmp.join("notes.txt"), "keep").unwrap();

        let removed = cleanup_expired_logs_at(&tmp, today, 7, 30);
        assert_eq!(removed, 2);
        assert!(!tmp.join(format_log_filename(today - 8)).exists());
        assert!(!tmp.join(format_log_filename(today - 15)).exists());
        assert!(tmp.join(format_log_filename(today)).exists());
        assert!(tmp.join(format_log_filename(today - 1)).exists());
        assert!(tmp.join(format_log_filename(today - 6)).exists());
        assert!(tmp.join("notes.txt").exists());

        // 测试最大文件数上限裁剪：max_files = 2 时应删掉保留期内最旧的 d6
        let removed_cap = cleanup_expired_logs_at(&tmp, today, 7, 2);
        assert_eq!(removed_cap, 1);
        assert!(!tmp.join(format_log_filename(today - 6)).exists());
        assert!(tmp.join(format_log_filename(today)).exists());
        assert!(tmp.join(format_log_filename(today - 1)).exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn daily_log_writer_writes_to_dated_file() {
        let tmp =
            std::env::temp_dir().join(format!("hatchy_log_writer_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);

        let maker = DailyLogMakeWriter::new(tmp.clone(), 7, 30);
        let mut w = maker.make_writer();
        w.write_all(b"INFO launcher started\n").unwrap();
        w.flush().unwrap();

        let expected = tmp.join(format_log_filename(current_utc_day()));
        assert!(expected.is_file());
        let content = fs::read_to_string(&expected).unwrap();
        assert!(content.contains("INFO launcher started"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
