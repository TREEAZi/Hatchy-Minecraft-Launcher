//! 并发下载任务运行期控制句柄（支持暂停 / 继续 / 取消）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::watch;

use crate::error::{CoreError, Result};

/// 下载运行状态标志。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    Running,
    Paused,
    Cancelled,
}

/// 跨协程共享的下载任务控制器。
#[derive(Debug, Clone)]
pub struct DownloadControl {
    tx: Arc<watch::Sender<ControlState>>,
    cancelled: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
}

impl Default for DownloadControl {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadControl {
    /// 创建一个处于运行态的新控制器。
    pub fn new() -> Self {
        let (tx, _) = watch::channel(ControlState::Running);
        Self {
            tx: Arc::new(tx),
            cancelled: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 暂停下载（已在传输的块完成后挂起，支持随时恢复）。
    pub fn pause(&self) {
        if !self.is_cancelled() {
            self.paused.store(true, Ordering::SeqCst);
            let _ = self.tx.send(ControlState::Paused);
        }
    }

    /// 恢复被暂停的下载任务。
    pub fn resume(&self) {
        if !self.is_cancelled() {
            self.paused.store(false, Ordering::SeqCst);
            let _ = self.tx.send(ControlState::Running);
        }
    }

    /// 取消下载（立即唤醒所有暂停协程并返回 `CoreError::Cancelled`）。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        let _ = self.tx.send(ControlState::Cancelled);
    }

    /// 查询是否已被取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// 查询是否处于暂停中。
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// 异步等待直到收到取消信号（供 `tokio::select!` 毫秒级中断网络请求或子进程）。
    pub async fn wait_cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.tx.subscribe();
        loop {
            if *rx.borrow_and_update() == ControlState::Cancelled || self.is_cancelled() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }

    /// 在受控上下文中执行异步 Future：收到取消信号时立即中断并返回 `CoreError::Cancelled`。
    pub async fn run_cancellable<T, F>(&self, fut: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        if self.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        tokio::select! {
            biased;
            () = self.wait_cancelled() => Err(CoreError::Cancelled),
            res = fut => res,
        }
    }

    /// 可被取消信号毫秒级中断的异步睡眠（用于重试退避等待）。
    pub async fn sleep_cancellable(&self, dur: std::time::Duration) -> Result<()> {
        if self.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        tokio::select! {
            biased;
            () = self.wait_cancelled() => Err(CoreError::Cancelled),
            () = tokio::time::sleep(dur) => Ok(()),
        }
    }

    /// 在下载检查点调用：若已取消立即报错，若已暂停则异步挂起直到恢复或取消。
    pub async fn checkpoint(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        if !self.is_paused() {
            return Ok(());
        }

        let mut rx = self.tx.subscribe();
        loop {
            let state = *rx.borrow_and_update();
            match state {
                ControlState::Running => return Ok(()),
                ControlState::Cancelled => return Err(CoreError::Cancelled),
                ControlState::Paused => {
                    if rx.changed().await.is_err() {
                        return Err(CoreError::Cancelled);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn download_control_pause_resume_and_cancel() {
        let ctrl = DownloadControl::new();
        assert!(ctrl.checkpoint().await.is_ok());

        ctrl.pause();
        assert!(ctrl.is_paused());

        let ctrl_resume = ctrl.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            ctrl_resume.resume();
        });
        assert!(ctrl.checkpoint().await.is_ok());

        ctrl.cancel();
        assert!(matches!(ctrl.checkpoint().await, Err(CoreError::Cancelled)));
    }
}
