//! Mojang `version_manifest_v2.json` 版本清单数据模型。

use serde::{Deserialize, Serialize};

/// Minecraft 版本类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionType {
    /// 正式版
    Release,
    /// 开发快照版
    Snapshot,
    /// 远古 Beta 版
    OldBeta,
    /// 远古 Alpha 版
    OldAlpha,
}

impl VersionType {
    /// 返回用于展示的中文类型标签。
    pub const fn display_zh(self) -> &'static str {
        match self {
            Self::Release => "正式版",
            Self::Snapshot => "快照版",
            Self::OldBeta => "远古 Beta",
            Self::OldAlpha => "远古 Alpha",
        }
    }
}

/// 清单顶部的最新正式版与快照指针。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatestVersions {
    /// 最新正式版 ID
    pub release: String,
    /// 最新快照版 ID
    pub snapshot: String,
}

/// 清单中的单个版本条目摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionSummary {
    /// 版本号（如 `1.21.4`）
    pub id: String,
    /// 版本类型
    #[serde(rename = "type")]
    pub version_type: VersionType,
    /// 版本详情 JSON 的官方下载地址
    pub url: String,
    /// 更新时间（ISO-8601）
    pub time: String,
    /// 发布时间（ISO-8601）
    pub release_time: String,
    /// 版本详情 JSON 的 SHA1 校验值（v2 清单提供）
    #[serde(default)]
    pub sha1: Option<String>,
    /// 合规级别
    #[serde(default)]
    pub compliance_level: Option<u32>,
}

/// Mojang 版本总清单（`version_manifest_v2.json`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionManifest {
    /// 最新版本号
    pub latest: LatestVersions,
    /// 全部历史版本列表（按发布时间倒序）
    pub versions: Vec<VersionSummary>,
}

impl VersionManifest {
    /// 按版本 ID 查找摘要条目。
    pub fn find(&self, version_id: &str) -> Option<&VersionSummary> {
        self.versions.iter().find(|v| v.id == version_id)
    }
}
