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

/// 模组/资源筛选项中的「全部版本」默认标签。
pub const ALL_MC_VERSIONS_LABEL: &str = "全部版本";

/// 未归类游戏版本的分组显示名。
pub const UNKNOWN_MC_VERSION_GROUP: &str = "其他版本";

/// 构建游戏版本下拉框选项列表（优先采用 Mojang/BMCLAPI 清单全部正式版）。
pub fn build_mc_version_dropdown_items(manifest: Option<&VersionManifest>) -> Vec<String> {
    let mut items = vec![ALL_MC_VERSIONS_LABEL.to_string()];
    if let Some(m) = manifest {
        for v in &m.versions {
            if v.version_type == VersionType::Release && !items.contains(&v.id) {
                items.push(v.id.clone());
            }
        }
    }
    if items.len() == 1 {
        const FALLBACK_RELEASES: &[&str] = &[
            "1.21.11", "1.21.10", "1.21.8", "1.21.5", "1.21.4", "1.21.3", "1.21.1", "1.21",
            "1.20.6", "1.20.4", "1.20.2", "1.20.1", "1.19.4", "1.19.2", "1.18.2", "1.16.5",
            "1.12.2", "1.8.9", "1.7.10",
        ];
        items.extend(FALLBACK_RELEASES.iter().map(|s| (*s).to_string()));
    }
    items
}

/// 解析 Minecraft 版本字符串为用于降序排序的结构化键：
/// `(是否非兜底, 是否纯正式版, 数字段向量)`。
fn mc_version_sort_key(ver: &str) -> (u8, u8, Vec<u32>) {
    let s = ver.trim();
    if s.is_empty() || s == UNKNOWN_MC_VERSION_GROUP {
        return (0, 0, Vec::new());
    }
    let is_pure_release = s
        .split('.')
        .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit()));
    let mut nums = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            if let Ok(n) = cur.parse::<u32>() {
                nums.push(n);
            }
            cur.clear();
            if nums.len() >= 4 {
                break;
            }
        }
    }
    if !cur.is_empty()
        && nums.len() < 4
        && let Ok(n) = cur.parse::<u32>()
    {
        nums.push(n);
    }
    (1, u8::from(is_pure_release), nums)
}

/// 按语义降序比较两个 Minecraft 游戏版本分组名称；若匹配 `preferred` 则置顶排最前。
pub fn compare_mc_version_desc(a: &str, b: &str, preferred: Option<&str>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if let Some(pref) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        let a_pref = a.eq_ignore_ascii_case(pref);
        let b_pref = b.eq_ignore_ascii_case(pref);
        match (a_pref, b_pref) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
    }
    let (a_valid, a_rel, a_nums) = mc_version_sort_key(a);
    let (b_valid, b_rel, b_nums) = mc_version_sort_key(b);
    b_valid
        .cmp(&a_valid)
        .then_with(|| b_rel.cmp(&a_rel))
        .then_with(|| {
            let max_len = a_nums.len().max(b_nums.len());
            for i in 0..max_len {
                let av = a_nums.get(i).copied().unwrap_or(0);
                let bv = b_nums.get(i).copied().unwrap_or(0);
                if av != bv {
                    return bv.cmp(&av);
                }
            }
            b.cmp(a)
        })
}

/// 根据排序后的游戏版本分组名与可选预选版本，计算默认展开的分组集合（默认仅展开 1 个首组）。
pub fn default_expanded_mc_groups(
    sorted_groups: &[String],
    preferred: Option<&str>,
) -> std::collections::HashSet<String> {
    let mut expanded = std::collections::HashSet::new();
    if let Some(pref) = preferred.map(str::trim).filter(|s| !s.is_empty())
        && let Some(hit) = sorted_groups.iter().find(|g| g.eq_ignore_ascii_case(pref))
    {
        expanded.insert(hit.clone());
        return expanded;
    }
    if let Some(first) = sorted_groups.first() {
        expanded.insert(first.clone());
    }
    expanded
}
