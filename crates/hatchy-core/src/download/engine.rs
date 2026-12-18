//! 统一高并发异步下载引擎。
//!
//! 整合全项目所有文件与小资源下载能力：
//! - 单文件流式落盘（`.hatchy.part` RAII 守卫 + Range 断点续传 + `Accept-Encoding: identity` 防压缩错位 + Windows 原子重命名重试）
//! - 小文件安全内存下载（`max_bytes` 上限防 OOM + Hedged 阶梯竞速）
//! - 批量并发调度（LPT 大文件优先 + 全局/局部双信号量限流 + `FailFast` / `BestEffort` 双模式）
//! - 多算法边下边算校验（SHA1 / SHA-256 / SHA-512 / MD5）
//! - 毫秒级取消响应（`tokio::select!` 覆盖连接、响应头、流式读块与重试退避睡眠）与 HTTP 429 `Retry-After` 退避

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tracing::{debug, warn};

use crate::download::atomic::{PartFileGuard, atomic_rename_with_retry, part_file_path};
use crate::download::checksum::{
    Checksum, MultiHasher, verify_file_checksums, verify_file_integrity,
};
use crate::download::client::{
    DEFAULT_CHUNK_READ_TIMEOUT, DEFAULT_HEADER_TIMEOUT, build_http_client,
    global_download_semaphore,
};
use crate::download::control::DownloadControl;
use crate::download::event::DownloadEvent;
use crate::download::mirror::SourceStrategy;
use crate::download::progress::{SpeedTracker, TransferProgress};
use crate::error::{CoreError, Result};

/// 单次下载任务的传输与重试策略。
#[derive(Debug, Clone)]
pub struct TransferPolicy {
    /// 建立连接并获取响应头的最大等待时长（默认 15s）
    pub header_timeout: Duration,
    /// 流式读取时允许的最大无数据空闲时长（默认 15s）
    pub chunk_idle_timeout: Duration,
    /// 是否允许通过 `.hatchy.part` 执行 HTTP Range 断点续传（默认 true）
    pub allow_resume: bool,
    /// 命中这些 HTTP 状态码时立即跳过当前 URL 的剩余重试（例如 403/404）
    pub fail_fast_statuses: Vec<reqwest::StatusCode>,
    /// 是否解析并遵循服务端 HTTP 429 / 503 的 `Retry-After` 响应头（默认 true）
    pub honor_retry_after: bool,
    /// 退避基准毫秒数（指数退避，默认 300ms）
    pub base_backoff_ms: u64,
    /// 附加 HTTP 请求头
    pub extra_headers: Vec<(String, String)>,
}

impl Default for TransferPolicy {
    fn default() -> Self {
        Self {
            header_timeout: DEFAULT_HEADER_TIMEOUT,
            chunk_idle_timeout: DEFAULT_CHUNK_READ_TIMEOUT,
            allow_resume: true,
            fail_fast_statuses: Vec::new(),
            honor_retry_after: true,
            base_backoff_ms: 300,
            extra_headers: Vec::new(),
        }
    }
}

impl TransferPolicy {
    /// 为 403 / 404 等不可恢复状态码配置快速短路。
    pub fn with_fail_fast_statuses(mut self, statuses: Vec<reqwest::StatusCode>) -> Self {
        self.fail_fast_statuses = statuses;
        self
    }

    /// 禁用 Range 断点续传（适用于动态响应或不兼容 Range 的小资源）。
    pub fn without_resume(mut self) -> Self {
        self.allow_resume = false;
        self
    }

    /// 覆写响应头与空闲读超时。
    pub fn with_timeouts(mut self, header_timeout: Duration, chunk_idle_timeout: Duration) -> Self {
        self.header_timeout = header_timeout;
        self.chunk_idle_timeout = chunk_idle_timeout;
        self
    }

    /// 追加自定义 HTTP 请求头。
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

/// 单文件落盘下载请求。
#[derive(Debug, Clone)]
pub struct FileDownloadRequest {
    /// 可选业务标识（供批量容错模式快速定位对应任务）
    pub id: String,
    /// 用于日志与进度展示的友好名称
    pub name: String,
    /// 多源路由与回退策略
    pub source: SourceStrategy,
    /// 本地保存目标路径
    pub dest: PathBuf,
    /// 期望文件字节数（可选）
    pub expected_size: Option<u64>,
    /// 期望文件摘要列表（支持 SHA1 / SHA256 / SHA512 / MD5 任意组合）
    pub checksums: Vec<Checksum>,
    /// 本地目标已存在且校验完整时是否直接跳过（默认 true）
    pub skip_if_valid: bool,
    /// 传输、重试与超时策略
    pub policy: TransferPolicy,
}

impl FileDownloadRequest {
    /// 构造默认单文件下载请求。
    pub fn new(name: impl Into<String>, source: SourceStrategy, dest: PathBuf) -> Self {
        let name = name.into();
        Self {
            id: name.clone(),
            name,
            source,
            dest,
            expected_size: None,
            checksums: Vec::new(),
            skip_if_valid: true,
            policy: TransferPolicy::default(),
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = id.into();
        self
    }

    pub fn with_size(mut self, size: Option<u64>) -> Self {
        self.expected_size = size;
        self
    }

    pub fn with_checksum(mut self, checksum: Checksum) -> Self {
        self.checksums.push(checksum);
        self
    }

    pub fn with_checksums(mut self, checksums: Vec<Checksum>) -> Self {
        self.checksums = checksums;
        self
    }

    pub fn with_skip_if_valid(mut self, skip: bool) -> Self {
        self.skip_if_valid = skip;
        self
    }

    pub fn with_policy(mut self, policy: TransferPolicy) -> Self {
        self.policy = policy;
        self
    }
}

/// 小文件内存下载请求（强制指定 `max_bytes` 上限，严禁用于大体积 JAR/ZIP）。
#[derive(Debug, Clone)]
pub struct BytesDownloadRequest {
    /// 用于日志展示的名称
    pub name: String,
    /// 多源路由/竞速策略
    pub source: SourceStrategy,
    /// 允许读取的最大字节数（超出立即中止，防 OOM）
    pub max_bytes: usize,
    /// 可选摘要校验
    pub checksums: Vec<Checksum>,
    /// 传输策略
    pub policy: TransferPolicy,
}

impl BytesDownloadRequest {
    pub fn new(name: impl Into<String>, source: SourceStrategy, max_bytes: usize) -> Self {
        Self {
            name: name.into(),
            source,
            max_bytes: max_bytes.max(1),
            checksums: Vec::new(),
            policy: TransferPolicy::default().without_resume(),
        }
    }

    pub fn with_checksums(mut self, checksums: Vec<Checksum>) -> Self {
        self.checksums = checksums;
        self
    }

    pub fn with_policy(mut self, policy: TransferPolicy) -> Self {
        self.policy = policy;
        self
    }
}

/// 单文件下载结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDownloadOutcome {
    /// 本地文件已存在且完整性校验通过，直接跳过
    Skipped(u64),
    /// 通过网络流式下载并完成校验与原子落盘
    Downloaded(u64),
}

impl FileDownloadOutcome {
    pub const fn bytes(self) -> u64 {
        match self {
            Self::Skipped(b) | Self::Downloaded(b) => b,
        }
    }
}

/// 批量下载的失败处理模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BatchFailureMode {
    /// 任一文件最终失败则中止批次并返回错误（MC 版本补全、常规 Mod 安装）
    #[default]
    FailFast,
    /// 单文件失败不阻断其余文件，全部收集到 `BatchReport.failures`（CurseForge 整合包、批量图标）
    BestEffort,
}

/// 批量并发下载配置。
#[derive(Debug, Clone, Copy)]
pub struct BatchOptions {
    /// 本批次最大并发数（受全局并发上限共同约束）
    pub concurrency: usize,
    /// 失败处理模式
    pub failure_mode: BatchFailureMode,
    /// 是否启用 LPT（大文件优先）排序消除长尾等待
    pub largest_first: bool,
}

impl BatchOptions {
    pub fn new(concurrency: usize) -> Self {
        Self {
            concurrency: concurrency.max(1),
            failure_mode: BatchFailureMode::FailFast,
            largest_first: true,
        }
    }

    pub fn best_effort(mut self) -> Self {
        self.failure_mode = BatchFailureMode::BestEffort;
        self
    }

    pub fn with_largest_first(mut self, largest_first: bool) -> Self {
        self.largest_first = largest_first;
        self
    }
}

/// 批量 `BestEffort` 模式下单个失败任务的详细诊断。
#[derive(Debug)]
pub struct TaskFailure {
    pub request: FileDownloadRequest,
    pub status_code: Option<reqwest::StatusCode>,
    pub error: CoreError,
}

/// 批量并发下载汇总结果。
#[derive(Debug, Default)]
pub struct BatchReport {
    pub downloaded_files: usize,
    pub skipped_files: usize,
    pub total_bytes: u64,
    pub failures: Vec<TaskFailure>,
}

/// 核心统一异步下载引擎。
#[derive(Debug, Clone)]
pub struct DownloadEngine {
    client: reqwest::Client,
    global_semaphore: Arc<Semaphore>,
}

impl DownloadEngine {
    /// 获取复用全局连接池与代理配置的标准下载引擎。
    pub fn shared() -> Result<Self> {
        Ok(Self {
            client: build_http_client()?,
            global_semaphore: global_download_semaphore(),
        })
    }

    /// 使用指定 `reqwest::Client` 构造下载引擎（自动共享进程级全局并发信号量）。
    pub fn with_client(client: reqwest::Client) -> Self {
        Self {
            client,
            global_semaphore: global_download_semaphore(),
        }
    }

    /// 返回底层复用的 HTTP 客户端引用。
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// 下载单个文件至本地目标路径（支持校验跳过、多源回退、Range 续传、毫秒级取消与实时速率汇报）。
    pub async fn download_file(
        &self,
        req: &FileDownloadRequest,
        control: Option<&DownloadControl>,
        progress_tx: Option<&mpsc::UnboundedSender<TransferProgress>>,
    ) -> Result<FileDownloadOutcome> {
        let _global_permit = acquire_permit_cancellable(&self.global_semaphore, control).await?;
        match execute_single_file_task(&self.client, req, control, progress_tx, None).await {
            Ok(outcome) => Ok(outcome),
            Err(fail) => Err(fail.error),
        }
    }

    /// 下载小文件至内存字节数组（支持 `max_bytes` 防 OOM、多源回退与 `Hedged` 阶梯竞速）。
    pub async fn download_bytes(
        &self,
        req: &BytesDownloadRequest,
        control: Option<&DownloadControl>,
    ) -> Result<Vec<u8>> {
        if let Some(ctrl) = control {
            ctrl.checkpoint().await?;
        }
        let _global_permit = acquire_permit_cancellable(&self.global_semaphore, control).await?;

        let data = match &req.source {
            SourceStrategy::Hedged {
                primary,
                fallback,
                hedge_delay,
            } if primary != fallback => {
                download_bytes_hedged(&self.client, req, primary, fallback, *hedge_delay, control)
                    .await?
            }
            _ => download_bytes_sequential(&self.client, req, control).await?,
        };

        if !req.checksums.is_empty() {
            let mut hasher = MultiHasher::for_checksums(&req.checksums);
            hasher.update(&data);
            hasher.verify_all(&req.checksums)?;
        }

        Ok(data)
    }

    /// 并发执行一批文件下载任务（统一支持 `FailFast` 与 `BestEffort` 两种模式）。
    pub async fn download_batch(
        &self,
        mut requests: Vec<FileDownloadRequest>,
        options: BatchOptions,
        control: Option<DownloadControl>,
        event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<BatchReport> {
        if options.largest_first {
            requests.sort_by_key(|r| std::cmp::Reverse(r.expected_size.unwrap_or(0)));
        }

        let total_files = requests.len();
        let known_total_bytes: u64 = requests.iter().filter_map(|r| r.expected_size).sum();

        emit_event(
            &event_tx,
            DownloadEvent::Started {
                total_files,
                total_bytes: known_total_bytes,
            },
        );

        let local_sem = Arc::new(Semaphore::new(options.concurrency.max(1)));
        let global_sem = Arc::clone(&self.global_semaphore);
        let downloaded_count = Arc::new(AtomicUsize::new(0));
        let skipped_count = Arc::new(AtomicUsize::new(0));
        let total_bytes_counter = Arc::new(AtomicU64::new(0));

        let mut join_set = JoinSet::new();
        let mut dispatched_parts: Vec<PathBuf> = Vec::with_capacity(requests.len());
        let mut first_error: Option<CoreError> = None;
        let mut failures: Vec<TaskFailure> = Vec::new();

        for req in requests {
            if let Some(ctrl) = &control
                && let Err(err) = ctrl.checkpoint().await
            {
                first_error = Some(err);
                join_set.abort_all();
                break;
            }

            let local_permit = match acquire_permit_cancellable(&local_sem, control.as_ref()).await
            {
                Ok(p) => p,
                Err(err) => {
                    first_error = Some(err);
                    join_set.abort_all();
                    break;
                }
            };

            let global_permit =
                match acquire_permit_cancellable(&global_sem, control.as_ref()).await {
                    Ok(p) => p,
                    Err(err) => {
                        drop(local_permit);
                        first_error = Some(err);
                        join_set.abort_all();
                        break;
                    }
                };

            if let Some(ctrl) = &control
                && let Err(err) = ctrl.checkpoint().await
            {
                drop(global_permit);
                drop(local_permit);
                first_error = Some(err);
                join_set.abort_all();
                break;
            }

            dispatched_parts.push(part_file_path(&req.dest));

            let client = self.client.clone();
            let ctrl = control.clone();
            let tx = event_tx.clone();
            let dl_counter = Arc::clone(&downloaded_count);
            let skip_counter = Arc::clone(&skipped_count);
            let bytes_counter = Arc::clone(&total_bytes_counter);

            join_set.spawn(async move {
                let _local_permit = local_permit;
                let _global_permit = global_permit;
                match execute_single_file_task(&client, &req, ctrl.as_ref(), None, tx.as_ref())
                    .await
                {
                    Ok(FileDownloadOutcome::Skipped(bytes)) => {
                        skip_counter.fetch_add(1, Ordering::Relaxed);
                        bytes_counter.fetch_add(bytes, Ordering::Relaxed);
                        Ok(())
                    }
                    Ok(FileDownloadOutcome::Downloaded(bytes)) => {
                        dl_counter.fetch_add(1, Ordering::Relaxed);
                        bytes_counter.fetch_add(bytes, Ordering::Relaxed);
                        Ok(())
                    }
                    Err(detail) => Err((req, detail)),
                }
            });
        }

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err((req, detail))) => {
                    let is_cancelled = matches!(detail.error, CoreError::Cancelled);
                    if is_cancelled {
                        first_error = Some(CoreError::Cancelled);
                        join_set.abort_all();
                    } else if options.failure_mode == BatchFailureMode::BestEffort {
                        failures.push(TaskFailure {
                            request: req,
                            status_code: detail.status_code,
                            error: detail.error,
                        });
                    } else if first_error.is_none() {
                        first_error = Some(detail.error);
                    }
                }
                Err(join_err) => {
                    if !join_err.is_cancelled() && first_error.is_none() {
                        first_error = Some(CoreError::Download(format!(
                            "下载子任务异常中止: {join_err}"
                        )));
                    }
                }
            }
        }

        if let Some(err) = first_error {
            for part_path in dispatched_parts {
                if part_path.exists() {
                    let _ = tokio::fs::remove_file(&part_path).await;
                }
            }
            return Err(err);
        }

        let report = BatchReport {
            downloaded_files: downloaded_count.load(Ordering::Relaxed),
            skipped_files: skipped_count.load(Ordering::Relaxed),
            total_bytes: total_bytes_counter.load(Ordering::Relaxed),
            failures,
        };

        emit_event(
            &event_tx,
            DownloadEvent::Finished {
                downloaded_files: report.downloaded_files,
                skipped_files: report.skipped_files,
                total_bytes: report.total_bytes,
            },
        );

        Ok(report)
    }
}

struct SingleFailure {
    status_code: Option<reqwest::StatusCode>,
    error: CoreError,
}

impl SingleFailure {
    fn from_err(error: CoreError) -> Self {
        Self {
            status_code: None,
            error,
        }
    }
}

async fn acquire_permit_cancellable(
    sem: &Arc<Semaphore>,
    control: Option<&DownloadControl>,
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    let fut = async {
        sem.clone()
            .acquire_owned()
            .await
            .map_err(|e| CoreError::Download(format!("并发信号量已关闭: {e}")))
    };
    if let Some(ctrl) = control {
        ctrl.run_cancellable(fut).await
    } else {
        fut.await
    }
}

async fn run_timed_cancellable<T, F>(
    control: Option<&DownloadControl>,
    timeout: Duration,
    timeout_msg: String,
    fut: F,
) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, reqwest::Error>>,
{
    let timed = async {
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| CoreError::Download(timeout_msg))?
            .map_err(CoreError::Http)
    };
    if let Some(ctrl) = control {
        ctrl.run_cancellable(timed).await
    } else {
        timed.await
    }
}

async fn sleep_with_control(control: Option<&DownloadControl>, dur: Duration) -> Result<()> {
    if let Some(ctrl) = control {
        ctrl.sleep_cancellable(dur).await
    } else {
        tokio::time::sleep(dur).await;
        Ok(())
    }
}

fn parse_retry_after_capped(resp: &reqwest::Response) -> Option<Duration> {
    let raw = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    let secs = raw.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.clamp(1, 15)))
}

fn apply_extra_headers(
    mut req: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req
}

async fn execute_single_file_task(
    client: &reqwest::Client,
    req: &FileDownloadRequest,
    control: Option<&DownloadControl>,
    progress_tx: Option<&mpsc::UnboundedSender<TransferProgress>>,
    event_tx: Option<&mpsc::UnboundedSender<DownloadEvent>>,
) -> std::result::Result<FileDownloadOutcome, SingleFailure> {
    if let Some(ctrl) = control {
        ctrl.checkpoint().await.map_err(SingleFailure::from_err)?;
    }

    if req.skip_if_valid
        && verify_file_integrity(&req.dest, req.expected_size, &req.checksums)
            .await
            .map_err(SingleFailure::from_err)?
    {
        let bytes = req
            .expected_size
            .unwrap_or_else(|| std::fs::metadata(&req.dest).map(|m| m.len()).unwrap_or(0));
        if let Some(tx) = event_tx {
            let _ = tx.send(DownloadEvent::FileSkipped {
                name: req.name.clone(),
                path: req.dest.clone(),
                bytes,
            });
        }
        return Ok(FileDownloadOutcome::Skipped(bytes));
    }

    if let Some(parent) = req.dest.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| SingleFailure::from_err(CoreError::Io(e)))?;
    }

    let tmp_path = part_file_path(&req.dest);
    let mut part_guard = PartFileGuard::new(tmp_path.clone());

    let plan = req.source.attempt_plan();
    if plan.is_empty() {
        return Err(SingleFailure::from_err(CoreError::Download(format!(
            "文件 `{}` 未配置任何下载地址",
            req.name
        ))));
    }

    let mut last_error = String::new();
    let mut last_status: Option<reqwest::StatusCode> = None;
    let mut failed_fast_urls: Vec<String> = Vec::new();
    let mut prev_url: Option<String> = None;
    let mut retry_attempt: u32 = 0;

    for (idx, (source_idx, url)) in plan.iter().enumerate() {
        if failed_fast_urls.contains(url) {
            continue;
        }
        if let Some(ctrl) = control {
            ctrl.checkpoint().await.map_err(SingleFailure::from_err)?;
        }

        // 切换到全新镜像源且不满足 Range 续传前提时，保持或按需清理临时文件
        if let Some(prev) = prev_url.as_deref()
            && prev != url.as_str()
        {
            debug!(
                file = %req.name,
                source_idx,
                url = %url,
                "切换备用下载源继续尝试"
            );
        }
        prev_url = Some(url.clone());

        match stream_file_attempt(
            client,
            url,
            *source_idx,
            req,
            &tmp_path,
            control,
            progress_tx,
            event_tx,
        )
        .await
        {
            Ok(bytes) => {
                part_guard.disarm();
                if let Some(tx) = event_tx {
                    let _ = tx.send(DownloadEvent::FileCompleted {
                        name: req.name.clone(),
                        bytes,
                    });
                }
                return Ok(FileDownloadOutcome::Downloaded(bytes));
            }
            Err(AttemptError::Cancelled) => {
                return Err(SingleFailure::from_err(CoreError::Cancelled));
            }
            Err(AttemptError::Failed {
                error,
                status_code,
                retry_after,
                reset_part,
            }) => {
                last_error = error.to_string();
                if status_code.is_some() {
                    last_status = status_code;
                }
                if reset_part {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                }
                if let Some(code) = status_code
                    && req.policy.fail_fast_statuses.contains(&code)
                {
                    failed_fast_urls.push(url.clone());
                    continue;
                }

                // 若后续仍有未短路的可尝试条目，则退避后重试
                let has_more = plan[idx + 1..]
                    .iter()
                    .any(|(_, next_url)| !failed_fast_urls.contains(next_url));
                if has_more {
                    retry_attempt += 1;
                    warn!(
                        file = %req.name,
                        attempt = retry_attempt,
                        error = %last_error,
                        "下载失败，准备退避重试"
                    );
                    if let Some(tx) = event_tx {
                        let _ = tx.send(DownloadEvent::FileRetrying {
                            name: req.name.clone(),
                            attempt: retry_attempt,
                            error: last_error.clone(),
                        });
                    }
                    let backoff = retry_after.unwrap_or_else(|| {
                        let shift = (retry_attempt.saturating_sub(1)).min(3);
                        Duration::from_millis(
                            req.policy.base_backoff_ms.saturating_mul(1u64 << shift),
                        )
                    });
                    sleep_with_control(control, backoff)
                        .await
                        .map_err(SingleFailure::from_err)?;
                }
            }
        }
    }

    Err(SingleFailure {
        status_code: last_status,
        error: CoreError::Download(format!("文件 `{}` 下载失败: {}", req.name, last_error)),
    })
}

enum AttemptError {
    Cancelled,
    Failed {
        error: CoreError,
        status_code: Option<reqwest::StatusCode>,
        retry_after: Option<Duration>,
        reset_part: bool,
    },
}

#[allow(clippy::too_many_arguments)]
async fn stream_file_attempt(
    client: &reqwest::Client,
    url: &str,
    source_idx: usize,
    req: &FileDownloadRequest,
    tmp_path: &Path,
    control: Option<&DownloadControl>,
    progress_tx: Option<&mpsc::UnboundedSender<TransferProgress>>,
    event_tx: Option<&mpsc::UnboundedSender<DownloadEvent>>,
) -> std::result::Result<u64, AttemptError> {
    if let Some(ctrl) = control
        && ctrl.checkpoint().await.is_err()
    {
        return Err(AttemptError::Cancelled);
    }

    let existing_len = if req.policy.allow_resume {
        tokio::fs::metadata(tmp_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0)
    } else {
        0
    };
    let can_resume = req.policy.allow_resume
        && existing_len > 0
        && req
            .expected_size
            .is_none_or(|expected| existing_len < expected);

    // 显式关闭压缩编码（identity），避免 CDN 透明 gzip/brotli 导致 Content-Length 与 Range 字节偏移错位
    let mut http_req = client
        .get(url)
        .header(reqwest::header::ACCEPT_ENCODING, "identity");
    http_req = apply_extra_headers(http_req, &req.policy.extra_headers);
    if can_resume {
        http_req = http_req.header(reqwest::header::RANGE, format!("bytes={existing_len}-"));
    }

    let mut resp = match run_timed_cancellable(
        control,
        req.policy.header_timeout,
        format!(
            "连接或响应头超时（>{}s）",
            req.policy.header_timeout.as_secs()
        ),
        http_req.send(),
    )
    .await
    {
        Ok(r) => r,
        Err(CoreError::Cancelled) => return Err(AttemptError::Cancelled),
        Err(error) => {
            return Err(AttemptError::Failed {
                error,
                status_code: None,
                retry_after: None,
                reset_part: false,
            });
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let retry_after = if req.policy.honor_retry_after
            && (status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::SERVICE_UNAVAILABLE)
        {
            parse_retry_after_capped(&resp)
        } else {
            None
        };
        let reset_part = status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE;
        return Err(AttemptError::Failed {
            error: CoreError::Download(format!("HTTP {status}")),
            status_code: Some(status),
            retry_after,
            reset_part,
        });
    }

    let resumed = can_resume && status == reqwest::StatusCode::PARTIAL_CONTENT;
    let mut file = if resumed {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(tmp_path)
            .await
            .map_err(|e| AttemptError::Failed {
                error: CoreError::Io(e),
                status_code: None,
                retry_after: None,
                reset_part: true,
            })?
    } else {
        tokio::fs::File::create(tmp_path)
            .await
            .map_err(|e| AttemptError::Failed {
                error: CoreError::Io(e),
                status_code: None,
                retry_after: None,
                reset_part: true,
            })?
    };

    let total_bytes = resp
        .content_length()
        .filter(|&len| len > 0)
        .map(|len| {
            if resumed {
                len.saturating_add(existing_len)
            } else {
                len
            }
        })
        .or(req.expected_size);

    let mut hasher =
        (!resumed && !req.checksums.is_empty()).then(|| MultiHasher::for_checksums(&req.checksums));
    let mut written_bytes: u64 = if resumed { existing_len } else { 0 };
    let mut speed_tracker = SpeedTracker::new(Duration::from_millis(100));

    if let Some(ptx) = progress_tx {
        let _ = ptx.send(TransferProgress {
            downloaded: written_bytes,
            total: total_bytes,
            speed_bps: 0,
            source_index: source_idx,
            verifying: false,
        });
    }

    let stream_res: std::result::Result<(), AttemptError> = async {
        loop {
            if let Some(ctrl) = control {
                if ctrl.is_cancelled() {
                    return Err(AttemptError::Cancelled);
                }
                if ctrl.is_paused() {
                    if let Some(ptx) = progress_tx {
                        let _ = ptx.send(TransferProgress {
                            downloaded: written_bytes,
                            total: total_bytes,
                            speed_bps: 0,
                            source_index: source_idx,
                            verifying: false,
                        });
                    }
                    ctrl.checkpoint()
                        .await
                        .map_err(|_| AttemptError::Cancelled)?;
                    speed_tracker.reset();
                }
            }

            let chunk_opt = match run_timed_cancellable(
                control,
                req.policy.chunk_idle_timeout,
                format!(
                    "下载流超过 {} 秒无数据响应（节点卡死断流）",
                    req.policy.chunk_idle_timeout.as_secs()
                ),
                resp.chunk(),
            )
            .await
            {
                Ok(c) => c,
                Err(CoreError::Cancelled) => return Err(AttemptError::Cancelled),
                Err(error) => {
                    return Err(AttemptError::Failed {
                        error,
                        status_code: None,
                        retry_after: None,
                        reset_part: false,
                    });
                }
            };

            let Some(chunk) = chunk_opt else {
                break;
            };

            file.write_all(&chunk)
                .await
                .map_err(|e| AttemptError::Failed {
                    error: CoreError::Io(e),
                    status_code: None,
                    retry_after: None,
                    reset_part: true,
                })?;

            if let Some(h) = hasher.as_mut() {
                h.update(&chunk);
            }

            let len = chunk.len() as u64;
            written_bytes = written_bytes.saturating_add(len);

            if let Some(tx) = event_tx {
                let _ = tx.send(DownloadEvent::FileProgress {
                    name: req.name.clone(),
                    downloaded_delta: len,
                });
            }
            if let Some(ptx) = progress_tx
                && let Some(speed_bps) = speed_tracker.on_bytes(len)
            {
                let _ = ptx.send(TransferProgress {
                    downloaded: written_bytes,
                    total: total_bytes,
                    speed_bps,
                    source_index: source_idx,
                    verifying: false,
                });
            }
        }
        file.flush().await.map_err(|e| AttemptError::Failed {
            error: CoreError::Io(e),
            status_code: None,
            retry_after: None,
            reset_part: true,
        })?;
        Ok(())
    }
    .await;

    drop(file);
    stream_res?;

    if let Some(ptx) = progress_tx {
        let _ = ptx.send(TransferProgress {
            downloaded: written_bytes,
            total: total_bytes.or(Some(written_bytes)),
            speed_bps: 0,
            source_index: source_idx,
            verifying: true,
        });
    }

    if let Some(expected_size) = req.expected_size
        && written_bytes != expected_size
    {
        return Err(AttemptError::Failed {
            error: CoreError::Download(format!(
                "文件大小不匹配（期望 {expected_size} 字节，实际 {written_bytes} 字节）"
            )),
            status_code: None,
            retry_after: None,
            reset_part: true,
        });
    }

    if !req.checksums.is_empty() {
        let verify_res = if let Some(h) = hasher {
            h.verify_all(&req.checksums)
        } else {
            verify_file_checksums(tmp_path, &req.checksums).await
        };
        if let Err(error) = verify_res {
            return Err(AttemptError::Failed {
                error,
                status_code: None,
                retry_after: None,
                reset_part: true,
            });
        }
    }

    atomic_rename_with_retry(tmp_path, &req.dest)
        .await
        .map_err(|error| AttemptError::Failed {
            error,
            status_code: None,
            retry_after: None,
            reset_part: true,
        })?;

    Ok(written_bytes)
}

async fn fetch_single_bytes_once(
    client: &reqwest::Client,
    url: &str,
    req: &BytesDownloadRequest,
    control: Option<&DownloadControl>,
) -> std::result::Result<Vec<u8>, AttemptError> {
    if let Some(ctrl) = control
        && ctrl.checkpoint().await.is_err()
    {
        return Err(AttemptError::Cancelled);
    }

    let mut http_req = client.get(url);
    http_req = apply_extra_headers(http_req, &req.policy.extra_headers);

    let mut resp = match run_timed_cancellable(
        control,
        req.policy.header_timeout,
        format!(
            "连接或响应头超时（>{}s）",
            req.policy.header_timeout.as_secs()
        ),
        http_req.send(),
    )
    .await
    {
        Ok(r) => r,
        Err(CoreError::Cancelled) => return Err(AttemptError::Cancelled),
        Err(error) => {
            return Err(AttemptError::Failed {
                error,
                status_code: None,
                retry_after: None,
                reset_part: false,
            });
        }
    };

    let status = resp.status();
    if !status.is_success() {
        let retry_after = if req.policy.honor_retry_after
            && (status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::SERVICE_UNAVAILABLE)
        {
            parse_retry_after_capped(&resp)
        } else {
            None
        };
        return Err(AttemptError::Failed {
            error: CoreError::Download(format!("HTTP {status}")),
            status_code: Some(status),
            retry_after,
            reset_part: false,
        });
    }

    if let Some(len) = resp.content_length()
        && len as usize > req.max_bytes
    {
        return Err(AttemptError::Failed {
            error: CoreError::Download(format!(
                "响应体积 ({len} 字节) 超出安全上限 ({} 字节)",
                req.max_bytes
            )),
            status_code: None,
            retry_after: None,
            reset_part: false,
        });
    }

    let mut buf = Vec::with_capacity(
        resp.content_length()
            .map(|l| (l as usize).min(req.max_bytes))
            .unwrap_or(0),
    );

    loop {
        let chunk_opt = match run_timed_cancellable(
            control,
            req.policy.chunk_idle_timeout,
            format!(
                "读取响应流超时（>{}s）",
                req.policy.chunk_idle_timeout.as_secs()
            ),
            resp.chunk(),
        )
        .await
        {
            Ok(c) => c,
            Err(CoreError::Cancelled) => return Err(AttemptError::Cancelled),
            Err(error) => {
                return Err(AttemptError::Failed {
                    error,
                    status_code: None,
                    retry_after: None,
                    reset_part: false,
                });
            }
        };
        let Some(chunk) = chunk_opt else {
            break;
        };
        if buf.len().saturating_add(chunk.len()) > req.max_bytes {
            return Err(AttemptError::Failed {
                error: CoreError::Download(format!(
                    "响应体大小超出安全上限（>{} 字节）",
                    req.max_bytes
                )),
                status_code: None,
                retry_after: None,
                reset_part: false,
            });
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

async fn download_bytes_sequential(
    client: &reqwest::Client,
    req: &BytesDownloadRequest,
    control: Option<&DownloadControl>,
) -> Result<Vec<u8>> {
    let plan = req.source.attempt_plan();
    if plan.is_empty() {
        return Err(CoreError::Download(format!(
            "`{}` 未配置任何下载地址",
            req.name
        )));
    }

    let mut last_error = String::new();
    let mut failed_fast_urls: Vec<String> = Vec::new();
    let mut retry_attempt: u32 = 0;

    for (idx, (_, url)) in plan.iter().enumerate() {
        if failed_fast_urls.contains(url) {
            continue;
        }
        match fetch_single_bytes_once(client, url, req, control).await {
            Ok(bytes) => return Ok(bytes),
            Err(AttemptError::Cancelled) => return Err(CoreError::Cancelled),
            Err(AttemptError::Failed {
                error,
                status_code,
                retry_after,
                ..
            }) => {
                last_error = error.to_string();
                if let Some(code) = status_code
                    && req.policy.fail_fast_statuses.contains(&code)
                {
                    failed_fast_urls.push(url.clone());
                    continue;
                }
                let has_more = plan[idx + 1..]
                    .iter()
                    .any(|(_, next_url)| !failed_fast_urls.contains(next_url));
                if has_more {
                    retry_attempt += 1;
                    let backoff = retry_after.unwrap_or_else(|| {
                        let shift = (retry_attempt.saturating_sub(1)).min(3);
                        Duration::from_millis(
                            req.policy.base_backoff_ms.saturating_mul(1u64 << shift),
                        )
                    });
                    sleep_with_control(control, backoff).await?;
                }
            }
        }
    }

    Err(CoreError::Download(format!(
        "`{}` 下载失败: {}",
        req.name, last_error
    )))
}

async fn download_bytes_hedged(
    client: &reqwest::Client,
    req: &BytesDownloadRequest,
    primary_url: &str,
    fallback_url: &str,
    hedge_delay: Duration,
    control: Option<&DownloadControl>,
) -> Result<Vec<u8>> {
    let primary_fut = fetch_single_bytes_once(client, primary_url, req, control);
    tokio::pin!(primary_fut);

    if !hedge_delay.is_zero() {
        tokio::select! {
            res = &mut primary_fut => {
                match res {
                    Ok(bytes) => return Ok(bytes),
                    Err(AttemptError::Cancelled) => return Err(CoreError::Cancelled),
                    Err(AttemptError::Failed { error: p_err, .. }) => {
                        return match fetch_single_bytes_once(client, fallback_url, req, control).await {
                            Ok(bytes) => Ok(bytes),
                            Err(AttemptError::Cancelled) => Err(CoreError::Cancelled),
                            Err(AttemptError::Failed { .. }) => Err(p_err),
                        };
                    }
                }
            }
            () = tokio::time::sleep(hedge_delay) => {}
        }
    }

    let fallback_fut = fetch_single_bytes_once(client, fallback_url, req, control);
    tokio::pin!(fallback_fut);

    enum FirstDone {
        Primary(std::result::Result<Vec<u8>, AttemptError>),
        Fallback(std::result::Result<Vec<u8>, AttemptError>),
    }

    let first = tokio::select! {
        res = &mut primary_fut => FirstDone::Primary(res),
        res = &mut fallback_fut => FirstDone::Fallback(res),
    };

    match first {
        FirstDone::Primary(Ok(bytes)) | FirstDone::Fallback(Ok(bytes)) => Ok(bytes),
        FirstDone::Primary(Err(AttemptError::Cancelled))
        | FirstDone::Fallback(Err(AttemptError::Cancelled)) => Err(CoreError::Cancelled),
        FirstDone::Primary(Err(AttemptError::Failed { error: p_err, .. })) => {
            match fallback_fut.await {
                Ok(bytes) => Ok(bytes),
                Err(AttemptError::Cancelled) => Err(CoreError::Cancelled),
                Err(AttemptError::Failed { .. }) => Err(p_err),
            }
        }
        FirstDone::Fallback(Err(AttemptError::Failed { error: f_err, .. })) => {
            match primary_fut.await {
                Ok(bytes) => Ok(bytes),
                Err(AttemptError::Cancelled) => Err(CoreError::Cancelled),
                Err(AttemptError::Failed { .. }) => Err(f_err),
            }
        }
    }
}

fn emit_event(tx: &Option<mpsc::UnboundedSender<DownloadEvent>>, event: DownloadEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::download::checksum::compute_bytes_sha256;

    async fn spawn_http_mock(
        handler: impl Fn(String) -> Vec<u8> + Send + Sync + 'static,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req_text = String::from_utf8_lossy(&buf[..n]).to_string();
                    let resp = h(req_text);
                    let _ = stream.write_all(&resp).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn engine_downloads_verifies_sha256_and_supports_best_effort_fail_fast_403() {
        let payload = b"hello-hatchy-unified-engine-payload".to_vec();
        let payload_clone = payload.clone();
        let (addr, server) = spawn_http_mock(move |req| {
            let first_line = req.lines().next().unwrap_or("");
            if first_line.contains("/ok.bin") {
                let mut out = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload_clone.len()
                )
                .into_bytes();
                out.extend_from_slice(&payload_clone);
                out
            } else {
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nforbidden"
                    .to_vec()
            }
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let engine = DownloadEngine::with_client(client);

        let ok_dest = tmp.path().join("ok.bin");
        let bad_dest = tmp.path().join("restricted.bin");

        let ok_req = FileDownloadRequest::new(
            "ok.bin",
            SourceStrategy::direct(format!("http://{addr}/ok.bin")),
            ok_dest.clone(),
        )
        .with_size(Some(payload.len() as u64))
        .with_checksum(Checksum::Sha256(compute_bytes_sha256(&payload)));

        let bad_req = FileDownloadRequest::new(
            "restricted.bin",
            SourceStrategy::sequential(vec![format!("http://{addr}/denied.bin")], 2),
            bad_dest.clone(),
        )
        .with_policy(TransferPolicy::default().with_fail_fast_statuses(vec![
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
        ]));

        let report = engine
            .download_batch(
                vec![ok_req, bad_req],
                BatchOptions::new(4).best_effort(),
                None,
                None,
            )
            .await
            .unwrap();

        assert_eq!(report.downloaded_files, 1);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(
            report.failures[0].status_code,
            Some(reqwest::StatusCode::FORBIDDEN)
        );
        assert_eq!(tokio::fs::read(&ok_dest).await.unwrap(), payload);
        assert!(!bad_dest.exists());

        server.abort();
    }

    #[tokio::test]
    async fn engine_cancels_hanging_stream_within_milliseconds() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\npartial")
                    .await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("hang.bin");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let engine = DownloadEngine::with_client(client);
        let control = DownloadControl::new();

        let ctrl_cancel = control.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            ctrl_cancel.cancel();
        });

        let start = std::time::Instant::now();
        let req = FileDownloadRequest::new(
            "hang.bin",
            SourceStrategy::direct(format!("http://{addr}/hang")),
            dest.clone(),
        );
        let res = engine.download_file(&req, Some(&control), None).await;
        let elapsed = start.elapsed();

        assert!(matches!(res, Err(CoreError::Cancelled)));
        assert!(
            elapsed < Duration::from_secs(2),
            "取消应毫秒级中断挂起流，实际耗时 {elapsed:?}"
        );
        assert!(
            !part_file_path(&dest).exists(),
            "取消后应立即清理 .hatchy.part 临时文件"
        );

        server.abort();
    }

    #[tokio::test]
    async fn engine_download_bytes_enforces_max_bytes_limit() {
        let (addr, server) = spawn_http_mock(move |_| {
            let body = vec![b'X'; 4096];
            let mut out = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            out.extend_from_slice(&body);
            out
        })
        .await;

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let engine = DownloadEngine::with_client(client);
        let req = BytesDownloadRequest::new(
            "too-big",
            SourceStrategy::Direct {
                url: format!("http://{addr}/big"),
                max_retries: 0,
            },
            1024,
        );
        let err = engine.download_bytes(&req, None).await.unwrap_err();
        assert!(err.to_string().contains("安全上限"));

        server.abort();
    }
}
