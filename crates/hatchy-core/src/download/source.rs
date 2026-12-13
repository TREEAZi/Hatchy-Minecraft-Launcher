//! 资源下载源抽象（Mojang 官方源与 BMCLAPI 社区镜像）。

/// 通用下载镜像源接口。
pub trait DownloadSource: Send + Sync {
    /// 源名称（用于日志与 UI 展示）。
    fn name(&self) -> &'static str;

    /// 将官方标准 URL 改写为当前下载源对应的 URL。
    fn rewrite_url(&self, official_url: &str) -> String;
}

/// Mojang 官方源（原样返回官方地址）。
#[derive(Debug, Clone, Copy, Default)]
pub struct OfficialSource;

impl DownloadSource for OfficialSource {
    fn name(&self) -> &'static str {
        "Mojang 官方源"
    }

    fn rewrite_url(&self, official_url: &str) -> String {
        official_url.to_string()
    }
}

/// BMCLAPI 国内社区镜像源。
#[derive(Debug, Clone, Copy, Default)]
pub struct BmclapiSource;

impl BmclapiSource {
    const ROOT: &'static str = "https://bmclapi2.bangbang93.com";
}

impl DownloadSource for BmclapiSource {
    fn name(&self) -> &'static str {
        "BMCLAPI 社区镜像"
    }

    fn rewrite_url(&self, official_url: &str) -> String {
        // 严格遵循 BMCLAPI 官方映射规范改写前缀
        const PREFIX_MAP: &[(&str, &str)] = &[
            ("https://launchermeta.mojang.com", BmclapiSource::ROOT),
            ("https://piston-meta.mojang.com", BmclapiSource::ROOT),
            ("https://launcher.mojang.com", BmclapiSource::ROOT),
            ("https://piston-data.mojang.com", BmclapiSource::ROOT),
            (
                "https://resources.download.minecraft.net",
                "https://bmclapi2.bangbang93.com/assets",
            ),
            (
                "https://libraries.minecraft.net",
                "https://bmclapi2.bangbang93.com/maven",
            ),
            (
                "https://maven.fabricmc.net",
                "https://bmclapi2.bangbang93.com/maven",
            ),
            (
                "https://meta.fabricmc.net",
                "https://bmclapi2.bangbang93.com/fabric-meta",
            ),
            (
                "https://maven.minecraftforge.net",
                "https://bmclapi2.bangbang93.com/maven",
            ),
            (
                "https://files.minecraftforge.net/maven",
                "https://bmclapi2.bangbang93.com/maven",
            ),
            (
                "https://maven.neoforged.net/releases",
                "https://bmclapi2.bangbang93.com/maven",
            ),
        ];

        for (origin, mirror) in PREFIX_MAP {
            if let Some(rest) = official_url.strip_prefix(origin) {
                return format!("{mirror}{rest}");
            }
        }

        official_url.to_string()
    }
}

/// 便捷枚举分发器，便于配置层与 CLI 直接持有和切换镜像源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MirrorSource {
    /// BMCLAPI 社区镜像（默认推荐）
    #[default]
    Bmclapi,
    /// Mojang 官方源
    Official,
}

impl DownloadSource for MirrorSource {
    fn name(&self) -> &'static str {
        match self {
            Self::Bmclapi => BmclapiSource.name(),
            Self::Official => OfficialSource.name(),
        }
    }

    fn rewrite_url(&self, official_url: &str) -> String {
        match self {
            Self::Bmclapi => BmclapiSource.rewrite_url(official_url),
            Self::Official => OfficialSource.rewrite_url(official_url),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmclapi_rewrites_mojang_urls_correctly() {
        let src = BmclapiSource;
        assert_eq!(
            src.rewrite_url("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json"),
            "https://bmclapi2.bangbang93.com/mc/game/version_manifest_v2.json"
        );
        assert_eq!(
            src.rewrite_url("https://resources.download.minecraft.net/ab/abcdef123456"),
            "https://bmclapi2.bangbang93.com/assets/ab/abcdef123456"
        );
        assert_eq!(
            src.rewrite_url(
                "https://libraries.minecraft.net/org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar"
            ),
            "https://bmclapi2.bangbang93.com/maven/org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar"
        );
        assert_eq!(
            src.rewrite_url("https://piston-data.mojang.com/v1/objects/abc/client.jar"),
            "https://bmclapi2.bangbang93.com/v1/objects/abc/client.jar"
        );
    }

    #[test]
    fn official_source_keeps_url_unchanged() {
        let src = OfficialSource;
        let url = "https://libraries.minecraft.net/com/mojang/logging/1.2.7/logging-1.2.7.jar";
        assert_eq!(src.rewrite_url(url), url);
    }
}
