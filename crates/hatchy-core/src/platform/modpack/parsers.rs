//! 多格式整合包探测与清单解析器：
//! 1. Modrinth (`.mrpack` — `modrinth.index.json`)
//! 2. MCBBS / HMCL (`.zip` — `mcbbs.packmeta`)
//! 3. CurseForge (`.zip` — `manifest.json`)
//! 4. MultiMC / Prism Launcher (`.zip` — `mmc-pack.json` + `instance.cfg`)
//! 5. 通用/裸包 (`.zip` — `.minecraft/`、`versions/` 或 `mods/`/`config/` 等特征目录)

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::instance::inspect_version_json_str;
use crate::loader::LoaderKind;
use crate::platform::modpack::archive::{ZipLayout, normalize_dir_prefix, strip_prefix_ci};
use crate::platform::mrpack::MrpackIndex;

/// 识别出的整合包格式枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModpackFormat {
    /// Modrinth `.mrpack` 格式
    Modrinth,
    /// MCBBS / HMCL 格式（含 `mcbbs.packmeta`）
    Mcbbs,
    /// CurseForge 格式（含 `manifest.json`）
    CurseForge,
    /// MultiMC / Prism Launcher 格式（含 `mmc-pack.json`）
    MultiMc,
    /// 通用/裸包客户端压缩包格式
    GenericZip,
}

impl ModpackFormat {
    /// 返回用于在 UI 中展示的中文/品牌标签名。
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Modrinth => "Modrinth",
            Self::Mcbbs => "MCBBS / HMCL",
            Self::CurseForge => "CurseForge",
            Self::MultiMc => "MultiMC / Prism",
            Self::GenericZip => "通用压缩包",
        }
    }
}

/// 整合包自带的可选启动参数与内存提示（映射至单版本独立设置 `hatchy-version.toml`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchHints {
    /// 建议最小内存（MB）
    pub min_memory_mb: Option<u32>,
    /// 建议最大内存（MB）
    pub max_memory_mb: Option<u32>,
    /// 额外 JVM 启动参数
    pub jvm_args: Vec<String>,
    /// 额外游戏启动参数
    pub game_args: Vec<String>,
}

/// 需要联网下载的远程文件描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteModSpec {
    /// Modrinth 直接下载条目
    Direct {
        rel_path: String,
        urls: Vec<String>,
        sha1: Option<String>,
        size: Option<u64>,
    },
    /// CurseForge `projectID` / `fileID` 远程下载条目
    CurseForge {
        project_id: u64,
        file_id: u64,
        required: bool,
    },
}

/// 整合包覆盖文件解压策略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverrideStrategy {
    /// 按给定前缀列表顺序解压覆盖（如 `["overrides/", "client-overrides/"]`、`[".minecraft/"]`）
    Prefixes {
        prefixes: Vec<String>,
        /// MCBBS `force: false` 声明的不可覆盖相对路径集合（小写规范化）
        no_overwrite_paths: HashSet<String>,
    },
    /// 通用/裸包智能覆盖：从游戏根路径（及可选的隔离版本子目录）提取用户游戏文件，自动过滤启动器与全局运行时目录
    GenericGameRoot {
        /// 游戏根前缀（如 `""` 或 `".minecraft/"`）
        game_root_prefix: String,
        /// 若发现 `versions/<版本名>/` 内含版本隔离目录（如 `mods/`、`config/`），记录该版本前缀
        isolated_version_prefix: Option<String>,
    },
}

/// 面向 UI 预览确认页展示的整合包探测结果摘要。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModpackPreview {
    /// 源整合包文件路径
    pub pack_path: PathBuf,
    /// 自动探测出的整合包格式
    pub format: ModpackFormat,
    /// 整合包名称（默认作为建议实例名）
    pub name: String,
    /// 整合包版本号（如有）
    pub version: Option<String>,
    /// 作者（如有）
    pub author: Option<String>,
    /// 简介描述（如有）
    pub description: Option<String>,
    /// 自动识别出的 Minecraft 基础版本号；`None` 表示需要用户在确认页手动选择
    pub mc_version: Option<String>,
    /// 自动识别出的模组加载器类型
    pub loader_kind: LoaderKind,
    /// 自动识别出的模组加载器版本号
    pub loader_version: Option<String>,
    /// 是否已自动识别出可靠的运行环境（MC 版本 + 加载器；为 `false` 时 UI 显示手动选择区）
    pub runtime_auto_detected: bool,
    /// 额外组件提示（如 MCBBS 中的 OptiFine / LiteLoader）
    pub extra_addons: Vec<String>,
    /// 需要联网下载的 Mod / 资源总数
    pub remote_files_count: usize,
    /// 其中依赖 CurseForge API 解析下载的条目数
    pub curseforge_files_count: usize,
    /// 压缩包内待解压覆盖的本地文件数
    pub override_files_count: usize,
    /// 整合包声明的启动内存与 JVM 参数提示
    pub launch_hints: LaunchHints,
    /// 若自动剥离了单层顶层外框目录，记录被剥离的目录名
    pub stripped_top_dir: Option<String>,
    /// 探测阶段的友好提示/警告信息
    pub warnings: Vec<String>,
}

/// 解析完成的完整整合包导入计划（供核心导入引擎执行）。
#[derive(Debug, Clone)]
pub struct ParsedModpack {
    pub preview: ModpackPreview,
    pub layout: ZipLayout,
    pub remote_files: Vec<RemoteModSpec>,
    pub override_strategy: OverrideStrategy,
}

// ============================================================================
// 各格式原始清单反序列化模型
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McbbsPackMeta {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    addons: Vec<McbbsAddon>,
    #[serde(default)]
    files: Vec<McbbsFileEntry>,
    #[serde(default)]
    launch_info: Option<McbbsLaunchInfo>,
}

#[derive(Debug, Deserialize)]
struct McbbsAddon {
    #[serde(default)]
    id: String,
    #[serde(default)]
    version: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McbbsFileEntry {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    path: String,
    #[serde(default = "default_true")]
    force: bool,
    #[serde(alias = "projectID", default)]
    project_id: Option<u64>,
    #[serde(alias = "fileID", default)]
    file_id: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McbbsLaunchInfo {
    #[serde(default)]
    min_memory: Option<u32>,
    #[serde(default)]
    launch_argument: Vec<String>,
    #[serde(default)]
    java_argument: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseForgeManifest {
    #[serde(default)]
    manifest_type: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    overrides: Option<String>,
    #[serde(default)]
    minecraft: Option<CurseForgeMinecraft>,
    #[serde(default)]
    files: Vec<CurseForgeManifestFile>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseForgeMinecraft {
    #[serde(default)]
    version: String,
    #[serde(default)]
    mod_loaders: Vec<CurseForgeModLoader>,
}

#[derive(Debug, Deserialize)]
struct CurseForgeModLoader {
    #[serde(default)]
    id: String,
    #[serde(default)]
    primary: bool,
}

#[derive(Debug, Deserialize)]
struct CurseForgeManifestFile {
    #[serde(rename = "projectID", alias = "projectId")]
    project_id: u64,
    #[serde(rename = "fileID", alias = "fileId")]
    file_id: u64,
    #[serde(default = "default_true")]
    required: bool,
}

#[derive(Debug, Deserialize)]
struct MmcPackJson {
    #[serde(default)]
    components: Vec<MmcComponent>,
}

#[derive(Debug, Deserialize)]
struct MmcComponent {
    #[serde(default)]
    uid: String,
    #[serde(default)]
    version: String,
}

fn default_true() -> bool {
    true
}

// ============================================================================
// 统一探测与解析主入口
// ============================================================================

/// 打开并按优先级自动探测整合包格式，返回完整解析结果（不修改目标实例目录）。
pub fn parse_modpack_from_reader<R: Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    pack_path: &Path,
) -> Result<ParsedModpack> {
    let layout = ZipLayout::scan(archive)?;
    let fallback_name = pack_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("未命名整合包")
        .to_string();

    // 优先级 1：Modrinth (.mrpack) — 存在 modrinth.index.json
    if let Some(raw) = layout.read_text_file(archive, "modrinth.index.json")? {
        return parse_modrinth(&raw, layout, pack_path, &fallback_name);
    }

    // 优先级 2 & 3：MCBBS / HMCL (mcbbs.packmeta) 与 CurseForge (manifest.json)
    let mcbbs_raw = layout.read_text_file(archive, "mcbbs.packmeta")?;
    let cf_raw = layout.read_text_file(archive, "manifest.json")?;
    let parsed_cf = cf_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<CurseForgeManifest>(raw).ok())
        .filter(is_valid_curseforge_manifest);

    if let Some(raw_mcbbs) = mcbbs_raw {
        let meta: McbbsPackMeta = serde_json::from_str(&raw_mcbbs)
            .map_err(|e| CoreError::Loader(format!("解析 mcbbs.packmeta 失败: {e}")))?;

        let has_mcbbs_curse_remote = meta.files.iter().any(|f| {
            f.kind.eq_ignore_ascii_case("curse")
                && f.project_id.unwrap_or(0) > 0
                && f.file_id.unwrap_or(0) > 0
        });
        let has_bundled_override_mods = layout.entries.iter().any(|e| {
            !e.is_dir
                && strip_prefix_ci(&e.logical_path, "overrides/mods/").is_some()
                && e.logical_path.to_ascii_lowercase().ends_with(".jar")
        });

        // HMCL 常同时导出 mcbbs.packmeta 与 manifest.json：
        // 若 mcbbs.packmeta 中没有外部 CurseForge 远程下载项，或所需 Mod 已打包在 overrides/ 中，
        // 优先按 MCBBS 格式解析，避免无谓消耗 CurseForge API 请求。
        if !has_mcbbs_curse_remote || has_bundled_override_mods || parsed_cf.is_none() {
            return parse_mcbbs(meta, layout, pack_path, &fallback_name);
        }
        // 否则（无本地打包 Mod 且明确声明了 CurseForge 远程文件并附带合法 manifest.json）走 CurseForge 解析
        if let Some(cf) = parsed_cf {
            return parse_curseforge(cf, layout, pack_path, &fallback_name);
        }
    }

    if let Some(cf) = parsed_cf {
        return parse_curseforge(cf, layout, pack_path, &fallback_name);
    }

    // 优先级 4：MultiMC / Prism Launcher — 存在 mmc-pack.json
    if let Some(raw_mmc) = layout.read_text_file(archive, "mmc-pack.json")? {
        let instance_cfg = layout.read_text_file(archive, "instance.cfg")?;
        return parse_multimc(
            &raw_mmc,
            instance_cfg.as_deref(),
            layout,
            pack_path,
            &fallback_name,
        );
    }

    // 优先级 5：通用/裸包格式（.minecraft/、versions/ 或 mods/config/resourcepacks/shaderpacks 等）
    parse_generic_zip(archive, layout, pack_path, &fallback_name)
}

/// 从磁盘路径探测并解析整合包。
pub fn parse_modpack_file(pack_path: &Path) -> Result<ParsedModpack> {
    let file = std::fs::File::open(pack_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    parse_modpack_from_reader(&mut archive, pack_path)
}

// ============================================================================
// 1. Modrinth (.mrpack) 解析器
// ============================================================================

fn parse_modrinth(
    raw: &str,
    layout: ZipLayout,
    pack_path: &Path,
    fallback_name: &str,
) -> Result<ParsedModpack> {
    let index: MrpackIndex = serde_json::from_str(raw)
        .map_err(|e| CoreError::Loader(format!("解析 modrinth.index.json 失败: {e}")))?;
    let (mc_version, loader_kind, loader_version) = index.resolve_runtime()?;

    let mut remote_files = Vec::new();
    for f in &index.files {
        if let Some(env) = &f.env
            && env.client.eq_ignore_ascii_case("unsupported")
        {
            continue;
        }
        if f.downloads.is_empty() {
            continue;
        }
        remote_files.push(RemoteModSpec::Direct {
            rel_path: f.path.clone(),
            urls: f.downloads.clone(),
            sha1: f.hashes.get("sha1").cloned(),
            size: (f.file_size > 0).then_some(f.file_size),
        });
    }

    let override_files_count =
        layout.count_files_under("overrides/") + layout.count_files_under("client-overrides/");
    let name = non_empty_or(&index.name, fallback_name);

    let preview = ModpackPreview {
        pack_path: pack_path.to_path_buf(),
        format: ModpackFormat::Modrinth,
        name,
        version: non_empty_opt(&index.version_id),
        author: None,
        description: index.summary.as_deref().and_then(non_empty_opt),
        mc_version: Some(mc_version),
        loader_kind,
        loader_version,
        runtime_auto_detected: true,
        extra_addons: Vec::new(),
        remote_files_count: remote_files.len(),
        curseforge_files_count: 0,
        override_files_count,
        launch_hints: LaunchHints::default(),
        stripped_top_dir: layout.stripped_top_dir.clone(),
        warnings: Vec::new(),
    };

    Ok(ParsedModpack {
        preview,
        layout,
        remote_files,
        override_strategy: OverrideStrategy::Prefixes {
            prefixes: vec!["overrides/".to_string(), "client-overrides/".to_string()],
            no_overwrite_paths: HashSet::new(),
        },
    })
}

// ============================================================================
// 2. MCBBS / HMCL (mcbbs.packmeta) 解析器
// ============================================================================

fn parse_mcbbs(
    meta: McbbsPackMeta,
    layout: ZipLayout,
    pack_path: &Path,
    fallback_name: &str,
) -> Result<ParsedModpack> {
    let mut mc_version: Option<String> = None;
    let mut loader_kind = LoaderKind::Vanilla;
    let mut loader_version: Option<String> = None;
    let mut extra_addons: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for addon in &meta.addons {
        let id = addon.id.trim().to_ascii_lowercase();
        let ver = addon.version.trim().to_string();
        match id.as_str() {
            "game" | "minecraft" | "net.minecraft" => {
                if !ver.is_empty() {
                    mc_version = Some(ver);
                }
            }
            "neoforge" => {
                loader_kind = LoaderKind::NeoForge;
                loader_version = non_empty_opt(&ver);
            }
            "forge" => {
                if loader_kind == LoaderKind::Vanilla {
                    loader_kind = LoaderKind::Forge;
                    loader_version = non_empty_opt(&ver);
                }
            }
            "fabric" | "fabric-loader" => {
                loader_kind = LoaderKind::Fabric;
                loader_version = non_empty_opt(&ver);
            }
            "quilt" | "quilt-loader" => {
                loader_kind = LoaderKind::Quilt;
                loader_version = non_empty_opt(&ver);
            }
            "optifine" => {
                let label = if ver.is_empty() {
                    "OptiFine".to_string()
                } else {
                    format!("OptiFine {ver}")
                };
                extra_addons.push(label);
            }
            "liteloader" => {
                let label = if ver.is_empty() {
                    "LiteLoader".to_string()
                } else {
                    format!("LiteLoader {ver}")
                };
                extra_addons.push(label);
            }
            _ => {}
        }
    }

    if let (Some(mc), Some(lv)) = (&mc_version, &mut loader_version) {
        *lv = normalize_loader_version(loader_kind, mc, lv);
    }

    if !extra_addons.is_empty() {
        warnings.push(format!(
            "整合包声明了附加组件（{}），基础核心与加载器将自动安装，附加组件若未内嵌于 overrides/mods 中需手动补充。",
            extra_addons.join("、")
        ));
    }

    // 处理 launchInfo（minMemory / launchArgument / javaArgument）
    let mut launch_hints = LaunchHints::default();
    if let Some(info) = meta.launch_info {
        if let Some(mem) = info.min_memory.filter(|m| *m >= 256) {
            launch_hints.min_memory_mb = Some(mem);
        }
        launch_hints.jvm_args = info
            .java_argument
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        launch_hints.game_args = info
            .launch_argument
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }

    // 处理 files 列表：区分 addon（overrides 内规则）与 curse（远程 CurseForge 条目）
    let mut no_overwrite_paths = HashSet::new();
    let mut remote_files = Vec::new();
    for f in &meta.files {
        let kind = f.kind.trim().to_ascii_lowercase();
        if kind == "curse" {
            if let (Some(pid), Some(fid)) = (f.project_id, f.file_id)
                && pid > 0
                && fid > 0
            {
                remote_files.push(RemoteModSpec::CurseForge {
                    project_id: pid,
                    file_id: fid,
                    required: f.force,
                });
            }
        } else if !f.force {
            let p = f.path.replace('\\', "/");
            let p = p.trim_start_matches("./").trim_start_matches('/');
            if !p.is_empty() {
                no_overwrite_paths.insert(p.to_ascii_lowercase());
            }
        }
    }

    let override_files_count = layout.count_files_under("overrides/");
    let curseforge_files_count = remote_files.len();
    let runtime_auto_detected =
        mc_version.is_some() && (loader_kind == LoaderKind::Vanilla || loader_version.is_some());

    let preview = ModpackPreview {
        pack_path: pack_path.to_path_buf(),
        format: ModpackFormat::Mcbbs,
        name: non_empty_or(&meta.name, fallback_name),
        version: non_empty_opt(&meta.version),
        author: non_empty_opt(&meta.author),
        description: non_empty_opt(&meta.description),
        mc_version,
        loader_kind,
        loader_version,
        runtime_auto_detected,
        extra_addons,
        remote_files_count: remote_files.len(),
        curseforge_files_count,
        override_files_count,
        launch_hints,
        stripped_top_dir: layout.stripped_top_dir.clone(),
        warnings,
    };

    Ok(ParsedModpack {
        preview,
        layout,
        remote_files,
        override_strategy: OverrideStrategy::Prefixes {
            prefixes: vec!["overrides/".to_string()],
            no_overwrite_paths,
        },
    })
}

// ============================================================================
// 3. CurseForge (manifest.json) 解析器
// ============================================================================

fn is_valid_curseforge_manifest(m: &CurseForgeManifest) -> bool {
    if m.manifest_type.eq_ignore_ascii_case("minecraftModpack") {
        return true;
    }
    m.minecraft
        .as_ref()
        .is_some_and(|mc| !mc.version.trim().is_empty())
        && (!m.files.is_empty()
            || m.minecraft
                .as_ref()
                .is_some_and(|mc| !mc.mod_loaders.is_empty()))
}

fn parse_curseforge(
    manifest: CurseForgeManifest,
    layout: ZipLayout,
    pack_path: &Path,
    fallback_name: &str,
) -> Result<ParsedModpack> {
    let mc = manifest
        .minecraft
        .as_ref()
        .ok_or_else(|| CoreError::Loader("CurseForge manifest.json 缺少 minecraft 字段".into()))?;
    let mc_version = non_empty_opt(&mc.version);

    // 优先选取 primary == true 的加载器条目，否则回退首条
    let chosen_loader = mc
        .mod_loaders
        .iter()
        .find(|l| l.primary)
        .or_else(|| mc.mod_loaders.first());

    let (loader_kind, mut loader_version) = chosen_loader
        .map(|l| parse_curseforge_loader_id(&l.id))
        .unwrap_or((LoaderKind::Vanilla, None));

    if let (Some(mc_v), Some(lv)) = (&mc_version, &mut loader_version) {
        *lv = normalize_loader_version(loader_kind, mc_v, lv);
    }

    let overrides_dir = manifest
        .overrides
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("overrides");
    let overrides_prefix = normalize_dir_prefix(overrides_dir);

    let remote_files: Vec<RemoteModSpec> = manifest
        .files
        .into_iter()
        .filter(|f| f.project_id > 0 && f.file_id > 0)
        .map(|f| RemoteModSpec::CurseForge {
            project_id: f.project_id,
            file_id: f.file_id,
            required: f.required,
        })
        .collect();

    let override_files_count = if overrides_prefix.is_empty() {
        0
    } else {
        layout.count_files_under(&overrides_prefix)
    };
    let curseforge_files_count = remote_files.len();
    let runtime_auto_detected =
        mc_version.is_some() && (loader_kind == LoaderKind::Vanilla || loader_version.is_some());

    let preview = ModpackPreview {
        pack_path: pack_path.to_path_buf(),
        format: ModpackFormat::CurseForge,
        name: non_empty_or(&manifest.name, fallback_name),
        version: non_empty_opt(&manifest.version),
        author: non_empty_opt(&manifest.author),
        description: None,
        mc_version,
        loader_kind,
        loader_version,
        runtime_auto_detected,
        extra_addons: Vec::new(),
        remote_files_count: curseforge_files_count,
        curseforge_files_count,
        override_files_count,
        launch_hints: LaunchHints::default(),
        stripped_top_dir: layout.stripped_top_dir.clone(),
        warnings: Vec::new(),
    };

    let prefixes = if overrides_prefix.is_empty() {
        Vec::new()
    } else {
        vec![overrides_prefix]
    };

    Ok(ParsedModpack {
        preview,
        layout,
        remote_files,
        override_strategy: OverrideStrategy::Prefixes {
            prefixes,
            no_overwrite_paths: HashSet::new(),
        },
    })
}

/// 解析 CurseForge `modLoaders[].id`（如 `forge-47.2.0`、`fabric-0.16.10`、`neoforge-21.1.72`、`quilt-0.26.4`）。
pub fn parse_curseforge_loader_id(raw_id: &str) -> (LoaderKind, Option<String>) {
    let trimmed = raw_id.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = strip_prefix_ci(trimmed, "neoforge-") {
        (LoaderKind::NeoForge, non_empty_opt(rest))
    } else if let Some(rest) = strip_prefix_ci(trimmed, "forge-") {
        (LoaderKind::Forge, non_empty_opt(rest))
    } else if let Some(rest) = strip_prefix_ci(trimmed, "fabric-") {
        (LoaderKind::Fabric, non_empty_opt(rest))
    } else if let Some(rest) = strip_prefix_ci(trimmed, "quilt-") {
        (LoaderKind::Quilt, non_empty_opt(rest))
    } else if lower == "neoforge" {
        (LoaderKind::NeoForge, None)
    } else if lower == "forge" {
        (LoaderKind::Forge, None)
    } else if lower == "fabric" {
        (LoaderKind::Fabric, None)
    } else if lower == "quilt" {
        (LoaderKind::Quilt, None)
    } else {
        (LoaderKind::Vanilla, None)
    }
}

// ============================================================================
// 4. MultiMC / Prism Launcher (mmc-pack.json + instance.cfg) 解析器
// ============================================================================

fn parse_multimc(
    raw_mmc: &str,
    instance_cfg_raw: Option<&str>,
    layout: ZipLayout,
    pack_path: &Path,
    fallback_name: &str,
) -> Result<ParsedModpack> {
    let pack: MmcPackJson = serde_json::from_str(raw_mmc)
        .map_err(|e| CoreError::Loader(format!("解析 mmc-pack.json 失败: {e}")))?;

    let mut mc_version: Option<String> = None;
    let mut loader_kind = LoaderKind::Vanilla;
    let mut loader_version: Option<String> = None;

    for comp in &pack.components {
        let uid = comp.uid.trim().to_ascii_lowercase();
        let ver = comp.version.trim().to_string();
        match uid.as_str() {
            "net.minecraft" => {
                if !ver.is_empty() {
                    mc_version = Some(ver);
                }
            }
            "net.neoforged" | "net.neoforged.neoforge" => {
                loader_kind = LoaderKind::NeoForge;
                loader_version = non_empty_opt(&ver);
            }
            "net.minecraftforge" => {
                if loader_kind == LoaderKind::Vanilla {
                    loader_kind = LoaderKind::Forge;
                    loader_version = non_empty_opt(&ver);
                }
            }
            "net.fabricmc.fabric-loader" => {
                loader_kind = LoaderKind::Fabric;
                loader_version = non_empty_opt(&ver);
            }
            "org.quiltmc.quilt-loader" => {
                loader_kind = LoaderKind::Quilt;
                loader_version = non_empty_opt(&ver);
            }
            _ => {}
        }
    }

    if let (Some(mc), Some(lv)) = (&mc_version, &mut loader_version) {
        *lv = normalize_loader_version(loader_kind, mc, lv);
    }

    let cfg = instance_cfg_raw
        .map(parse_ini_key_values)
        .unwrap_or_default();
    let name = cfg
        .get("name")
        .and_then(|v| non_empty_opt(v))
        .unwrap_or_else(|| fallback_name.to_string());
    let description = cfg.get("notes").and_then(|v| non_empty_opt(v));

    let mut launch_hints = LaunchHints::default();
    let override_mem = cfg
        .get("overridememory")
        .is_none_or(|v| v.eq_ignore_ascii_case("true"));
    if override_mem {
        if let Some(max_mb) = cfg
            .get("maxmemalloc")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|m| *m >= 256)
        {
            launch_hints.max_memory_mb = Some(max_mb);
        }
        if let Some(min_mb) = cfg
            .get("minmemalloc")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|m| *m >= 256)
        {
            launch_hints.min_memory_mb = Some(min_mb);
        }
    }

    let override_jvm = cfg
        .get("overridejavaargs")
        .is_none_or(|v| v.eq_ignore_ascii_case("true"));
    if override_jvm && let Some(raw_args) = cfg.get("jvmargs").and_then(|v| non_empty_opt(v)) {
        launch_hints.jvm_args = crate::instance::split_shell_args(&raw_args);
    }

    let mut prefixes = Vec::new();
    if layout.has_any_file_under(".minecraft/") {
        prefixes.push(".minecraft/".to_string());
    }
    if layout.has_any_file_under("minecraft/") {
        prefixes.push("minecraft/".to_string());
    }
    let override_files_count: usize = prefixes.iter().map(|p| layout.count_files_under(p)).sum();
    let runtime_auto_detected =
        mc_version.is_some() && (loader_kind == LoaderKind::Vanilla || loader_version.is_some());

    let preview = ModpackPreview {
        pack_path: pack_path.to_path_buf(),
        format: ModpackFormat::MultiMc,
        name,
        version: None,
        author: None,
        description,
        mc_version,
        loader_kind,
        loader_version,
        runtime_auto_detected,
        extra_addons: Vec::new(),
        remote_files_count: 0,
        curseforge_files_count: 0,
        override_files_count,
        launch_hints,
        stripped_top_dir: layout.stripped_top_dir.clone(),
        warnings: Vec::new(),
    };

    Ok(ParsedModpack {
        preview,
        layout,
        remote_files: Vec::new(),
        override_strategy: OverrideStrategy::Prefixes {
            prefixes,
            no_overwrite_paths: HashSet::new(),
        },
    })
}

fn parse_ini_key_values(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with('[')
        {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').to_string();
            if !key.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

// ============================================================================
// 5. 通用 / 裸包客户端 ZIP 解析器
// ============================================================================

/// 判定为有效通用 Minecraft 整合包的关键特征目录。
const GENERIC_MARKER_DIRS: &[&str] = &[
    "versions/",
    "mods/",
    "config/",
    "resourcepacks/",
    "shaderpacks/",
    "saves/",
    "defaultconfigs/",
    "kubejs/",
    "scripts/",
];

/// 在通用客户端整合包根目录中应当排除（不复制到目标隔离实例目录）的全局/启动器目录。
const GENERIC_EXCLUDED_TOP_DIRS: &[&str] = &[
    "versions",
    "libraries",
    "assets",
    "runtime",
    "jre",
    "java",
    ".hmcl",
    "pcl",
    "hmcl",
    "logs",
    "crash-reports",
];

fn parse_generic_zip<R: Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    layout: ZipLayout,
    pack_path: &Path,
    fallback_name: &str,
) -> Result<ParsedModpack> {
    // 1. 定位真正的游戏根路径（剥离 .minecraft/ 或 minecraft/ 层级）
    let game_root_prefix = if has_generic_marker_under(&layout, ".minecraft/") {
        ".minecraft/".to_string()
    } else if has_generic_marker_under(&layout, "minecraft/") {
        "minecraft/".to_string()
    } else if has_generic_marker_under(&layout, "") {
        String::new()
    } else {
        return Err(CoreError::Loader(
            "未在压缩包中检测到有效的整合包结构（未找到清单文件或 .minecraft/versions/mods/config 等目录）"
                .into(),
        ));
    };

    // 2. 若存在 versions/<版本名>/<版本名>.json，尝试自动提取基础 MC 版本与加载器信息
    let mut mc_version: Option<String> = None;
    let mut loader_kind = LoaderKind::Vanilla;
    let mut loader_version: Option<String> = None;
    let mut detected_version_dir_name: Option<String> = None;
    let mut isolated_version_prefix: Option<String> = None;
    let mut warnings = Vec::new();

    let versions_prefix = format!("{game_root_prefix}versions/");
    let mut version_json_candidates: Vec<(String, usize)> = Vec::new();
    for e in &layout.entries {
        if e.is_dir {
            continue;
        }
        let Some(rest) = strip_prefix_ci(&e.logical_path, &versions_prefix) else {
            continue;
        };
        let Some((ver_dir, file_name)) = rest.split_once('/') else {
            continue;
        };
        if file_name.contains('/') {
            continue;
        }
        let expected_json = format!("{ver_dir}.json");
        if file_name.eq_ignore_ascii_case(&expected_json) {
            version_json_candidates.push((ver_dir.to_string(), e.index));
        }
    }

    // 优先选择带加载器或包含版本隔离目录（mods/config/saves）的候选版本
    let mut best_candidate: Option<(String, String, LoaderKind, Option<String>, bool, bool)> = None;
    for (ver_dir, idx) in version_json_candidates {
        let mut entry = archive.by_index(idx)?;
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let raw_json = crate::platform::modpack::archive::decode_text_bytes(&bytes);
        let (mc_ver, kind, mut l_ver, has_optifine) = inspect_version_json_str(&raw_json, &ver_dir);
        if let Some(lv) = l_ver.as_mut() {
            *lv = normalize_loader_version(kind, &mc_ver, lv);
        }

        let ver_sub_prefix = format!("{versions_prefix}{ver_dir}/");
        let has_isolated_content = has_isolated_user_content(&layout, &ver_sub_prefix);
        let score_better = match &best_candidate {
            None => true,
            Some((_, _, prev_kind, _, prev_iso, _)) => {
                (has_isolated_content && !*prev_iso)
                    || (has_isolated_content == *prev_iso
                        && kind != LoaderKind::Vanilla
                        && *prev_kind == LoaderKind::Vanilla)
            }
        };
        if score_better {
            best_candidate = Some((
                ver_dir,
                mc_ver,
                kind,
                l_ver,
                has_isolated_content,
                has_optifine,
            ));
        }
    }

    let mut extra_addons = Vec::new();
    if let Some((ver_dir, mc_ver, kind, l_ver, has_isolated, has_optifine)) = best_candidate {
        detected_version_dir_name = Some(ver_dir.clone());
        if is_plausible_mc_version(&mc_ver) {
            mc_version = Some(mc_ver);
        }
        loader_kind = kind;
        loader_version = l_ver;
        if has_isolated {
            isolated_version_prefix = Some(format!("{versions_prefix}{ver_dir}/"));
        }
        if has_optifine {
            extra_addons.push("OptiFine".to_string());
        }
    }

    let strategy = OverrideStrategy::GenericGameRoot {
        game_root_prefix: game_root_prefix.clone(),
        isolated_version_prefix: isolated_version_prefix.clone(),
    };
    let override_files_count = count_generic_extractable_files(&layout, &strategy);

    let runtime_auto_detected =
        mc_version.is_some() && (loader_kind == LoaderKind::Vanilla || loader_version.is_some());

    if !runtime_auto_detected {
        warnings.push(
            "该通用压缩包未包含完整的版本清单，请在下方手动选择目标 Minecraft 版本与 Mod 加载器后再开始导入。"
                .to_string(),
        );
    }

    let suggested_name = detected_version_dir_name
        .filter(|_| {
            fallback_name.eq_ignore_ascii_case(".minecraft")
                || fallback_name.eq_ignore_ascii_case("minecraft")
        })
        .unwrap_or_else(|| fallback_name.to_string());

    let preview = ModpackPreview {
        pack_path: pack_path.to_path_buf(),
        format: ModpackFormat::GenericZip,
        name: suggested_name,
        version: None,
        author: None,
        description: None,
        mc_version,
        loader_kind,
        loader_version,
        runtime_auto_detected,
        extra_addons,
        remote_files_count: 0,
        curseforge_files_count: 0,
        override_files_count,
        launch_hints: LaunchHints::default(),
        stripped_top_dir: layout.stripped_top_dir.clone(),
        warnings,
    };

    Ok(ParsedModpack {
        preview,
        layout,
        remote_files: Vec::new(),
        override_strategy: strategy,
    })
}

fn has_generic_marker_under(layout: &ZipLayout, root_prefix: &str) -> bool {
    GENERIC_MARKER_DIRS.iter().any(|marker| {
        let full = format!("{root_prefix}{marker}");
        layout.has_any_file_under(&full)
    })
}

fn has_isolated_user_content(layout: &ZipLayout, ver_prefix: &str) -> bool {
    const ISOLATED_DIRS: &[&str] = &[
        "mods/",
        "config/",
        "resourcepacks/",
        "shaderpacks/",
        "saves/",
        "defaultconfigs/",
        "kubejs/",
        "scripts/",
    ];
    ISOLATED_DIRS.iter().any(|sub| {
        let full = format!("{ver_prefix}{sub}");
        layout.has_any_file_under(&full)
    }) || layout.has_file(&format!("{ver_prefix}options.txt"))
}

/// 将通用整合包中的单个条目逻辑路径映射到目标实例目录中的相对路径；若应跳过（例如 `libraries/`、`versions/<ver>.jar`、`HMCL.exe`），返回 `None`。
pub fn map_generic_entry_to_rel_path<'a>(
    logical_path: &'a str,
    game_root_prefix: &str,
    isolated_version_prefix: Option<&str>,
) -> Option<&'a str> {
    // 1. 优先匹配隔离版本子目录内的用户文件（排除该版本自带的 <ver>.json / <ver>.jar / natives）
    if let Some(ver_prefix) = isolated_version_prefix
        && let Some(rel) = strip_prefix_ci(logical_path, ver_prefix)
    {
        if rel.is_empty() {
            return None;
        }
        let lower = rel.to_ascii_lowercase();
        // 排除版本核心 JSON/JAR 与本地库目录，这些由标准安装器重新生成
        if !rel.contains('/') && (lower.ends_with(".json") || lower.ends_with(".jar")) {
            return None;
        }
        if lower.starts_with("natives/") || lower.contains("-natives/") {
            return None;
        }
        return Some(rel);
    }

    // 2. 其次匹配游戏根目录下的用户文件与目录
    let rel = strip_prefix_ci(logical_path, game_root_prefix)?;
    if rel.is_empty() {
        return None;
    }

    if let Some((top, _)) = rel.split_once('/') {
        let top_lower = top.to_ascii_lowercase();
        if GENERIC_EXCLUDED_TOP_DIRS.iter().any(|ex| *ex == top_lower) {
            return None;
        }
        return Some(rel);
    }

    // 根目录直接文件：仅保留常见 Minecraft 游戏配置文件，排除启动器可执行文件与说明垃圾
    let lower = rel.to_ascii_lowercase();
    let keep_root_file = matches!(
        lower.as_str(),
        "options.txt"
            | "optionsof.txt"
            | "optionsshaders.txt"
            | "servers.dat"
            | "servers.dat_old"
            | "hotbar.nbt"
    ) || lower.ends_with(".cfg")
        || lower.ends_with(".toml")
        || lower.ends_with(".properties");
    keep_root_file.then_some(rel)
}

fn count_generic_extractable_files(layout: &ZipLayout, strategy: &OverrideStrategy) -> usize {
    let OverrideStrategy::GenericGameRoot {
        game_root_prefix,
        isolated_version_prefix,
    } = strategy
    else {
        return 0;
    };
    layout
        .entries
        .iter()
        .filter(|e| {
            !e.is_dir
                && map_generic_entry_to_rel_path(
                    &e.logical_path,
                    game_root_prefix,
                    isolated_version_prefix.as_deref(),
                )
                .is_some()
        })
        .count()
}

fn is_plausible_mc_version(ver: &str) -> bool {
    let v = ver.trim();
    if v.is_empty() || v.len() > 32 {
        return false;
    }
    let first = v.as_bytes()[0];
    first.is_ascii_digit()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// 规范化加载器版本号（例如从 Forge 版本 `1.20.1-47.2.0` 中剥离前置 `1.20.1-`）。
fn normalize_loader_version(kind: LoaderKind, mc_version: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if matches!(kind, LoaderKind::Forge | LoaderKind::NeoForge) {
        let prefix = format!("{mc_version}-");
        if let Some(stripped) = trimmed.strip_prefix(&prefix)
            && !stripped.is_empty()
        {
            return stripped.to_string();
        }
    }
    trimmed.to_string()
}

fn non_empty_opt(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn non_empty_or(s: &str, fallback: &str) -> String {
    non_empty_opt(s).unwrap_or_else(|| fallback.to_string())
}
