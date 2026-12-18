//! 统一单文件流式进度快照与滑动速率统计工具。

use std::time::{Duration, Instant};

/// 单文件流式下载的实时进度快照（供更新器、Java、服务端安装等单大文件业务消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    /// 已下载累计字节数
    pub downloaded: u64,
    /// 总字节数（已知 `Content-Length` 或预设体积时为 `Some`）
    pub total: Option<u64>,
    /// 实时下载速率（字节/秒；暂停或校验阶段自动归零）
    pub speed_bps: u64,
    /// 当前命中源序号（0 为主源，>=1 为备用源）
    pub source_index: usize,
    /// 当前是否处于校验收尾阶段（不可暂停）
    pub verifying: bool,
}

/// 带节流与平滑窗口的下载速率计算器。
pub struct SpeedTracker {
    emit_interval: Duration,
    window_start: Instant,
    window_bytes: u64,
    last_emit: Instant,
    speed_bps: u64,
}

impl SpeedTracker {
    pub fn new(emit_interval: Duration) -> Self {
        let now = Instant::now();
        Self {
            emit_interval,
            window_start: now,
            window_bytes: 0,
            last_emit: now.checked_sub(emit_interval).unwrap_or(now),
            speed_bps: 0,
        }
    }

    /// 暂停恢复或切换下载源时重置采样窗口并清零瞬时速率。
    pub fn reset(&mut self) {
        let now = Instant::now();
        self.window_start = now;
        self.window_bytes = 0;
        self.speed_bps = 0;
    }

    /// 记录新到达的字节数；到达节流间隔时返回更新后的瞬时速率（否则返回 `None` 表示本次跳过推送）。
    pub fn on_bytes(&mut self, delta: u64) -> Option<u64> {
        self.window_bytes = self.window_bytes.saturating_add(delta);
        let now = Instant::now();
        let elapsed = now.duration_since(self.window_start).as_secs_f64();
        if elapsed >= 0.4 {
            self.speed_bps = (self.window_bytes as f64 / elapsed) as u64;
            self.window_bytes = 0;
            self.window_start = now;
        }
        if now.duration_since(self.last_emit) >= self.emit_interval {
            self.last_emit = now;
            if self.speed_bps == 0 && elapsed > 0.05 {
                self.speed_bps = (self.window_bytes as f64 / elapsed) as u64;
            }
            return Some(self.speed_bps);
        }
        None
    }

    /// 返回当前最近一次计算出的速率。
    pub fn current_speed(&self) -> u64 {
        self.speed_bps
    }
}
