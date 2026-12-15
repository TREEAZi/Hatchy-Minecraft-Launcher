//! 基于 `reqwest` + `tokio::sync::Semaphore` 的高并发异步下载调度器。
//!
//! 特性：
//! - 复用全局 HTTP 连接池，规范携带 `User-Agent: Hatchy/<version>`
//! - 文件已存在且 SHA1/大小完整时自动跳过
//! - 下载至 `.part` 临时文件并边写边算 SHA1，校验通过后原子落盘
//! - 支持运行时 **暂停 / 继续** 与 **取消**（取消时自动清理 `.part` 临时文件）
//! - 指数退避重试 + 可选镜像失败回退官方源

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tracing::{debug, warn};

/// 建立连接与获取响应头（含镜像 302 跳转）的最大等待时长。
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
/// 流式下载时允许的最长无数据空闲间隔（超过即判定节点卡死断流，快速切换重试）。
const CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(15);

use crate::core_version;
use crate::download::control::DownloadControl;
use crate::download::event::DownloadEvent;
use crate::download::verify::{hex_lower, is_file_valid};
use crate::error::{CoreError, Result};

type SharedHttpClientCache = RwLock<Option<(Option<String>, reqwest::Client)>>;

/// 进程级全局 HTTP/HTTPS 代理配置槽位（由 UI 启动与设置保存时统一写入）。
static GLOBAL_HTTP_PROXY: OnceLock<RwLock<Option<String>>> = OnceLock::new();
/// 进程级共享 HTTP 客户端缓存（键为当前生效代理，代理变更时自动失效重建，避免重复建连接池与 TLS 握手）。
static SHARED_HTTP_CLIENT: OnceLock<SharedHttpClientCache> = OnceLock::new();

fn proxy_slot() -> &'static RwLock<Option<String>> {
    GLOBAL_HTTP_PROXY.get_or_init(|| RwLock::new(None))
}

fn shared_client_slot() -> &'static SharedHttpClientCache {
    SHARED_HTTP_CLIENT.get_or_init(|| RwLock::new(None))
}

/// 校验并规范化用户输入的代理地址。
///
/// 当前离线构建内置标准 HTTP/HTTPS 代理（兼容 Clash / Mihomo / v2rayN 混合 HTTP 端口，如 `http://127.0.0.1:7890`）。
pub fn validate_proxy_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Config("代理地址不能为空".into()));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("socks5://")
        || lower.starts_with("socks5h://")
        || lower.starts_with("socks4://")
    {
        return Err(CoreError::Config(
            "当前离线构建版本内置 HTTP/HTTPS 代理，请填写本地代理工具的 HTTP 混合端口（例如 http://127.0.0.1:7890）"
                .into(),
        ));
    }
    let normalized = if lower.starts_with("http://") || lower.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    reqwest::Proxy::all(&normalized)
        .map_err(|e| CoreError::Config(format!("无效的代理地址 `{normalized}`: {e}")))?;
    Ok(normalized)
}

/// 更新全局 HTTP/HTTPS 代理配置（传入 `None` 或空串则恢复直连），并自动失效旧连接池缓存。
pub fn set_global_http_proxy(proxy: Option<String>) -> Result<()> {
    let normalized = match proxy.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_proxy_url(raw)?),
        None => None,
    };
    if let Ok(mut guard) = proxy_slot().write()
        && *guard != normalized
    {
        *guard = normalized;
        if let Ok(mut client_guard) = shared_client_slot().write() {
            *client_guard = None;
        }
    }
    Ok(())
}

/// 读取当前生效的全局代理地址。
pub fn get_global_http_proxy() -> Option<String> {
    proxy_slot().read().ok().and_then(|g| g.clone())
}

/// 获取复用全局连接池的标准 Hatchy HTTP 客户端（自动注入已配置的全局网络代理；代理不变时零开销复用）。
pub fn build_http_client() -> Result<reqwest::Client> {
    let current_proxy = get_global_http_proxy();
    if let Ok(guard) = shared_client_slot().read()
        && let Some((cached_proxy, client)) = guard.as_ref()
        && *cached_proxy == current_proxy
    {
        return Ok(client.clone());
    }

    let client = build_http_client_with_proxy(current_proxy.as_deref())?;
    if let Ok(mut guard) = shared_client_slot().write() {
        *guard = Some((current_proxy, client.clone()));
    }
    Ok(client)
}

/// 按指定代理地址构造标准 Hatchy HTTP 客户端（`None` 表示直连）。
///
/// 采用「短连接超时 + 15 秒流式空闲读超时 + 无硬总时长上限」策略：
/// - 节点卡死或半开连接会在 15 秒内迅速失败重试，绝不干等 120 秒；
/// - 大文件（音乐 `.ogg` / `client.jar` / JRE）只要持续有数据流入就不会被总超时误杀。
pub fn build_http_client_with_proxy(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let user_agent = format!("Hatchy/{}", core_version());
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent)
        .gzip(true)
        .brotli(true)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(CHUNK_READ_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(15))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(64);
    if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let normalized = validate_proxy_url(raw)?;
        builder = builder.proxy(reqwest::Proxy::all(&normalized)?);
    }
    let client = builder.build()?;
    Ok(client)
}

/// 测试指定代理（或当前直连网络）的连通性，成功时返回往返耗时（毫秒）。
pub async fn test_http_proxy(proxy_url: Option<&str>) -> Result<u128> {
    let client = build_http_client_with_proxy(proxy_url)?;
    let start = Instant::now();
    client
        .get("https://api.modrinth.com/v2")
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?;
    Ok(start.elapsed().as_millis())
}

/// 计算目标下载文件对应的临时 `.hatchy.part` 路径。
pub fn part_file_path(dest: &Path) -> PathBuf {
    let mut tmp_name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    tmp_name.push(".hatchy.part");
    dest.with_file_name(tmp_name)
}

/// 临时 `.hatchy.part` 文件 RAII 自动清理守卫。
///
/// 在 `download_and_verify` 中先于文件句柄声明，确保即使协程被 `JoinSet::abort_all()`
/// 强行中断，也会按 Rust 逆序 Drop 规则**先关闭文件句柄，再删除磁盘上的临时文件**。
struct PartFileGuard {
    path: PathBuf,
    active: bool,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 单个待下载文件任务描述。
#[derive(Debug, Clone)]
pub struct DownloadTask {
    /// 用于展示与日志的友好名称
    pub name: String,
    /// 主下载地址（通常已由 `DownloadSource` 改写）
    pub url: String,
    /// 可选兜底地址（主镜像失败最后一次重试时自动切换，例如官方源）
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

/// 高并发下载调度器。
#[derive(Debug, Clone)]
pub struct DownloadScheduler {
    client: reqwest::Client,
    concurrency: usize,
    max_retries: u32,
    control: Option<DownloadControl>,
}

impl DownloadScheduler {
    /// 构造下载调度器（并发数至少为 1，默认重试 3 次）。
    pub fn new(client: reqwest::Client, concurrency: usize) -> Self {
        Self {
            client,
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
        mut tasks: Vec<DownloadTask>,
        event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
    ) -> Result<DownloadSummary> {
        // LPT（最长任务优先）调度：按文件体积降序排列，让大体积 client.jar / 背景音乐 .ogg 最先起跑，
        // 避免海量小文件下完后在末尾长尾干等大文件。
        sort_tasks_largest_first(&mut tasks);

        let total_files = tasks.len();
        let known_total_bytes: u64 = tasks.iter().filter_map(|t| t.size).sum();

        emit(
            &event_tx,
            DownloadEvent::Started {
                total_files,
                total_bytes: known_total_bytes,
            },
        );

        let semaphore = Arc::new(Semaphore::new(self.concurrency));
        let downloaded_count = Arc::new(AtomicUsize::new(0));
        let skipped_count = Arc::new(AtomicUsize::new(0));
        let total_bytes_counter = Arc::new(AtomicU64::new(0));

        let mut join_set = JoinSet::new();
        let mut dispatched_parts: Vec<PathBuf> = Vec::with_capacity(tasks.len());
        let mut first_error: Option<CoreError> = None;

        for task in tasks {
            if let Some(ctrl) = &self.control
                && let Err(err) = ctrl.checkpoint().await
            {
                first_error = Some(err);
                join_set.abort_all();
                break;
            }

            let permit = match semaphore.clone().acquire_owned().await {
                Ok(p) => p,
                Err(e) => {
                    first_error = Some(CoreError::Download(format!("并发信号量已关闭: {e}")));
                    join_set.abort_all();
                    break;
                }
            };

            if let Some(ctrl) = &self.control
                && let Err(err) = ctrl.checkpoint().await
            {
                drop(permit);
                first_error = Some(err);
                join_set.abort_all();
                break;
            }

            dispatched_parts.push(part_file_path(&task.dest));

            let client = self.client.clone();
            let max_retries = self.max_retries;
            let control = self.control.clone();
            let tx = event_tx.clone();
            let dl_counter = downloaded_count.clone();
            let skip_counter = skipped_count.clone();
            let bytes_counter = total_bytes_counter.clone();

            join_set.spawn(async move {
                let _permit = permit;
                let res =
                    execute_single_task(&client, &task, max_retries, control.as_ref(), &tx).await?;
                match res {
                    TaskOutcome::Skipped(bytes) => {
                        skip_counter.fetch_add(1, Ordering::Relaxed);
                        bytes_counter.fetch_add(bytes, Ordering::Relaxed);
                    }
                    TaskOutcome::Downloaded(bytes) => {
                        dl_counter.fetch_add(1, Ordering::Relaxed);
                        bytes_counter.fetch_add(bytes, Ordering::Relaxed);
                    }
                }
                Ok::<(), CoreError>(())
            });
        }

        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    let is_cancelled = matches!(err, CoreError::Cancelled);
                    if first_error.is_none() || is_cancelled {
                        first_error = Some(err);
                    }
                    if is_cancelled {
                        join_set.abort_all();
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
            // 此时 JoinSet 中所有被中止的协程已完全退出且文件句柄已关闭，补扫清理全部临时 .part 文件
            for part_path in dispatched_parts {
                if part_path.exists() {
                    let _ = tokio::fs::remove_file(&part_path).await;
                }
            }
            return Err(err);
        }

        let summary = DownloadSummary {
            downloaded_files: downloaded_count.load(Ordering::Relaxed),
            skipped_files: skipped_count.load(Ordering::Relaxed),
            total_bytes: total_bytes_counter.load(Ordering::Relaxed),
        };

        emit(
            &event_tx,
            DownloadEvent::Finished {
                downloaded_files: summary.downloaded_files,
                skipped_files: summary.skipped_files,
                total_bytes: summary.total_bytes,
            },
        );

        Ok(summary)
    }
}

enum TaskOutcome {
    Skipped(u64),
    Downloaded(u64),
}

async fn execute_single_task(
    client: &reqwest::Client,
    task: &DownloadTask,
    max_retries: u32,
    control: Option<&DownloadControl>,
    tx: &Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<TaskOutcome> {
    if let Some(ctrl) = control {
        ctrl.checkpoint().await?;
    }

    if is_file_valid(&task.dest, task.sha1.as_deref(), task.size).await? {
        let bytes = task
            .size
            .unwrap_or_else(|| std::fs::metadata(&task.dest).map(|m| m.len()).unwrap_or(0));
        emit(
            tx,
            DownloadEvent::FileSkipped {
                name: task.name.clone(),
                path: task.dest.clone(),
                bytes,
            },
        );
        return Ok(TaskOutcome::Skipped(bytes));
    }

    if let Some(parent) = task.dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let tmp_path = part_file_path(&task.dest);
    // 整个单文件重试周期由同一个 RAII 守卫托管：重试时复用 .hatchy.part 执行 HTTP Range 断点续传，
    // 一旦最终失败或协程被取消 abort，自动删除临时文件绝不残留。
    let mut part_guard = PartFileGuard::new(tmp_path.clone());

    let mut last_error = String::new();
    for attempt in 0..=max_retries {
        if let Some(ctrl) = control {
            ctrl.checkpoint().await?;
        }

        // 前两次尝试主镜像源（BMCLAPI 重试会自动重分配新节点），从第 2 次重试起提早回退官方源兜底
        let use_fallback = attempt >= 2.min(max_retries)
            && task
                .fallback_url
                .as_deref()
                .is_some_and(|fb| fb != task.url.as_str());
        let url = if use_fallback {
            let fb = task.fallback_url.as_deref().unwrap_or(task.url.as_str());
            debug!(file = %task.name, fallback = %fb, attempt, "镜像源连续失败，提前回退官方源");
            fb
        } else {
            task.url.as_str()
        };

        match download_and_verify(client, url, task, &tmp_path, control, tx).await {
            Ok(bytes) => {
                part_guard.disarm();
                emit(
                    tx,
                    DownloadEvent::FileCompleted {
                        name: task.name.clone(),
                        bytes,
                    },
                );
                return Ok(TaskOutcome::Downloaded(bytes));
            }
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(err) => {
                last_error = err.to_string();
                // 若是校验不匹配或服务端返回 416 Range 异常，删除临时文件从头下载；普通网络断流则保留以便 Range 续传
                if last_error.contains("SHA1")
                    || last_error.contains("文件大小不匹配")
                    || last_error.contains("416")
                {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                }
                if attempt < max_retries {
                    let retry_num = attempt + 1;
                    warn!(
                        file = %task.name,
                        attempt = retry_num,
                        error = %last_error,
                        "下载失败，准备快速退避重试"
                    );
                    emit(
                        tx,
                        DownloadEvent::FileRetrying {
                            name: task.name.clone(),
                            attempt: retry_num,
                            error: last_error.clone(),
                        },
                    );
                    let backoff_ms = 300u64.saturating_mul(1u64 << attempt.min(3));
                    tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                }
            }
        }
    }

    Err(CoreError::Download(format!(
        "文件 `{}` 在重试 {} 次后仍下载失败: {}",
        task.name, max_retries, last_error
    )))
}

/// 按体积降序排列下载任务（大文件先发车，小文件填缝隙，消除长尾等待）。
pub fn sort_tasks_largest_first(tasks: &mut [DownloadTask]) {
    tasks.sort_by_key(|t| std::cmp::Reverse(t.size.unwrap_or(0)));
}

async fn download_and_verify(
    client: &reqwest::Client,
    url: &str,
    task: &DownloadTask,
    tmp_path: &Path,
    control: Option<&DownloadControl>,
    tx: &Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<u64> {
    if let Some(ctrl) = control {
        ctrl.checkpoint().await?;
    }

    // 检查是否可从已有的 .hatchy.part 临时文件执行 HTTP Range 断点续传
    let existing_len = tokio::fs::metadata(tmp_path)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let can_resume = existing_len > 0 && task.size.is_none_or(|expected| existing_len < expected);

    let mut req = client.get(url);
    if can_resume {
        req = req.header(reqwest::header::RANGE, format!("bytes={existing_len}-"));
    }

    let mut resp = tokio::time::timeout(HEADER_TIMEOUT, req.send())
        .await
        .map_err(|_| {
            CoreError::Download(format!(
                "连接或响应头超时（>{}s）",
                HEADER_TIMEOUT.as_secs()
            ))
        })??
        .error_for_status()?;

    let resumed = can_resume && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let mut file = if resumed {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(tmp_path)
            .await?
    } else {
        tokio::fs::File::create(tmp_path).await?
    };

    let mut hasher = (!resumed).then(Sha1::new);
    let mut written_bytes: u64 = if resumed { existing_len } else { 0 };

    let stream_result: Result<()> = async {
        loop {
            if let Some(ctrl) = control {
                ctrl.checkpoint().await?;
            }
            let chunk_opt = tokio::time::timeout(CHUNK_READ_TIMEOUT, resp.chunk())
                .await
                .map_err(|_| {
                    CoreError::Download(format!(
                        "下载流超过 {} 秒无数据响应（节点卡死断流）",
                        CHUNK_READ_TIMEOUT.as_secs()
                    ))
                })??;
            let Some(chunk) = chunk_opt else {
                break;
            };
            file.write_all(&chunk).await?;
            if let Some(h) = hasher.as_mut() {
                h.update(&chunk);
            }
            let len = chunk.len() as u64;
            written_bytes += len;
            emit(
                tx,
                DownloadEvent::FileProgress {
                    name: task.name.clone(),
                    downloaded_delta: len,
                },
            );
        }
        file.flush().await?;
        Ok(())
    }
    .await;

    drop(file);
    stream_result?;

    if let Some(expected_size) = task.size
        && written_bytes != expected_size
    {
        return Err(CoreError::Download(format!(
            "文件大小不匹配（期望 {expected_size} 字节，实际 {written_bytes} 字节）"
        )));
    }

    if let Some(expected_sha1) = &task.sha1 {
        let actual_sha1 = if let Some(h) = hasher {
            hex_lower(&h.finalize())
        } else {
            // Range 续传完成时，对完整临时文件计算一次最终 SHA1 校验
            compute_async_sha1(tmp_path).await?
        };
        if !actual_sha1.eq_ignore_ascii_case(expected_sha1) {
            return Err(CoreError::Download(format!(
                "SHA1 校验失败（期望 {expected_sha1}，实际 {actual_sha1}）"
            )));
        }
    }

    if task.dest.exists() {
        let _ = tokio::fs::remove_file(&task.dest).await;
    }
    tokio::fs::rename(tmp_path, &task.dest).await?;

    Ok(written_bytes)
}

async fn compute_async_sha1(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn emit(tx: &Option<mpsc::UnboundedSender<DownloadEvent>>, event: DownloadEvent) {
    if let Some(sender) = tx {
        let _ = sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_file_guard_cleans_temp_file_on_drop() {
        let dir = std::env::temp_dir().join(format!("hatchy-part-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dest = dir.join("client.jar");
        let part = part_file_path(&dest);
        {
            let _guard = PartFileGuard::new(part.clone());
            let mut f = std::fs::File::create(&part).unwrap();
            std::io::Write::write_all(&mut f, b"partial").unwrap();
            assert!(part.is_file());
        }
        assert!(
            !part.exists(),
            "退出作用域后临时 .hatchy.part 文件应已自动清理"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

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

    #[test]
    fn shared_http_client_caches_and_invalidates_on_proxy_change() {
        set_global_http_proxy(None).unwrap();
        let _c1 = build_http_client().unwrap();
        {
            let guard = shared_client_slot().read().unwrap();
            assert!(guard.as_ref().is_some_and(|(p, _)| p.is_none()));
        }

        // 切换代理后应自动清空旧缓存，下次调用重新构造带新代理的共享客户端
        set_global_http_proxy(Some("http://127.0.0.1:7890".to_string())).unwrap();
        {
            let guard = shared_client_slot().read().unwrap();
            assert!(guard.is_none(), "切换代理后应立即失效旧连接池缓存");
        }
        let _c2 = build_http_client().unwrap();
        {
            let guard = shared_client_slot().read().unwrap();
            assert_eq!(
                guard.as_ref().and_then(|(p, _)| p.as_deref()),
                Some("http://127.0.0.1:7890")
            );
        }

        // 恢复默认直连状态，避免影响同进程其它单元测试
        set_global_http_proxy(None).unwrap();
    }
}
