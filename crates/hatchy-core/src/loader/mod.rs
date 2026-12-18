//! 模组加载器统一接口（Fabric / Quilt / NeoForge / Forge）与实例命名规范。

pub mod fabric;
pub mod neoforge;
pub mod quilt;

use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::download::atomic::InstallDirGuard;
use crate::download::control::DownloadControl;
use crate::download::event::DownloadEvent;
use crate::download::installer::{InstallReport, install_version_controlled};
use crate::download::source::DownloadSource;
use crate::error::{CoreError, Result};

/// 支持的模组加载器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoaderKind {
    /// 纯净原版
    #[default]
    Vanilla,
    /// Fabric Loader
    Fabric,
    /// Quilt Loader
    Quilt,
    /// NeoForge
    NeoForge,
    /// Forge
    Forge,
}

impl LoaderKind {
    /// 返回标准品牌名（用于命名规范与界面显示）。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Vanilla => "原版",
            Self::Fabric => "Fabric",
            Self::Quilt => "Quilt",
            Self::NeoForge => "NeoForge",
            Self::Forge => "Forge",
        }
    }

    /// 返回 Modrinth / 元数据 API 使用的小写标识。
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Vanilla => "vanilla",
            Self::Fabric => "fabric",
            Self::Quilt => "quilt",
            Self::NeoForge => "neoforge",
            Self::Forge => "forge",
        }
    }

    pub fn from_slug(slug: &str) -> Self {
        match slug.to_ascii_lowercase().as_str() {
            "fabric" => Self::Fabric,
            "quilt" => Self::Quilt,
            "neoforge" => Self::NeoForge,
            "forge" => Self::Forge,
            _ => Self::Vanilla,
        }
    }
}

/// 单个可选的加载器版本条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoaderVersionOption {
    /// 加载器版本号（如 `0.16.10`、`226.1`）
    pub version: String,
    /// 是否为稳定版
    pub stable: bool,
}

/// 按 Hatchy 规范生成默认版本实例名称：
/// - 原版：`<MC版本>`（如 `1.21.4`）
/// - 带加载器：`<MC版本>-<Loader>_<Loader版本>`（如 `1.21.4-Fabric_0.16.10`、`1.21.4-NeoForge_21.4.123`）
/// - 加载器版本号尚未拉取完成时：`<MC版本>-<Loader>`（如 `1.21.4-Fabric`）
pub fn format_default_instance_name(
    mc_version: &str,
    loader_kind: LoaderKind,
    loader_version: Option<&str>,
) -> String {
    match (
        loader_kind,
        loader_version.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (LoaderKind::Vanilla, _) => mc_version.to_string(),
        (kind, Some(lv)) => format!("{mc_version}-{}_{lv}", kind.display_name()),
        (kind, None) => format!("{mc_version}-{}", kind.display_name()),
    }
}

/// 清理实例目录名中的 Windows/Unix 路径非法字符（保留中文与中点 `·`）。
pub fn sanitize_instance_dir_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']).trim();
    if trimmed.is_empty() {
        "Minecraft".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 查询指定 Minecraft 版本对应的可用加载器版本列表（默认优先 BMCLAPI 并自动回退官方源）。
pub async fn list_loader_versions(
    client: &reqwest::Client,
    mc_version: &str,
    loader_kind: LoaderKind,
) -> Result<Vec<LoaderVersionOption>> {
    list_loader_versions_with_mirror(
        client,
        mc_version,
        loader_kind,
        crate::download::MirrorSource::Bmclapi,
    )
    .await
}

/// 按全局 `MirrorSource` 查询指定 Minecraft 版本对应的可用加载器版本列表。
pub async fn list_loader_versions_with_mirror(
    client: &reqwest::Client,
    mc_version: &str,
    loader_kind: LoaderKind,
    mirror: crate::download::MirrorSource,
) -> Result<Vec<LoaderVersionOption>> {
    match loader_kind {
        LoaderKind::Vanilla => Ok(Vec::new()),
        LoaderKind::Fabric => fabric::list_fabric_versions(client, mc_version).await,
        LoaderKind::Quilt => quilt::list_quilt_versions(client, mc_version).await,
        LoaderKind::NeoForge => {
            neoforge::list_neoforge_versions_with_mirror(client, mc_version, mirror).await
        }
        LoaderKind::Forge => {
            neoforge::list_forge_versions_with_mirror(client, mc_version, mirror).await
        }
    }
}

/// 统一执行「原版或指定模组加载器」完整安装（支持自定义实例名与暂停/继续/取消控制）。
#[allow(clippy::too_many_arguments)]
pub async fn install_instance_with_loader(
    client: &reqwest::Client,
    source: &dyn DownloadSource,
    mc_dir: &Path,
    mc_version: &str,
    loader_kind: LoaderKind,
    loader_version: Option<&str>,
    instance_name: &str,
    concurrency: usize,
    control: Option<DownloadControl>,
    event_tx: Option<mpsc::UnboundedSender<DownloadEvent>>,
) -> Result<InstallReport> {
    let safe_name = sanitize_instance_dir_name(instance_name);
    let version_dir = mc_dir.join("versions").join(&safe_name);
    let mut dir_guard = InstallDirGuard::begin(version_dir.clone());
    let installer_cache_dir = mc_dir.join(".hatchy-installer-cache");

    let res: Result<InstallReport> = async {
        if let Some(ctrl) = &control {
            ctrl.checkpoint().await?;
        }
        match loader_kind {
            LoaderKind::Vanilla => {
                install_version_controlled(
                    client,
                    source,
                    mc_dir,
                    mc_version,
                    Some(&safe_name),
                    concurrency,
                    control.clone(),
                    event_tx,
                )
                .await
            }
            LoaderKind::Fabric => {
                let lv = loader_version.ok_or_else(|| {
                    CoreError::Loader("安装 Fabric 需要选择具体的 Fabric Loader 版本号".into())
                })?;
                fabric::write_fabric_version_json(
                    client, source, mc_dir, mc_version, lv, &safe_name,
                )
                .await?;
                if let Some(ctrl) = &control {
                    ctrl.checkpoint().await?;
                }
                let _ = tokio::fs::create_dir_all(version_dir.join("mods")).await;
                install_version_controlled(
                    client,
                    source,
                    mc_dir,
                    mc_version,
                    Some(&safe_name),
                    concurrency,
                    control.clone(),
                    event_tx,
                )
                .await
            }
            LoaderKind::Quilt => {
                let lv = loader_version.ok_or_else(|| {
                    CoreError::Loader("安装 Quilt 需要选择具体的 Quilt Loader 版本号".into())
                })?;
                quilt::write_quilt_version_json(client, mc_dir, mc_version, lv, &safe_name).await?;
                if let Some(ctrl) = &control {
                    ctrl.checkpoint().await?;
                }
                let _ = tokio::fs::create_dir_all(version_dir.join("mods")).await;
                install_version_controlled(
                    client,
                    source,
                    mc_dir,
                    mc_version,
                    Some(&safe_name),
                    concurrency,
                    control.clone(),
                    event_tx,
                )
                .await
            }
            LoaderKind::NeoForge | LoaderKind::Forge => {
                let lv = loader_version.ok_or_else(|| {
                    CoreError::Loader(format!(
                        "安装 {} 需要选择具体的加载器版本号",
                        loader_kind.display_name()
                    ))
                })?;
                neoforge::install_neoforge_or_forge(
                    client,
                    source,
                    mc_dir,
                    mc_version,
                    loader_kind,
                    lv,
                    &safe_name,
                    concurrency,
                    control.clone(),
                    event_tx.clone(),
                )
                .await?;
                if let Some(ctrl) = &control {
                    ctrl.checkpoint().await?;
                }
                let _ = tokio::fs::create_dir_all(version_dir.join("mods")).await;
                install_version_controlled(
                    client,
                    source,
                    mc_dir,
                    mc_version,
                    Some(&safe_name),
                    concurrency,
                    control.clone(),
                    event_tx,
                )
                .await
            }
        }
    }
    .await;

    // NeoForge / Forge 安装器临时缓存无论成功或取消均自动清理
    if matches!(loader_kind, LoaderKind::NeoForge | LoaderKind::Forge)
        && installer_cache_dir.exists()
    {
        let _ = tokio::fs::remove_dir_all(&installer_cache_dir).await;
    }

    match &res {
        Ok(_) => dir_guard.commit(),
        Err(err) => {
            let reason = if matches!(err, CoreError::Cancelled) {
                "用户取消安装"
            } else {
                "加载器安装或下载失败"
            };
            dir_guard.rollback_if_uncommitted(reason).await;
        }
    }

    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_instance_naming_follows_user_spec() {
        assert_eq!(
            format_default_instance_name("26.3", LoaderKind::Vanilla, None),
            "26.3"
        );
        assert_eq!(
            format_default_instance_name("26.3", LoaderKind::NeoForge, Some("226.1")),
            "26.3-NeoForge_226.1"
        );
        assert_eq!(
            format_default_instance_name("1.21.4", LoaderKind::Fabric, Some("0.16.10")),
            "1.21.4-Fabric_0.16.10"
        );
        assert_eq!(
            format_default_instance_name("1.20.1", LoaderKind::Forge, None),
            "1.20.1-Forge"
        );
    }
}
