//! Quilt Meta API 对接与一键安装实现。

use std::path::Path;

use serde::Deserialize;
use tracing::{debug, info};

use crate::download::{BytesDownloadRequest, DownloadEngine, SourceStrategy, write_file_atomic};
use crate::error::{CoreError, Result};
use crate::loader::LoaderVersionOption;

const QUILT_META_ORIGIN: &str = "https://meta.quiltmc.org";

#[derive(Debug, Deserialize)]
struct QuiltLoaderEntry {
    loader: QuiltLoaderMeta,
}

#[derive(Debug, Deserialize)]
struct QuiltLoaderMeta {
    version: String,
}

/// 查询指定 Minecraft 版本可用的 Quilt Loader 版本列表（按语义化版本号降序排列，最新在前）。
pub async fn list_quilt_versions(
    client: &reqwest::Client,
    mc_version: &str,
) -> Result<Vec<LoaderVersionOption>> {
    let url = format!("{QUILT_META_ORIGIN}/v3/versions/loader/{mc_version}");
    debug!(mc_version, url = %url, "正在查询 Quilt Loader 可用版本");

    let resp = client.get(&url).send().await?.error_for_status()?;
    let entries: Vec<QuiltLoaderEntry> = resp.json().await?;

    let mut versions: Vec<LoaderVersionOption> = entries
        .into_iter()
        .map(|e| {
            let stable = !e.loader.version.contains('-');
            LoaderVersionOption {
                version: e.loader.version,
                stable,
            }
        })
        .collect();

    versions.sort_by(|a, b| compare_quilt_version_desc(&a.version, &b.version));
    Ok(versions)
}

/// 比较两个 Quilt 版本号（降序：新版本在前；主版本相同时正式版优先于 beta/alpha/rc）。
pub fn compare_quilt_version_desc(a: &str, b: &str) -> std::cmp::Ordering {
    let (a_main, a_pre) = split_semver(a);
    let (b_main, b_pre) = split_semver(b);

    // 主版本号按数字段降序
    let max_len = a_main.len().max(b_main.len());
    for i in 0..max_len {
        let av = a_main.get(i).copied().unwrap_or(0);
        let bv = b_main.get(i).copied().unwrap_or(0);
        if av != bv {
            return bv.cmp(&av);
        }
    }

    // 主版本相同时：正式版（无预发布后缀）排在预发布版前面
    match (a_pre, b_pre) {
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, None) => b.cmp(a),
        (Some(ap), Some(bp)) => {
            // 预发布版优先比较后缀标签与数字序号（降序，如 beta.10 > beta.2）
            let a_parts: Vec<&str> = ap.split('.').collect();
            let b_parts: Vec<&str> = bp.split('.').collect();
            let p_len = a_parts.len().max(b_parts.len());
            for i in 0..p_len {
                let s1 = a_parts.get(i).copied().unwrap_or("");
                let s2 = b_parts.get(i).copied().unwrap_or("");
                let ord = match (s1.parse::<u64>(), s2.parse::<u64>()) {
                    (Ok(n1), Ok(n2)) => n2.cmp(&n1),
                    _ => s2.cmp(s1),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            b.cmp(a)
        }
    }
}

fn split_semver(raw: &str) -> (Vec<u64>, Option<&str>) {
    let trimmed = raw.trim().trim_start_matches('v');
    let (main_str, pre) = match trimmed.split_once('-') {
        Some((m, p)) => (m, Some(p)),
        None => (trimmed, None),
    };
    let nums = main_str
        .split('.')
        .map(|seg| seg.parse::<u64>().unwrap_or(0))
        .collect();
    (nums, pre)
}

/// 拉取 Quilt Profile JSON 并写入 `<mc_dir>/versions/<instance_name>/<instance_name>.json`。
pub async fn write_quilt_version_json(
    client: &reqwest::Client,
    mc_dir: &Path,
    mc_version: &str,
    loader_version: &str,
    instance_name: &str,
) -> Result<()> {
    let url = format!(
        "{QUILT_META_ORIGIN}/v3/versions/loader/{mc_version}/{loader_version}/profile/json"
    );

    let engine = DownloadEngine::with_client(client.clone());
    let req = BytesDownloadRequest::new(
        format!("quilt/{mc_version}-{loader_version}.json"),
        SourceStrategy::direct(url),
        8 * 1024 * 1024,
    );
    let raw_bytes = engine.download_bytes(&req, None).await?;
    let mut json_val: serde_json::Value = serde_json::from_slice(&raw_bytes)?;
    let obj = json_val
        .as_object_mut()
        .ok_or_else(|| CoreError::Loader("Quilt Profile JSON 根结构无效".to_string()))?;

    obj.insert(
        "id".to_string(),
        serde_json::Value::String(instance_name.to_string()),
    );
    obj.insert(
        "inheritsFrom".to_string(),
        serde_json::Value::String(mc_version.to_string()),
    );
    obj.insert(
        "hatchyBaseVersion".to_string(),
        serde_json::Value::String(mc_version.to_string()),
    );
    obj.insert(
        "hatchyLoaderKind".to_string(),
        serde_json::Value::String("quilt".to_string()),
    );
    obj.insert(
        "hatchyLoaderVersion".to_string(),
        serde_json::Value::String(loader_version.to_string()),
    );

    let version_dir = mc_dir.join("versions").join(instance_name);
    let dest = version_dir.join(format!("{instance_name}.json"));
    let pretty = serde_json::to_string_pretty(&json_val)?;
    write_file_atomic(&dest, pretty.as_bytes()).await?;

    info!(
        instance = instance_name,
        mc_version, loader_version, "已写入 Quilt 版本清单 JSON"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quilt_versions_sort_semver_descending_stable_first() {
        let mut versions = vec![
            "0.19.2",
            "0.29.0-beta.2",
            "0.28.1",
            "0.29.0",
            "0.29.0-beta.10",
            "0.29.1-beta.1",
        ];
        versions.sort_by(|a, b| compare_quilt_version_desc(a, b));
        assert_eq!(
            versions,
            vec![
                "0.29.1-beta.1",
                "0.29.0",
                "0.29.0-beta.10",
                "0.29.0-beta.2",
                "0.28.1",
                "0.19.2",
            ]
        );
    }
}
