//! 统一多源路由与镜像回退策略（覆盖 BMCLAPI、MCIM 与自定义多源故障转移/竞速）。

use std::time::Duration;

use crate::download::source::DownloadSource;

/// MCIM 国内加速镜像根地址（统一覆盖 Modrinth / CurseForge 静态资源与图标 CDN）。
pub const MCIM_MIRROR_ROOT: &str = "https://mod.mcimirror.top";

/// 将 Modrinth / CurseForge 官方 CDN 资源链接改写为 MCIM 国内加速镜像链接（不支持的域名返回 `None`）。
pub fn rewrite_cdn_url_to_mcim(url: &str) -> Option<String> {
    let trimmed = url.trim();
    const CDN_PREFIXES: &[&str] = &[
        "https://cdn.modrinth.com",
        "https://edge.forgecdn.net",
        "https://mediafilez.forgecdn.net",
    ];
    for prefix in CDN_PREFIXES {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(format!("{MCIM_MIRROR_ROOT}{rest}"));
        }
    }
    None
}

/// 单项下载任务的多源调度策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceStrategy {
    /// 单一地址直接重试
    Direct { url: String, max_retries: u32 },
    /// 主源优先，连续失败达到 `fallback_after_attempt` 次后提前回退兜底源（适用于 BMCLAPI → 官方、MCIM → 官方）
    PrimaryWithFallback {
        primary: String,
        fallback: String,
        fallback_after_attempt: u32,
        max_retries: u32,
    },
    /// 按列表顺序依次故障转移（每个源重试 `retries_per_url` 次后切下一个源，适用于更新包、MC 百科词库、Mojang HTTPS→HTTP）
    Sequential {
        urls: Vec<String>,
        retries_per_url: u32,
    },
    /// 阶梯竞速：主源在 `hedge_delay` 内未完成即并发发起备源竞速，谁先成功取谁（适用于远程图标等延迟敏感小文件）
    Hedged {
        primary: String,
        fallback: String,
        hedge_delay: Duration,
    },
}

impl SourceStrategy {
    /// 构造单一 URL 策略（默认重试 3 次）。
    pub fn direct(url: impl Into<String>) -> Self {
        Self::Direct {
            url: url.into(),
            max_retries: 3,
        }
    }

    /// 基于全局 `DownloadSource`（BMCLAPI / 官方源）为官方 URL 生成下载源策略：
    /// - 镜像源发生改写时启用 `PrimaryWithFallback`（第 2 次重试起提前切回官方兜底）；
    /// - 官方源或未匹配改写规则时退化为 `Direct`。
    pub fn from_download_source(source: &dyn DownloadSource, official_url: &str) -> Self {
        let primary = source.rewrite_url(official_url);
        if primary != official_url {
            Self::PrimaryWithFallback {
                primary,
                fallback: official_url.to_string(),
                fallback_after_attempt: 2,
                max_retries: 3,
            }
        } else {
            Self::direct(official_url)
        }
    }

    /// 基于主地址与可选兜底地址构造策略。
    pub fn with_optional_fallback(
        primary: impl Into<String>,
        fallback: Option<String>,
        max_retries: u32,
    ) -> Self {
        let primary = primary.into();
        match fallback.filter(|fb| !fb.trim().is_empty() && fb != &primary) {
            Some(fb) => Self::PrimaryWithFallback {
                primary,
                fallback: fb,
                fallback_after_attempt: 2.min(max_retries),
                max_retries,
            },
            None => Self::Direct {
                url: primary,
                max_retries,
            },
        }
    }

    /// 对 Modrinth / CurseForge CDN 资源自动叠加 MCIM 国内加速镜像 + 官方源兜底。
    pub fn from_mcim_cdn(official_url: &str) -> Self {
        if let Some(mcim) = rewrite_cdn_url_to_mcim(official_url) {
            Self::PrimaryWithFallback {
                primary: mcim,
                fallback: official_url.to_string(),
                fallback_after_attempt: 2,
                max_retries: 3,
            }
        } else {
            Self::direct(official_url)
        }
    }

    /// 对 Modrinth / CurseForge CDN 资源构造 MCIM 优先 + 官方阶梯竞速策略（不支持 MCIM 的地址退化为 `Direct`）。
    pub fn from_mcim_hedged(official_url: &str, hedge_delay: Duration) -> Self {
        if let Some(mcim) = rewrite_cdn_url_to_mcim(official_url) {
            Self::Hedged {
                primary: mcim,
                fallback: official_url.to_string(),
                hedge_delay,
            }
        } else {
            Self::Direct {
                url: official_url.to_string(),
                max_retries: 1,
            }
        }
    }

    /// 构造按列表顺序故障转移的多源策略（自动过滤空串并去重保序）。
    pub fn sequential(urls: impl IntoIterator<Item = String>, retries_per_url: u32) -> Self {
        let mut deduped = Vec::new();
        for raw in urls {
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() && !deduped.contains(&trimmed) {
                deduped.push(trimmed);
            }
        }
        Self::Sequential {
            urls: deduped,
            retries_per_url,
        }
    }

    /// 展开为按执行顺序排列的 `(source_index, url)` 尝试序列（适用于顺序/回退重试引擎）。
    pub fn attempt_plan(&self) -> Vec<(usize, String)> {
        match self {
            Self::Direct { url, max_retries } => {
                (0..=*max_retries).map(|_| (0, url.clone())).collect()
            }
            Self::PrimaryWithFallback {
                primary,
                fallback,
                fallback_after_attempt,
                max_retries,
            } => (0..=*max_retries)
                .map(|attempt| {
                    if attempt >= (*fallback_after_attempt).min(*max_retries) && fallback != primary
                    {
                        (1, fallback.clone())
                    } else {
                        (0, primary.clone())
                    }
                })
                .collect(),
            Self::Sequential {
                urls,
                retries_per_url,
            } => {
                let mut plan = Vec::with_capacity(urls.len() * (*retries_per_url as usize + 1));
                for (idx, url) in urls.iter().enumerate() {
                    for _ in 0..=*retries_per_url {
                        plan.push((idx, url.clone()));
                    }
                }
                plan
            }
            Self::Hedged {
                primary, fallback, ..
            } => {
                if primary == fallback {
                    vec![(0, primary.clone())]
                } else {
                    vec![(0, primary.clone()), (1, fallback.clone())]
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::source::{BmclapiSource, OfficialSource};

    #[test]
    fn mcim_rewrite_and_strategy_plans_work() {
        assert_eq!(
            rewrite_cdn_url_to_mcim("https://cdn.modrinth.com/data/abc/mod.jar").as_deref(),
            Some("https://mod.mcimirror.top/data/abc/mod.jar")
        );
        assert_eq!(
            rewrite_cdn_url_to_mcim("https://edge.forgecdn.net/files/1234/567/mod.jar").as_deref(),
            Some("https://mod.mcimirror.top/files/1234/567/mod.jar")
        );
        assert!(rewrite_cdn_url_to_mcim("https://example.com/a.jar").is_none());

        let bmcl = SourceStrategy::from_download_source(
            &BmclapiSource,
            "https://libraries.minecraft.net/com/foo/bar.jar",
        );
        let plan = bmcl.attempt_plan();
        assert_eq!(plan.len(), 4);
        assert!(
            plan[0]
                .1
                .starts_with("https://bmclapi2.bangbang93.com/maven/")
        );
        assert!(
            plan[1]
                .1
                .starts_with("https://bmclapi2.bangbang93.com/maven/")
        );
        assert_eq!(plan[2].1, "https://libraries.minecraft.net/com/foo/bar.jar");
        assert_eq!(plan[3].1, "https://libraries.minecraft.net/com/foo/bar.jar");

        let official = SourceStrategy::from_download_source(
            &OfficialSource,
            "https://libraries.minecraft.net/com/foo/bar.jar",
        );
        assert!(matches!(official, SourceStrategy::Direct { .. }));
    }
}
