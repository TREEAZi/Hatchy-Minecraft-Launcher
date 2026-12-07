//! Minecraft 版本详情 JSON 与资源索引数据模型。
//!
//! 完整兼容：
//! - 1.13 之前的旧版 `minecraftArguments` 字段与 `natives` 解压机制
//! - 1.13+ 新版 `arguments.jvm` / `arguments.game` 规则参数数组
//! - Fabric / Forge / NeoForge 等通过 `inheritsFrom` 继承原版的子版本 JSON

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::meta::rules::{Rule, RuleContext};

/// 单个可下载文件的元信息（URL、SHA1、大小、可选相对路径）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadArtifact {
    /// 相对存储路径（Libraries 中常见）
    #[serde(default)]
    pub path: Option<String>,
    /// SHA1 十六进制摘要
    #[serde(default)]
    pub sha1: Option<String>,
    /// 文件字节数
    #[serde(default)]
    pub size: Option<u64>,
    /// 官方下载 URL
    pub url: String,
}

/// 版本核心下载产物集合（客户端、服务端等）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VersionDownloads {
    #[serde(default)]
    pub client: Option<DownloadArtifact>,
    #[serde(default)]
    pub client_mappings: Option<DownloadArtifact>,
    #[serde(default)]
    pub server: Option<DownloadArtifact>,
    #[serde(default)]
    pub server_mappings: Option<DownloadArtifact>,
}

/// 资源索引（Asset Index）指针信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetIndexRef {
    /// 索引名称（如 `19`、`1.21`、`legacy`）
    pub id: String,
    /// 索引 JSON 的 SHA1
    #[serde(default)]
    pub sha1: Option<String>,
    /// 索引 JSON 文件大小
    #[serde(default)]
    pub size: Option<u64>,
    /// 该索引下全部资源对象总字节数
    #[serde(default)]
    pub total_size: Option<u64>,
    /// 索引 JSON 下载 URL
    pub url: String,
}

/// 资源索引文件（`assets/indexes/<id>.json`）内容模型。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AssetIndex {
    /// 逻辑路径到对象哈希的映射表
    #[serde(default)]
    pub objects: BTreeMap<String, AssetObject>,
    /// 老版本虚拟资源目录标志
    #[serde(rename = "virtual", default)]
    pub is_virtual: bool,
    /// 极老版本是否映射到 `resources/`
    #[serde(default)]
    pub map_to_resources: bool,
}

/// 单个资源对象条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetObject {
    /// 对象的 SHA1 哈希（同时也是路径与下载名）
    pub hash: String,
    /// 对象字节大小
    pub size: u64,
}

/// 推荐的 Java 版本描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaVersionInfo {
    /// Mojang 运行时组件名（如 `java-runtime-delta`）
    #[serde(default)]
    pub component: Option<String>,
    /// 要求的主版本号（如 8 / 16 / 17 / 21）
    pub major_version: u32,
}

/// 库的下载信息（包含主 artifact 与按 classifier 索引的 natives）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryDownloads {
    #[serde(default)]
    pub artifact: Option<DownloadArtifact>,
    #[serde(default)]
    pub classifiers: HashMap<String, DownloadArtifact>,
}

/// 老版本 Native JAR 解压排除规则。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LibraryExtract {
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// 单个依赖库条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Library {
    /// Maven 坐标：`group:artifact:version[:classifier][@ext]`
    pub name: String,
    /// 官方结构化下载信息（部分第三方加载器可能省略，改用 `url`）
    #[serde(default)]
    pub downloads: Option<LibraryDownloads>,
    /// 第三方加载器提供的 Maven 仓库根 URL（如 `https://maven.fabricmc.net/`）
    #[serde(default)]
    pub url: Option<String>,
    /// 生效条件规则
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// 老版本按操作系统名称映射的 natives classifier（如 `"windows": "natives-windows"`）
    #[serde(default)]
    pub natives: Option<HashMap<String, String>>,
    /// 解压排除列表
    #[serde(default)]
    pub extract: Option<LibraryExtract>,
}

impl Library {
    /// 判断该依赖库在当前运行环境下是否应当生效。
    pub fn is_allowed(&self, ctx: &RuleContext) -> bool {
        ctx.evaluates_to_allow(&self.rules)
    }

    /// 提取用于 `inheritsFrom` 去重的关键坐标键：`group:artifact[:classifier]`。
    pub fn dedup_key(&self) -> String {
        let without_ext = self.name.split('@').next().unwrap_or(&self.name);
        let parts: Vec<&str> = without_ext.split(':').collect();
        match parts.as_slice() {
            [group, artifact, _version, classifier, ..] => {
                format!("{group}:{artifact}:{classifier}")
            }
            [group, artifact, ..] => format!("{group}:{artifact}"),
            _ => self.name.clone(),
        }
    }

    /// 按 Maven 坐标推导库在 `libraries/` 下的相对路径。
    pub fn maven_relative_path(&self) -> Option<String> {
        maven_coordinate_to_path(&self.name)
    }

    /// 获取该库在当前系统下的主 JAR 相对路径与下载地址（如果是纯 native 声明则返回 `None`）。
    pub fn resolve_main_artifact(&self) -> Option<(String, Option<DownloadArtifact>)> {
        if let Some(downloads) = &self.downloads {
            if let Some(artifact) = &downloads.artifact {
                let rel = artifact
                    .path
                    .clone()
                    .or_else(|| self.maven_relative_path())?;
                return Some((rel, Some(artifact.clone())));
            }
            // 有 downloads 但无 artifact（通常是老版本纯 natives 占位库）
            return None;
        }

        // 无 downloads 字段（如 Fabric/Forge 简写库），通过 Maven 坐标 + 仓库 URL 拼接
        let rel = self.maven_relative_path()?;
        let base_url = self
            .url
            .as_deref()
            .unwrap_or("https://libraries.minecraft.net/");
        let full_url = format!("{}/{}", base_url.trim_end_matches('/'), rel);
        Some((
            rel.clone(),
            Some(DownloadArtifact {
                path: Some(rel),
                sha1: None,
                size: None,
                url: full_url,
            }),
        ))
    }

    /// 获取该库在当前宿主环境下的老式 Native Classifier 产物（若存在）。
    pub fn resolve_native_artifact(&self, ctx: &RuleContext) -> Option<(String, DownloadArtifact)> {
        let natives_map = self.natives.as_ref()?;
        let raw_classifier = natives_map.get(&ctx.os_name).or_else(|| {
            if ctx.os_name == "osx" {
                natives_map.get("macos")
            } else {
                None
            }
        })?;
        let classifier = raw_classifier.replace("${arch}", ctx.arch_bits());

        let downloads = self.downloads.as_ref()?;
        let artifact = downloads.classifiers.get(&classifier)?.clone();
        let rel = artifact.path.clone().or_else(|| {
            // 若 artifact 未附带 path，则以 classifier 拼接 Maven 路径
            let base = self.name.split('@').next().unwrap_or(&self.name);
            let with_cls = format!("{base}:{classifier}");
            maven_coordinate_to_path(&with_cls)
        })?;
        Some((rel, artifact))
    }
}

/// 将 Maven 坐标 `group:artifact:version[:classifier][@ext]` 转换为相对文件路径。
pub fn maven_coordinate_to_path(coord: &str) -> Option<String> {
    let (main_part, ext) = match coord.split_once('@') {
        Some((m, e)) => (m, e),
        None => (coord, "jar"),
    };
    let parts: Vec<&str> = main_part.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let group_path = parts[0].replace('.', "/");
    let artifact = parts[1];
    let version = parts[2];
    let file_name = if parts.len() >= 4 && !parts[3].is_empty() {
        format!("{artifact}-{version}-{}.{ext}", parts[3])
    } else {
        format!("{artifact}-{version}.{ext}")
    };
    Some(format!("{group_path}/{artifact}/{version}/{file_name}"))
}

/// 单字符串或字符串数组（兼容 Mojang `arguments` 中的 `value` 字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    Single(String),
    Multiple(Vec<String>),
}

impl StringOrVec {
    /// 统一展开为字符串切片集合。
    pub fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s],
            Self::Multiple(v) => v,
        }
    }

    /// 按引用遍历所有字符串值。
    pub fn as_slices(&self) -> Vec<&str> {
        match self {
            Self::Single(s) => vec![s.as_str()],
            Self::Multiple(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

/// 单个 JVM 或游戏参数条目（无条件字符串或带 `rules` 的条件参数）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ArgumentEntry {
    /// 简单字符串参数
    Simple(String),
    /// 带规则条件的动态参数
    Conditional {
        rules: Vec<Rule>,
        value: StringOrVec,
    },
}

impl ArgumentEntry {
    /// 在给定规则上下文下展开生效的参数字符串列表。
    pub fn evaluate(&self, ctx: &RuleContext) -> Vec<String> {
        match self {
            Self::Simple(s) => vec![s.clone()],
            Self::Conditional { rules, value } => {
                if ctx.evaluates_to_allow(rules) {
                    value.clone().into_vec()
                } else {
                    Vec::new()
                }
            }
        }
    }
}

/// 1.13+ 新版结构化参数块。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Arguments {
    /// 游戏主程序参数
    #[serde(default)]
    pub game: Vec<ArgumentEntry>,
    /// JVM 启动参数
    #[serde(default)]
    pub jvm: Vec<ArgumentEntry>,
}

/// Minecraft 版本详情 JSON 完整模型（`<version>.json`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionMeta {
    /// 版本 ID（如 `1.21.4` 或 `fabric-loader-0.16.10-1.21.4`）
    pub id: String,
    /// 可选父版本 ID（用于加载器继承原版）
    #[serde(default)]
    pub inherits_from: Option<String>,
    /// 实际使用的客户端 JAR 版本名（继承版本若复用原版 JAR 可指向父 ID）
    #[serde(default)]
    pub jar: Option<String>,
    /// 版本类型（`release` / `snapshot` 等）
    #[serde(rename = "type", default)]
    pub version_type: Option<String>,
    /// 主入口类名（如 `net.minecraft.client.main.Main`）
    #[serde(default)]
    pub main_class: Option<String>,
    /// 1.13+ 参数列表
    #[serde(default)]
    pub arguments: Option<Arguments>,
    /// 1.13 前旧版空格分隔游戏参数
    #[serde(default)]
    pub minecraft_arguments: Option<String>,
    /// 依赖库列表
    #[serde(default)]
    pub libraries: Vec<Library>,
    /// 客户端/服务端产物下载信息
    #[serde(default)]
    pub downloads: Option<VersionDownloads>,
    /// 资源索引指针
    #[serde(default)]
    pub asset_index: Option<AssetIndexRef>,
    /// 资源索引简名
    #[serde(default)]
    pub assets: Option<String>,
    /// 推荐 Java 版本
    #[serde(default)]
    pub java_version: Option<JavaVersionInfo>,
    /// 最低启动器版本要求
    #[serde(default)]
    pub minimum_launcher_version: Option<u32>,
}

impl VersionMeta {
    /// 获取客户端 JAR 所属的版本目录 ID（优先 `jar` 字段，否则 `id`）。
    pub fn client_jar_id(&self) -> &str {
        self.jar.as_deref().unwrap_or(&self.id)
    }

    /// 获取资源索引 ID（优先 `asset_index.id`，其次 `assets`）。
    pub fn assets_index_id(&self) -> Option<&str> {
        self.asset_index
            .as_ref()
            .map(|a| a.id.as_str())
            .or(self.assets.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maven_coordinate_conversion() {
        assert_eq!(
            maven_coordinate_to_path("org.lwjgl:lwjgl:3.3.3").as_deref(),
            Some("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar")
        );
        assert_eq!(
            maven_coordinate_to_path("org.lwjgl:lwjgl:3.3.3:natives-windows").as_deref(),
            Some("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar")
        );
        assert_eq!(
            maven_coordinate_to_path("net.fabricmc:intermediary:1.21.4@jar").as_deref(),
            Some("net/fabricmc/intermediary/1.21.4/intermediary-1.21.4.jar")
        );
    }

    #[test]
    fn parse_modern_and_legacy_arguments() {
        let modern_json = r#"{
            "id": "1.21.4",
            "mainClass": "net.minecraft.client.main.Main",
            "arguments": {
                "game": ["--username", "${auth_player_name}"],
                "jvm": [
                    {
                        "rules": [{"action": "allow", "os": {"name": "windows"}}],
                        "value": "-XX:HeapDumpPath=MojangTricksIntelDriversForPerformance_javaw.exe_minecraft.exe.heapdump"
                    },
                    "-cp",
                    "${classpath}"
                ]
            }
        }"#;
        let modern: VersionMeta = serde_json::from_str(modern_json).expect("解析新版 JSON 失败");
        assert!(modern.arguments.is_some());
        assert!(modern.minecraft_arguments.is_none());

        let legacy_json = r#"{
            "id": "1.12.2",
            "mainClass": "net.minecraft.client.main.Main",
            "minecraftArguments": "--username ${auth_player_name} --version ${version_name}"
        }"#;
        let legacy: VersionMeta = serde_json::from_str(legacy_json).expect("解析旧版 JSON 失败");
        assert!(legacy.arguments.is_none());
        assert_eq!(
            legacy.minecraft_arguments.as_deref(),
            Some("--username ${auth_player_name} --version ${version_name}")
        );
    }
}
