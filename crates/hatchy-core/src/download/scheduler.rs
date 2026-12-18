//! 并发下载调度器兼容入口（底层已完全委托给统一核心引擎 [`crate::download::engine::DownloadEngine`]）。

use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::download::checksum::Checksum;
use crate::download::control::DownloadControl;
use crate::download::engine::{BatchOptions, DownloadEngine, FileDownloadRequest};
use crate::download::event::DownloadEvent;
use crate::download::mirror::SourceStrategy;
use crate::error::Result;

pub use crate::download::atomic::part_file_path;
pub use crate::download::client::{
    build_http_client, build_http_client_with_proxy, get_global_http_proxy, set_global_http_proxy,
    test_http_proxy, validate_proxy_url,
};

/// 单个待下载文件任务描述（向后兼容结构，内部自动转为 [`FileDownloadRequest`]）。
#[derive(Debug, Clone)]
pub struct DownloadTask {
    /// 用于展示与日志的友好名称
    pub name: String,
    /// 主下载地址（通常已由 `DownloadSource` 改写）
    pub url: String,
    /// 可选兜底地址（主镜像失败后自动切换，例如官方源）
    pub fallback_url: Option<String>,
    /// 本地保存目标路径
    pub dest: PathBuf,
    /// 期望的 SHA1 摘要（十六进制小写）
    pub sha1: Option<String>,
    /// 期望的文件字节数
    pub size: Option<u64>,
}

/// 下载批次执行结果汇总。
#[derive(Debug, Clone, Copy, Default)]
pub struct DownloadSummary {
    /// 本次实际网络下载完成的文件数
    pub downloaded_files: usize,
    /// 本地已存在且校验完整跳过的文件数
    pub skipped_files: usize,
    /// 全部文件累计字节数
    pub total_bytes: u64,
}

/// 高并发下载调度器（基于 [`DownloadEngine`] 的薄包装）。
#[derive(Debug, Clone)]
pub struct DownloadScheduler {
    engine: DownloadEngine,
    concurrency: usize,
    max_retries: u32,
    control: Option<DownloadControl>,
}

impl DownloadScheduler {
    /// 构造下载调度器（并发数至少为 1，默认重试 3 次）。
    pub fn new(client: reqwest::Client, concurrency: usize) -> Self {
        Self {
            engine: DownloadEngine::with_client(client),
            concurrency: concurrency.max(1),
            max_retries: 3,
            control: None,
        }
    }

    /// 设置最大重试次数。
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// 绑定暂停 / 继续 / 取消控制器。
    pub fn with_control(mut self, control: Option<DownloadControl>) -> Self {
        self.control = control;
        self
    }

    /// 并发执行一批下载任务，并通过可选通道推送结构化进度事件。
    pub async fn run(
        &self,
        tasks: Vec<DownloadTask>,
        event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<DownloadSummary> {
        let max_retries = self.max_retries;
        let requests: Vec<FileDownloadRequest> = tasks
            .into_iter()
            .map(|t| {
                let mut req = FileDownloadRequest::new(
                    t.name,
                    SourceStrategy::with_optional_fallback(t.url, t.fallback_url, max_retries),
                    t.dest,
                )
                .with_size(t.size);
                if let Some(sha1) = t.sha1.filter(|s| !s.trim().is_empty()) {
                    req = req.with_checksum(Checksum::Sha1(sha1));
                }
                req
            })
            .collect();

        let report = self
            .engine
            .download_batch(
                requests,
                BatchOptions::new(self.concurrency),
                self.control.clone(),
                event_tx,
            )
            .await?;

        Ok(DownloadSummary {
            downloaded_files: report.downloaded_files,
            skipped_files: report.skipped_files,
            total_bytes: report.total_bytes,
        })
    }
}

/// 按体积降序排列下载任务（大文件先发车，小文件填缝隙，消除长尾等待）。
pub fn sort_tasks_largest_first(tasks: &mut [DownloadTask]) {
    tasks.sort_by_key(|t| std::cmp::Reverse(t.size.unwrap_or(0)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_tasks_places_large_files_first() {
        let mk = |name: &str, size: Option<u64>| DownloadTask {
            name: name.into(),
            url: String::new(),
            fallback_url: None,
            dest: PathBuf::from(name),
            sha1: None,
            size,
        };
        let mut tasks = vec![
            mk("small.json", Some(1_024)),
            mk("unknown.bin", None),
            mk("music.ogg", Some(9_500_000)),
            mk("client.jar", Some(26_000_000)),
        ];
        sort_tasks_largest_first(&mut tasks);
        assert_eq!(tasks[0].name, "client.jar");
        assert_eq!(tasks[1].name, "music.ogg");
        assert_eq!(tasks[2].name, "small.json");
        assert_eq!(tasks[3].name, "unknown.bin");
    }
}
