//! `inheritsFrom` 版本继承深度合并逻辑。
//!
//! 合并规则：
//! - `mainClass`：子版本覆盖父版本
//! - `libraries`：按 Maven 坐标 `group:artifact[:classifier]` 去重，保留子版本库并置于前面
//! - `arguments`：父版本参数在前、子版本参数追加在后；旧版 `minecraftArguments` 由子版本覆盖
//! - `downloads`、`assetIndex`、`assets`、`javaVersion`、`jar`：子版本优先，缺省继承父版本

use std::collections::HashSet;
use std::path::Path;

use crate::error::{CoreError, Result};
use crate::meta::version::{Arguments, Library, VersionMeta};

/// 将子版本与父版本进行深度合并，产出完整可执行的 `VersionMeta`。
pub fn merge_version_meta(parent: &VersionMeta, child: &VersionMeta) -> VersionMeta {
    // 1. 按 Maven 坐标去重合并依赖库（子版本优先）
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut merged_libraries: Vec<Library> =
        Vec::with_capacity(child.libraries.len() + parent.libraries.len());

    for lib in &child.libraries {
        seen_keys.insert(lib.dedup_key());
        merged_libraries.push(lib.clone());
    }
    for lib in &parent.libraries {
        if !seen_keys.contains(&lib.dedup_key()) {
            merged_libraries.push(lib.clone());
        }
    }

    // 2. 合并新版 arguments（父在前，子追加在后）
    let merged_arguments = match (&parent.arguments, &child.arguments) {
        (Some(p_args), Some(c_args)) => {
            let mut game = p_args.game.clone();
            game.extend(c_args.game.iter().cloned());

            let mut jvm = p_args.jvm.clone();
            jvm.extend(c_args.jvm.iter().cloned());

            Some(Arguments { game, jvm })
        }
        (Some(p_args), None) => Some(p_args.clone()),
        (None, Some(c_args)) => Some(c_args.clone()),
        (None, None) => None,
    };

    // 3. 确定客户端 JAR 来源（若子版本无独立 downloads.client，则指向父版本 JAR）
    let resolved_jar = child.jar.clone().or_else(|| {
        if child
            .downloads
            .as_ref()
            .and_then(|d| d.client.as_ref())
            .is_some()
        {
            Some(child.id.clone())
        } else {
            Some(parent.client_jar_id().to_string())
        }
    });

    VersionMeta {
        id: child.id.clone(),
        inherits_from: None,
        jar: resolved_jar,
        version_type: child
            .version_type
            .clone()
            .or_else(|| parent.version_type.clone()),
        main_class: child
            .main_class
            .clone()
            .or_else(|| parent.main_class.clone()),
        arguments: merged_arguments,
        minecraft_arguments: child
            .minecraft_arguments
            .clone()
            .or_else(|| parent.minecraft_arguments.clone()),
        libraries: merged_libraries,
        downloads: child.downloads.clone().or_else(|| parent.downloads.clone()),
        asset_index: child
            .asset_index
            .clone()
            .or_else(|| parent.asset_index.clone()),
        assets: child.assets.clone().or_else(|| parent.assets.clone()),
        java_version: child
            .java_version
            .clone()
            .or_else(|| parent.java_version.clone()),
        minimum_launcher_version: child
            .minimum_launcher_version
            .or(parent.minimum_launcher_version),
    }
}

/// 从本地 `.minecraft/versions` 目录递归加载并合并完整版本元数据（处理多级 `inheritsFrom`）。
pub fn load_resolved_version_meta(mc_dir: &Path, version_id: &str) -> Result<VersionMeta> {
    let mut visited = HashSet::new();
    load_recursive(mc_dir, version_id, &mut visited)
}

fn load_recursive(
    mc_dir: &Path,
    version_id: &str,
    visited: &mut HashSet<String>,
) -> Result<VersionMeta> {
    if !visited.insert(version_id.to_string()) {
        return Err(CoreError::Meta(format!(
            "检测到循环继承 inheritsFrom: {version_id}"
        )));
    }

    let json_path = mc_dir
        .join("versions")
        .join(version_id)
        .join(format!("{version_id}.json"));

    if !json_path.exists() {
        return Err(CoreError::Meta(format!(
            "未找到版本元数据文件: {}",
            json_path.display()
        )));
    }

    let raw = std::fs::read_to_string(&json_path)?;
    let meta: VersionMeta = serde_json::from_str(&raw)?;

    if let Some(parent_id) = &meta.inherits_from {
        let parent_meta = load_recursive(mc_dir, parent_id, visited)?;
        Ok(merge_version_meta(&parent_meta, &meta))
    } else {
        Ok(meta)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::version::ArgumentEntry;

    fn make_lib(name: &str) -> Library {
        Library {
            name: name.to_string(),
            downloads: None,
            url: None,
            rules: Vec::new(),
            natives: None,
            extract: None,
        }
    }

    #[test]
    fn inherits_from_merges_main_class_libraries_and_arguments() {
        let parent = VersionMeta {
            id: "1.21.4".into(),
            main_class: Some("net.minecraft.client.main.Main".into()),
            libraries: vec![
                make_lib("org.ow2.asm:asm:9.6"),
                make_lib("com.mojang:logging:1.2.7"),
            ],
            arguments: Some(Arguments {
                game: vec![ArgumentEntry::Simple("--version".into())],
                jvm: vec![ArgumentEntry::Simple("-cp".into())],
            }),
            assets: Some("19".into()),
            ..Default::default()
        };

        let child = VersionMeta {
            id: "fabric-loader-0.16.10-1.21.4".into(),
            inherits_from: Some("1.21.4".into()),
            main_class: Some("net.fabricmc.loader.impl.launch.knot.KnotClient".into()),
            libraries: vec![
                make_lib("org.ow2.asm:asm:9.7.1"),
                make_lib("net.fabricmc:fabric-loader:0.16.10"),
            ],
            arguments: Some(Arguments {
                game: vec![ArgumentEntry::Simple("--fabricFlag".into())],
                jvm: vec![ArgumentEntry::Simple("-DFabricMcEmu=true".into())],
            }),
            ..Default::default()
        };

        let merged = merge_version_meta(&parent, &child);

        // 主类应被子版本覆盖
        assert_eq!(
            merged.main_class.as_deref(),
            Some("net.fabricmc.loader.impl.launch.knot.KnotClient")
        );
        // 复用父版本 JAR 与 assets
        assert_eq!(merged.client_jar_id(), "1.21.4");
        assert_eq!(merged.assets.as_deref(), Some("19"));

        // 库应去重保留子版本的 asm:9.7.1，且保留父版本的 logging
        let lib_names: Vec<&str> = merged.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            lib_names,
            vec![
                "org.ow2.asm:asm:9.7.1",
                "net.fabricmc:fabric-loader:0.16.10",
                "com.mojang:logging:1.2.7",
            ]
        );

        // 参数应拼接
        let args = merged.arguments.expect("应包含合并后的 arguments");
        assert_eq!(args.game.len(), 2);
        assert_eq!(args.jvm.len(), 2);
    }
}
