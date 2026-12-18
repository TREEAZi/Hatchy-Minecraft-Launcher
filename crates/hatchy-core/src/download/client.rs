//! 进程级共享 HTTP 客户端连接池、全局代理配置与并发预算管理。

use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

use crate::core_version;
use crate::error::{CoreError, Result};

/// 建立连接与获取响应头（含镜像 302 跳转）的默认最大等待时长。
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(15);
/// 流式下载时允许的默认最长无数据空闲间隔（超过即判定节点卡死断流，快速切换重试）。
pub const DEFAULT_CHUNK_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// 进程级全局并发下载上限（防止版本补全、图标、Mod、皮肤等多个模块同时起飞打爆带宽或触发 429）。
pub const GLOBAL_DOWNLOAD_CONCURRENCY_LIMIT: usize = 64;

type SharedHttpClientCache = RwLock<Option<(Option<String>, reqwest::Client)>>;

/// 进程级全局 HTTP/HTTPS 代理配置槽位（由 UI 启动与设置保存时统一写入）。
static GLOBAL_HTTP_PROXY: OnceLock<RwLock<Option<String>>> = OnceLock::new();
/// 进程级共享 HTTP 客户端缓存（键为当前生效代理，代理变更时自动失效重建，避免重复建连接池与 TLS 握手）。
static SHARED_HTTP_CLIENT: OnceLock<SharedHttpClientCache> = OnceLock::new();
/// 进程级全局下载并发信号量。
static GLOBAL_DOWNLOAD_SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();

fn proxy_slot() -> &'static RwLock<Option<String>> {
    GLOBAL_HTTP_PROXY.get_or_init(|| RwLock::new(None))
}

fn shared_client_slot() -> &'static SharedHttpClientCache {
    SHARED_HTTP_CLIENT.get_or_init(|| RwLock::new(None))
}

/// 获取进程级全局下载并发信号量。
pub fn global_download_semaphore() -> Arc<Semaphore> {
    Arc::clone(
        GLOBAL_DOWNLOAD_SEMAPHORE
            .get_or_init(|| Arc::new(Semaphore::new(GLOBAL_DOWNLOAD_CONCURRENCY_LIMIT))),
    )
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
/// - 大文件（音乐 `.ogg` / `client.jar` / JRE / 更新包）只要持续有数据流入就不会被总超时误杀。
pub fn build_http_client_with_proxy(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let user_agent = format!("Hatchy/{}", core_version());
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent)
        .gzip(true)
        .brotli(true)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(DEFAULT_CHUNK_READ_TIMEOUT)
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

#[cfg(test)]
mod tests {
    use super::*;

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
