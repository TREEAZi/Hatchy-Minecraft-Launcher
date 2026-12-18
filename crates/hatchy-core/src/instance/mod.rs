//! 严格实例目录隔离、跨平台默认游戏目录探测、动态 `versions/` 扫描、单版本独立配置与本地 Mod 管理。

pub mod junction;
pub mod mod_meta;
pub mod settings;

pub use junction::{
    AutoLinkSummary, ExistingDirStrategy, JunctionLinkReport, ResourceLinkStatus,
    SharedResourceKind, apply_shared_resource_links_to_version, create_resource_junction,
    detach_all_junctions_in_dir, inspect_resource_link, is_junction_or_symlink,
    paths_point_to_same_dir, read_junction_target, remove_resource_junction,
};
pub use mod_meta::{
    LocalModMetadata, default_mod_icon_cache_dir, inspect_local_mod_jar,
    inspect_local_mod_jars_batch, inspect_local_mod_jars_streaming, load_mod_meta_disk_cache,
    merge_mod_meta_disk_cache, mod_file_fingerprint, save_mod_meta_disk_cache,
};
pub use settings::{VERSION_SETTINGS_FILE, VersionJavaMode, VersionSettings, split_shell_args};

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};
use crate::loader::{LoaderKind, sanitize_instance_dir_name};

/// 纯净原版实例必需的标准隔离子目录（不包含 `mods` / `config` / `shaderpacks`）。
pub const VANILLA_SUBDIRS: &[&str] = &["saves", "resourcepacks", "screenshots", "logs"];

/// 模组加载器（Fabric / Quilt / NeoForge / Forge）实例专属子目录。
pub const MODDED_SUBDIRS: &[&str] = &["mods", "config"];

/// 光影支持（OptiFine / Iris / Oculus 等）实例专属子目录。
pub const SHADER_SUBDIR: &str = "shaderpacks";

/// 完整隔离实例可能包含的全部子目录集合（兼容参考）。
pub const ISOLATED_SUBDIRS: &[&str] = &[
    "mods",
    "config",
    "saves",
    "resourcepacks",
    "shaderpacks",
    "screenshots",
    "logs",
];

/// 返回当前操作系统的标准 Minecraft 默认游戏目录路径（不会自动创建目录）：
/// - Windows：`%APPDATA%\.minecraft`
/// - macOS：`~/Library/Application Support/minecraft`
/// - Linux：`~/.minecraft`
pub fn default_minecraft_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join(".minecraft"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|p| PathBuf::from(p).join("Library/Application Support/minecraft"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".minecraft"))
    }
}

/// 探测本机已存在的默认 Minecraft 游戏根目录列表（按优先级去重，不自动创建目录）：
/// 1. 启动器可执行文件所在目录下的 `.minecraft`
/// 2. 启动器当前工作目录下的 `.minecraft`
/// 3. 操作系统标准默认目录（Windows `%APPDATA%\.minecraft` 等）
pub fn detect_default_minecraft_dirs() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe_path) = std::env::current_exe()
        && let Some(exe_dir) = exe_path.parent()
    {
        candidates.push(exe_dir.join(".minecraft"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(".minecraft"));
    }
    if let Some(sys_default) = default_minecraft_dir() {
        candidates.push(sys_default);
    }

    let mut found: Vec<PathBuf> = Vec::new();
    for dir in candidates {
        if !dir.is_dir() {
            continue;
        }
        if found
            .iter()
            .any(|existing| paths_point_to_same_dir(existing, &dir))
        {
            continue;
        }
        found.push(dir);
    }
    found
}

/// 单个实例的隔离目录布局句柄。
#[derive(Debug, Clone)]
pub struct InstanceLayout {
    /// 实例独立根目录（传入 Minecraft `--gameDir`）
    pub root: PathBuf,
}

/// 单个实例隔离目录中的内容统计摘要。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InstanceContentStats {
    /// 已启用的 Mod 数量（`.jar`）
    pub enabled_mods: usize,
    /// 已禁用的 Mod 数量（`.jar.disabled`）
    pub disabled_mods: usize,
    /// 存档世界数量（`saves/` 下包含 `level.dat` 的子目录）
    pub saves_count: usize,
    /// 资源包数量
    pub resourcepacks_count: usize,
    /// 光影包数量
    pub shaderpacks_count: usize,
}

/// 从 `<game_dir>/versions/` 动态扫描发现的单个游戏版本实例。
#[derive(Debug, Clone)]
pub struct ScannedVersion {
    /// 版本目录名（同时也是展示实例名，如 `Minecraft · 26.3`、`NeoForge226.1 · 26.3`、`1.21.4`）
    pub name: String,
    /// 实际对应的 Minecraft 基础版本号（用于 Java 自动匹配与 Modrinth 版本筛选）
    pub mc_version: String,
    /// 检测到的模组加载器类型
    pub loader_kind: LoaderKind,
    /// 检测到的加载器版本号（原版为 `None`）
    pub loader_version: Option<String>,
    /// 该版本的独立隔离目录（`<game_dir>/versions/<name>`）
    pub version_dir: PathBuf,
    /// 是否检测到光影加载支持（OptiFine 加载器或已安装 Iris / Oculus / OptiFine / Canvas 等光影模组）
    pub has_shader_support: bool,
    /// 当前目录的 Mod/存档统计
    pub stats: InstanceContentStats,
}

impl ScannedVersion {
    /// 版本目录下是否真实存在 `mods/` 文件夹（用于决定是否展示「模组管理」菜单与相关入口）。
    pub fn has_mods_dir(&self) -> bool {
        self.version_dir.join("mods").is_dir()
    }

    /// 版本目录下是否真实存在 `config/` 文件夹。
    pub fn has_config_dir(&self) -> bool {
        self.version_dir.join("config").is_dir()
    }

    /// 版本目录下是否真实存在 `saves/` 文件夹。
    pub fn has_saves_dir(&self) -> bool {
        self.version_dir.join("saves").is_dir()
    }

    /// 版本目录下是否真实存在 `resourcepacks/` 文件夹。
    pub fn has_resourcepacks_dir(&self) -> bool {
        self.version_dir.join("resourcepacks").is_dir()
    }

    /// 版本目录下是否真实存在 `shaderpacks/` 文件夹。
    pub fn has_shaderpacks_dir(&self) -> bool {
        self.version_dir.join("shaderpacks").is_dir()
    }

    /// 版本目录下是否真实存在 `screenshots/` 文件夹。
    pub fn has_screenshots_dir(&self) -> bool {
        self.version_dir.join("screenshots").is_dir()
    }

    /// 版本目录下是否真实存在 `logs/` 文件夹。
    pub fn has_logs_dir(&self) -> bool {
        self.version_dir.join("logs").is_dir()
    }

    /// 该版本是否支持 Mod（仅 Fabric / Quilt / NeoForge / Forge 返回 `true`，纯原版返回 `false`）。
    pub fn supports_mods(&self) -> bool {
        self.loader_kind != LoaderKind::Vanilla
    }

    /// 该版本是否支持光影包（仅含 OptiFine 或已安装光影模组时返回 `true`）。
    pub fn supports_shaders(&self) -> bool {
        self.has_shader_support
    }

    /// 返回友好的加载器展示标签（如 `Vanilla`、`Fabric 0.16.10`、`NeoForge 226.1`）。
    pub fn loader_display(&self) -> String {
        match &self.loader_version {
            Some(ver) => format!("{} {ver}", self.loader_kind.display_name()),
            None => self.loader_kind.display_name().to_string(),
        }
    }
}

/// 单个本地 Mod 文件条目（位于 `<version_dir>/mods/`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModFileEntry {
    /// 文件全名（含 `.jar` 或 `.jar.disabled`）
    pub file_name: String,
    /// 展示名（去除 `.jar` / `.jar.disabled` 后缀）
    pub display_name: String,
    /// 绝对路径
    pub path: PathBuf,
    /// 是否处于启用状态
    pub enabled: bool,
    /// 文件大小（字节）
    pub size_bytes: u64,
}

impl InstanceLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn for_instance(data_dir: &Path, instance_id: &str) -> Self {
        Self {
            root: data_dir
                .join("instances")
                .join(sanitize_dir_segment(instance_id)),
        }
    }

    /// 按实例实际能力按需创建隔离目录：
    /// - 原版仅创建 `saves` / `resourcepacks` / `screenshots` / `logs`
    /// - 加载器实例额外创建 `mods` / `config`
    /// - 具备光影加载能力的实例才创建 `shaderpacks`
    pub fn ensure_directories_for(
        &self,
        supports_mods: bool,
        supports_shaders: bool,
    ) -> Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let ensure_subdir = |sub: &str| -> Result<()> {
            let p = self.root.join(sub);
            // 已存在 Junction 联接点时直接保留（不覆盖或报错）
            if junction::is_junction_or_symlink(&p) {
                return Ok(());
            }
            std::fs::create_dir_all(&p)?;
            Ok(())
        };
        for sub in VANILLA_SUBDIRS {
            ensure_subdir(sub)?;
        }
        if supports_mods {
            for sub in MODDED_SUBDIRS {
                ensure_subdir(sub)?;
            }
        }
        if supports_shaders {
            ensure_subdir(SHADER_SUBDIR)?;
        }
        Ok(())
    }

    /// 确保该实例的根目录及全部隔离标准子目录均已创建（用于完整测试或全功能实例初始化）。
    pub fn ensure_directories(&self) -> Result<()> {
        self.ensure_directories_for(true, true)
    }

    pub fn mods_dir(&self) -> PathBuf {
        self.root.join("mods")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.root.join("config")
    }

    pub fn saves_dir(&self) -> PathBuf {
        self.root.join("saves")
    }

    pub fn resourcepacks_dir(&self) -> PathBuf {
        self.root.join("resourcepacks")
    }

    pub fn shaderpacks_dir(&self) -> PathBuf {
        self.root.join("shaderpacks")
    }

    /// 扫描统计该隔离实例当前的 Mod、存档、资源包与光影包数量。
    pub fn inspect_stats(&self) -> InstanceContentStats {
        let mut stats = InstanceContentStats::default();

        if let Ok(entries) = std::fs::read_dir(self.mods_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file()
                    && let Some(name) = path.file_name().and_then(|n| n.to_str())
                {
                    let lower = name.to_ascii_lowercase();
                    if lower.ends_with(".jar") {
                        stats.enabled_mods += 1;
                    } else if lower.ends_with(".jar.disabled") {
                        stats.disabled_mods += 1;
                    }
                }
            }
        }

        if let Ok(entries) = std::fs::read_dir(self.saves_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && path.join("level.dat").is_file() {
                    stats.saves_count += 1;
                }
            }
        }

        stats.resourcepacks_count = count_visible_entries(&self.resourcepacks_dir());
        stats.shaderpacks_count = count_visible_entries(&self.shaderpacks_dir());

        stats
    }
}

/// 实时扫描 `<game_dir>/versions/` 目录，自动识别所有有效游戏版本（不依赖 `instances.toml`）。
pub fn scan_game_dir_versions(game_dir: &Path) -> Vec<ScannedVersion> {
    let versions_dir = game_dir.join("versions");
    let Ok(entries) = std::fs::read_dir(&versions_dir) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    for entry in entries.flatten() {
        let version_dir = entry.path();
        if !version_dir.is_dir() {
            continue;
        }
        let Some(name) = version_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };

        let json_path = version_dir.join(format!("{name}.json"));
        if !json_path.is_file() {
            continue;
        }

        let (mc_version, loader_kind, loader_version, has_optifine) =
            inspect_version_json(&json_path, &name);
        let supports_mods = loader_kind != LoaderKind::Vanilla;
        let has_shader_support =
            has_optifine || (supports_mods && detect_shader_mod_in_dir(&version_dir));
        let stats = InstanceLayout::new(&version_dir).inspect_stats();

        found.push(ScannedVersion {
            name,
            mc_version,
            loader_kind,
            loader_version,
            version_dir,
            has_shader_support,
            stats,
        });
    }

    // 按名称倒序排列，通常新版本在前
    found.sort_by(|a, b| b.name.cmp(&a.name));
    found
}

/// 列出指定版本隔离目录 `mods/` 下的所有 Mod 文件（按名称排序）。
pub fn list_mods(version_dir: &Path) -> Vec<ModFileEntry> {
    let mods_dir = version_dir.join("mods");
    let Ok(entries) = std::fs::read_dir(&mods_dir) else {
        return Vec::new();
    };

    let mut mods = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let lower = file_name.to_ascii_lowercase();
        let (enabled, display_name) = if lower.ends_with(".jar") {
            let trimmed = file_name[..file_name.len() - 4].to_string();
            (true, trimmed)
        } else if lower.ends_with(".jar.disabled") {
            let trimmed = file_name[..file_name.len() - 13].to_string();
            (false, trimmed)
        } else {
            continue;
        };

        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        mods.push(ModFileEntry {
            file_name,
            display_name,
            path,
            enabled,
            size_bytes,
        });
    }

    mods.sort_by(|a, b| {
        b.enabled.cmp(&a.enabled).then_with(|| {
            a.display_name
                .to_lowercase()
                .cmp(&b.display_name.to_lowercase())
        })
    });
    mods
}

/// 切换本地 Mod 的启用/禁用状态（`.jar` ↔ `.jar.disabled` 重命名）。
pub fn toggle_mod_enabled(mod_path: &Path) -> Result<PathBuf> {
    let file_name = mod_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let lower = file_name.to_ascii_lowercase();
    let new_name = if lower.ends_with(".jar.disabled") {
        file_name[..file_name.len() - ".disabled".len()].to_string()
    } else if lower.ends_with(".jar") {
        format!("{file_name}.disabled")
    } else {
        return Ok(mod_path.to_path_buf());
    };

    let dest = mod_path.with_file_name(new_name);
    std::fs::rename(mod_path, &dest)?;
    Ok(dest)
}

/// 删除指定本地 Mod 文件。
pub fn delete_mod(mod_path: &Path) -> Result<()> {
    if mod_path.exists() {
        std::fs::remove_file(mod_path)?;
    }
    Ok(())
}

/// 安全重命名某个已扫描的游戏版本实例：
/// 1. 清洗目标名称并校验非空、非同名、无目标冲突；
/// 2. 重命名版本目录 `<game_dir>/versions/<old>` → `<new>`；
/// 3. 同步重命名内部 `<old>.json` / `<old>.jar` 并更新 JSON 顶层 `"id"` 字段；
/// 4. 返回最终清洗后的新版本目录名。
pub fn rename_version_instance(
    game_dir: &Path,
    old_name: &str,
    new_name_raw: &str,
) -> Result<String> {
    if !is_safe_single_segment(old_name) {
        return Err(CoreError::Instance("原版本目录名包含非法路径字符".into()));
    }
    let trimmed = new_name_raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Instance("新版本名称不能为空".into()));
    }
    let new_name = sanitize_instance_dir_name(trimmed);
    if !is_safe_single_segment(&new_name) {
        return Err(CoreError::Instance("新版本名称不合法".into()));
    }
    if new_name == old_name {
        return Err(CoreError::Instance("新名称与当前版本名称相同".into()));
    }

    let versions_root = game_dir.join("versions");
    let old_dir = versions_root.join(old_name);
    let new_dir = versions_root.join(&new_name);
    if !old_dir.is_dir() {
        return Err(CoreError::Instance(format!(
            "源版本目录不存在：{}",
            old_dir.display()
        )));
    }
    if new_dir.exists() {
        return Err(CoreError::Instance(format!(
            "目标名称「{new_name}」已存在，请换一个名称"
        )));
    }

    std::fs::rename(&old_dir, &new_dir)?;

    // 同步重命名内部 <name>.json 与可选的 <name>.jar
    let old_json = new_dir.join(format!("{old_name}.json"));
    let new_json = new_dir.join(format!("{new_name}.json"));
    if old_json.is_file() {
        std::fs::rename(&old_json, &new_json)?;
        if let Ok(raw) = std::fs::read_to_string(&new_json)
            && let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(obj) = val.as_object_mut()
        {
            // 若原 JSON 没有 jar/inheritsFrom/hatchyBaseVersion，保留原 id 到 hatchyBaseVersion 避免丢失版本识别
            if !obj.contains_key("hatchyBaseVersion")
                && !obj.contains_key("inheritsFrom")
                && !obj.contains_key("jar")
                && let Some(orig_id) = obj.get("id").and_then(|v| v.as_str()).map(str::to_string)
            {
                obj.insert(
                    "hatchyBaseVersion".to_string(),
                    serde_json::Value::String(orig_id),
                );
            }
            obj.insert(
                "id".to_string(),
                serde_json::Value::String(new_name.clone()),
            );
            if let Ok(pretty) = serde_json::to_string_pretty(&val) {
                let _ = std::fs::write(&new_json, pretty);
            }
        }
    }

    let old_jar = new_dir.join(format!("{old_name}.jar"));
    let new_jar = new_dir.join(format!("{new_name}.jar"));
    if old_jar.is_file() {
        let _ = std::fs::rename(&old_jar, &new_jar);
    }

    Ok(new_name)
}

/// 安全删除 `<game_dir>/versions/<version_name>` 整个版本隔离目录（防路径穿越）。
pub fn delete_version_instance(game_dir: &Path, version_name: &str) -> Result<()> {
    if !is_safe_single_segment(version_name) {
        return Err(CoreError::Instance(
            "版本目录名包含非法路径字符，拒绝删除".into(),
        ));
    }
    let target = game_dir.join("versions").join(version_name);
    if !target.is_dir() {
        return Err(CoreError::Instance(format!(
            "目标版本目录不存在：{}",
            target.display()
        )));
    }
    // 删除版本目录前，必须先安全拆除其中全部 Junction 联接点，100% 防止误删共享源目录中的资源文件
    junction::detach_all_junctions_in_dir(&target)?;
    std::fs::remove_dir_all(&target)?;
    Ok(())
}

fn is_safe_single_segment(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
}

/// 探测指定版本目录的实际能力：返回 `(supports_mods, supports_shaders)`。
pub fn detect_version_capabilities(version_dir: &Path, json_path: &Path) -> (bool, bool) {
    let dir_name = version_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let (_, loader_kind, _, has_optifine) = inspect_version_json(json_path, dir_name);
    let supports_mods = loader_kind != LoaderKind::Vanilla;
    let supports_shaders = has_optifine || (supports_mods && detect_shader_mod_in_dir(version_dir));
    (supports_mods, supports_shaders)
}

/// 检查版本隔离目录的 `mods/` 下是否已安装启用状态的光影加载 Mod（如 Iris / Oculus / OptiFine / Canvas）。
fn detect_shader_mod_in_dir(version_dir: &Path) -> bool {
    let mods_dir = version_dir.join("mods");
    let Ok(entries) = std::fs::read_dir(&mods_dir) else {
        return false;
    };
    const SHADER_MOD_KEYWORDS: &[&str] = &["iris", "oculus", "optifine", "optifabric", "canvas"];
    for entry in entries.flatten() {
        if !entry.path().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(|s| s.to_ascii_lowercase()) else {
            continue;
        };
        if name.ends_with(".jar") && SHADER_MOD_KEYWORDS.iter().any(|kw| name.contains(kw)) {
            return true;
        }
    }
    false
}

/// 从版本 JSON 文件路径中智能推断基础 MC 版本号、模组加载器与 OptiFine 光影能力。
fn inspect_version_json(
    json_path: &Path,
    dir_name: &str,
) -> (String, LoaderKind, Option<String>, bool) {
    let Ok(raw) = std::fs::read_to_string(json_path) else {
        return (dir_name.to_string(), LoaderKind::Vanilla, None, false);
    };
    inspect_version_json_str(&raw, dir_name)
}

/// 从版本 JSON 原文字符串中智能推断基础 MC 版本号、模组加载器与 OptiFine 光影能力。
///
/// 兼容全部主流启动器与安装器格式：
/// 1. Hatchy 自身写入的 `hatchyLoaderKind` / `hatchyLoaderVersion`
/// 2. HMCL / PCL2 / Prism / MultiMC 的 `patches` 数组结构（`game` / `fabric` / `quilt` / `neoforge` / `forge` / `optifine`）
/// 3. 现代 NeoForge / Forge（1.17+ `BootstrapLauncher`）的 `--fml.neoForgeVersion` / `--fml.forgeVersion` 启动参数
/// 4. 经典 Fabric / Quilt / NeoForge / Forge 的 `mainClass`、`libraries` 与老版 `FMLTweaker`
pub fn inspect_version_json_str(
    raw: &str,
    dir_name: &str,
) -> (String, LoaderKind, Option<String>, bool) {
    let lower_raw = raw.to_ascii_lowercase();
    let has_optifine =
        lower_raw.contains("optifine") || dir_name.to_ascii_lowercase().contains("optifine");
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (
            dir_name.to_string(),
            LoaderKind::Vanilla,
            None,
            has_optifine,
        );
    };

    // 1. 推断基础 MC 版本号（优先 Hatchy 标记 → HMCL/PCL2 `patches[id="game"].version` → `inheritsFrom` → `jar` → 目录名提取）
    let patch_game_version = val
        .get("patches")
        .and_then(|p| p.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|item| {
                let id = item.get("id").and_then(|v| v.as_str())?;
                if id.eq_ignore_ascii_case("game") || id.eq_ignore_ascii_case("net.minecraft") {
                    item.get("version")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                } else {
                    None
                }
            })
        });

    let mc_version = val
        .get("hatchyBaseVersion")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or(patch_game_version)
        .or_else(|| {
            val.get("inheritsFrom")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .or_else(|| {
            val.get("clientVersion")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .or_else(|| val.get("jar").and_then(|v| v.as_str()).map(str::to_string))
        .unwrap_or_else(|| {
            dir_name
                .rsplit('·')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(dir_name)
                .to_string()
        });

    // 2. 优先读取 Hatchy 安装时写入的显式加载器标记
    if let Some(kind_str) = val.get("hatchyLoaderKind").and_then(|v| v.as_str()) {
        let kind = LoaderKind::from_slug(kind_str);
        if kind != LoaderKind::Vanilla {
            let ver = val
                .get("hatchyLoaderVersion")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            return (mc_version, kind, ver, has_optifine);
        }
    }

    // 提前汇总顶层及 patches 内的全部 game 参数、mainClass 与 libraries，供后续精准区分 NeoForge 1.20.1 与 Forge
    let game_args = collect_all_game_args(&val);
    let mut main_classes = String::new();
    let mut libs_str = String::new();
    collect_main_class_and_libs(&val, &mut main_classes, &mut libs_str);
    let main_lower = main_classes.to_ascii_lowercase();
    let libs_lower = libs_str.to_ascii_lowercase();
    let has_neoforge_sig =
        has_neoforge_runtime_signature(&main_lower, &libs_lower, &game_args, &lower_raw);

    // 3. 解析 HMCL / PCL2 / Prism 的 `patches` 数组
    //    注意：1.20.1 NeoForge（47.1.x）分叉自 Forge，部分第三方启动器在 patches 中仍使用 `id: "forge"`，
    //    必须结合运行时 `net.neoforged` 库/坐标特征与是否同表存在 neoforge patch 综合判定，避免误判为 Forge。
    if let Some(patches) = val.get("patches").and_then(|p| p.as_array()) {
        let mut forge_patch_ver: Option<Option<String>> = None;
        for item in patches {
            let Some(pid) = item.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let ver = item
                .get("version")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let pid_lower = pid.to_ascii_lowercase();
            match pid_lower.as_str() {
                "quilt" | "org.quiltmc.quilt-loader" => {
                    return (mc_version, LoaderKind::Quilt, ver, has_optifine);
                }
                "fabric" | "net.fabricmc.fabric-loader" => {
                    return (mc_version, LoaderKind::Fabric, ver, has_optifine);
                }
                "neoforge" | "net.neoforged" | "net.neoforged.neoforge" | "net.neoforged.forge" => {
                    return (mc_version, LoaderKind::NeoForge, ver, has_optifine);
                }
                "forge" | "net.minecraftforge" => {
                    forge_patch_ver = Some(ver);
                }
                _ if pid_lower.contains("neoforge") => {
                    return (mc_version, LoaderKind::NeoForge, ver, has_optifine);
                }
                _ => {}
            }
        }
        if let Some(ver) = forge_patch_ver {
            let kind = if has_neoforge_sig {
                LoaderKind::NeoForge
            } else {
                LoaderKind::Forge
            };
            return (mc_version, kind, ver, has_optifine);
        }
    }

    // 4. 解析 `arguments.game`（以及 `patches[*].arguments.game`）中的 FML 参数
    if let Some(nf_ver) = find_arg_value(&game_args, "--fml.neoForgeVersion") {
        return (mc_version, LoaderKind::NeoForge, Some(nf_ver), has_optifine);
    }
    if let Some(fg_ver) = find_arg_value(&game_args, "--fml.forgeVersion") {
        // 1.20.1 NeoForge（47.1.x）沿用 `--fml.forgeVersion`，且 `--fml.forgeGroup` 有时仍保留
        // `"net.minecraftforge"` 以兼容 Forge Mod，因此必须结合 `libraries` / `net.neoforged` 特征判断。
        let kind = if has_neoforge_sig {
            LoaderKind::NeoForge
        } else {
            LoaderKind::Forge
        };
        return (mc_version, kind, Some(fg_ver), has_optifine);
    }

    // 5. 扫描顶层与 patches 内的 `mainClass` 与 `libraries`（Quilt 优先于 Fabric，因 Quilt 常携带 fabric 兼容库）
    if main_lower.contains("quiltmc") || libs_lower.contains("org.quiltmc:quilt-loader:") {
        let ver = extract_lib_version(&libs_str, "org.quiltmc:quilt-loader:");
        return (mc_version, LoaderKind::Quilt, ver, has_optifine);
    }
    if main_lower.contains("fabricmc") || libs_lower.contains("net.fabricmc:fabric-loader:") {
        let ver = extract_lib_version(&libs_str, "net.fabricmc:fabric-loader:");
        return (mc_version, LoaderKind::Fabric, ver, has_optifine);
    }
    if has_neoforge_sig {
        let ver = extract_lib_version(&libs_str, "net.neoforged:neoforge:")
            .or_else(|| extract_lib_version(&libs_str, "net.neoforged:forge:"))
            .or_else(|| extract_lib_version(&libs_str, "net.neoforged:fmlloader:"))
            .or_else(|| extract_lib_version(&libs_str, "net.neoforged.fancymodloader:loader:"))
            .map(|v| strip_mc_prefix_from_loader_ver(&v, &mc_version));
        return (mc_version, LoaderKind::NeoForge, ver, has_optifine);
    }
    if main_lower.contains("minecraftforge")
        || libs_lower.contains("net.minecraftforge:forge:")
        || libs_lower.contains("net.minecraftforge:fmlloader:")
        || libs_lower.contains("net.minecraftforge:fmlcore:")
        || lower_raw.contains("fmltweaker")
    {
        let ver = extract_lib_version(&libs_str, "net.minecraftforge:forge:")
            .or_else(|| extract_lib_version(&libs_str, "net.minecraftforge:fmlloader:"))
            .map(|v| strip_mc_prefix_from_loader_ver(&v, &mc_version));
        return (mc_version, LoaderKind::Forge, ver, has_optifine);
    }

    (mc_version, LoaderKind::Vanilla, None, has_optifine)
}

/// 综合检测版本 JSON 是否属于 NeoForge（特别覆盖 1.20.1 `47.1.x` 早期沿用 Forge 启动参数但核心运行库位于 `net.neoforged` 的情形）。
fn has_neoforge_runtime_signature(
    main_lower: &str,
    libs_lower: &str,
    game_args: &[String],
    lower_raw: &str,
) -> bool {
    if main_lower.contains("neoforged") || main_lower.contains("neoforge") {
        return true;
    }
    if find_arg_value(game_args, "--fml.neoForgeVersion").is_some() {
        return true;
    }
    if find_arg_value(game_args, "--fml.forgeGroup")
        .is_some_and(|g| g.to_ascii_lowercase().contains("neoforged"))
    {
        return true;
    }
    const NEOFORGE_LIB_SIGNATURES: &[&str] = &[
        "net.neoforged:neoforge:",
        "net.neoforged:forge:",
        "net.neoforged:fmlloader:",
        "net.neoforged:fmlcore:",
        "net.neoforged:javafmllanguage:",
        "net.neoforged.fancymodloader:",
        "/net/neoforged/forge/",
        "/net/neoforged/neoforge/",
        "maven.neoforged.net",
    ];
    if NEOFORGE_LIB_SIGNATURES
        .iter()
        .any(|sig| libs_lower.contains(sig))
    {
        return true;
    }
    // 兜底：若 JSON 原文显式包含 `neoforge` / `net.neoforged`（例如精简版/继承式 JSON）
    lower_raw.contains("net.neoforged") || lower_raw.contains("neoforge")
}

/// 从形如 `1.20.1-47.1.106` 的 Maven 库版本号中剥离前置 `<mc_version>-`，还原简洁的加载器版本号。
fn strip_mc_prefix_from_loader_ver(raw: &str, mc_version: &str) -> String {
    let prefix = format!("{mc_version}-");
    raw.strip_prefix(&prefix).unwrap_or(raw).to_string()
}

fn collect_all_game_args(root: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();
    push_game_args_from_obj(root, &mut out);
    if let Some(patches) = root.get("patches").and_then(|v| v.as_array()) {
        for p in patches {
            push_game_args_from_obj(p, &mut out);
        }
    }
    out
}

fn push_game_args_from_obj(obj: &serde_json::Value, out: &mut Vec<String>) {
    if let Some(arr) = obj
        .get("arguments")
        .and_then(|a| a.get("game"))
        .and_then(|g| g.as_array())
    {
        for item in arr {
            if let Some(s) = item.as_str() {
                out.push(s.to_string());
            }
        }
    }
    if let Some(legacy) = obj.get("minecraftArguments").and_then(|v| v.as_str()) {
        for tok in legacy.split_whitespace() {
            out.push(tok.to_string());
        }
    }
}

fn find_arg_value(args: &[String], flag: &str) -> Option<String> {
    for pair in args.windows(2) {
        if pair[0].eq_ignore_ascii_case(flag) && !pair[1].is_empty() {
            return Some(pair[1].clone());
        }
    }
    None
}

fn collect_main_class_and_libs(
    obj: &serde_json::Value,
    main_classes: &mut String,
    libs_str: &mut String,
) {
    if let Some(mc) = obj.get("mainClass").and_then(|v| v.as_str()) {
        main_classes.push_str(mc);
        main_classes.push(' ');
    }
    if let Some(libs) = obj.get("libraries") {
        libs_str.push_str(&libs.to_string());
        libs_str.push(' ');
    }
    if let Some(patches) = obj.get("patches").and_then(|v| v.as_array()) {
        for p in patches {
            collect_main_class_and_libs(p, main_classes, libs_str);
        }
    }
}

fn extract_lib_version(libs_json: &str, prefix: &str) -> Option<String> {
    let start = libs_json.find(prefix)? + prefix.len();
    let rest = &libs_json[start..];
    let end = rest.find(['"', ':', '@']).unwrap_or(rest.len());
    let ver = rest[..end].trim();
    (!ver.is_empty()).then(|| ver.to_string())
}

fn count_visible_entries(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .map(|s| !s.starts_with('.'))
                .unwrap_or(false)
        })
        .count()
}

fn sanitize_dir_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', '_']);
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_instance_dirs_and_mod_toggle_work() {
        let base = std::env::temp_dir().join(format!("hatchy-iso-test-{}", std::process::id()));
        let layout = InstanceLayout::for_instance(&base, "survival-1.21.4");
        layout.ensure_directories().expect("创建隔离目录失败");

        for sub in ISOLATED_SUBDIRS {
            assert!(layout.root.join(sub).is_dir(), "缺少隔离子目录: {sub}");
        }

        let mod_path = layout.mods_dir().join("sodium.jar");
        std::fs::write(&mod_path, b"fake").unwrap();
        let disabled = toggle_mod_enabled(&mod_path).expect("禁用 Mod 失败");
        assert!(disabled.to_string_lossy().ends_with(".jar.disabled"));

        let mods = list_mods(&layout.root);
        assert_eq!(mods.len(), 1);
        assert!(!mods[0].enabled);

        let re_enabled = toggle_mod_enabled(&disabled).expect("重新启用 Mod 失败");
        assert!(re_enabled.to_string_lossy().ends_with(".jar"));

        delete_mod(&re_enabled).expect("删除 Mod 失败");
        assert!(list_mods(&layout.root).is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_game_dir_discovers_versions_and_loaders() {
        let base = std::env::temp_dir().join(format!("hatchy-scan-test-{}", std::process::id()));
        let v_dir = base.join("versions").join("Fabric0.16.10 · 1.21.4");
        std::fs::create_dir_all(&v_dir).unwrap();
        std::fs::write(
            v_dir.join("Fabric0.16.10 · 1.21.4.json"),
            r#"{"id":"Fabric0.16.10 · 1.21.4","inheritsFrom":"1.21.4","mainClass":"net.fabricmc.loader.impl.launch.knot.KnotClient","libraries":[{"name":"net.fabricmc:fabric-loader:0.16.10"}]}"#,
        )
        .unwrap();

        let scanned = scan_game_dir_versions(&base);
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].mc_version, "1.21.4");
        assert_eq!(scanned[0].loader_kind, LoaderKind::Fabric);
        assert_eq!(scanned[0].loader_version.as_deref(), Some("0.16.10"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn vanilla_instance_does_not_create_mods_or_shaderpacks() {
        let tmp =
            std::env::temp_dir().join(format!("hatchy_vanilla_cap_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);

        let layout = InstanceLayout::new(&tmp);
        layout
            .ensure_directories_for(false, false)
            .expect("原版初始化目录失败");
        assert!(tmp.join("saves").is_dir());
        assert!(tmp.join("resourcepacks").is_dir());
        assert!(!tmp.join("mods").exists(), "原版不应创建 mods 文件夹");
        assert!(!tmp.join("config").exists(), "原版不应创建 config 文件夹");
        assert!(
            !tmp.join("shaderpacks").exists(),
            "无光影加载器不应创建 shaderpacks 文件夹"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn inspect_detects_hmcl_patches_and_modern_neoforge_forge() {
        let base =
            std::env::temp_dir().join(format!("hatchy-loader-detect-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        // 1. HMCL / PCL2 patches 格式（Fabric + OptiFine）
        let p1 = base.join("versions").join("1.21.4-HMCL-Fabric");
        std::fs::create_dir_all(&p1).unwrap();
        std::fs::write(
            p1.join("1.21.4-HMCL-Fabric.json"),
            r#"{"id":"1.21.4-HMCL-Fabric","patches":[{"id":"game","version":"1.21.4"},{"id":"fabric","version":"0.16.10"}]}"#,
        )
        .unwrap();

        // 2. 现代 NeoForge BootstrapLauncher + --fml.neoForgeVersion
        let p2 = base.join("versions").join("neoforge-21.1.72");
        std::fs::create_dir_all(&p2).unwrap();
        std::fs::write(
            p2.join("neoforge-21.1.72.json"),
            r#"{"id":"neoforge-21.1.72","inheritsFrom":"1.21.1","mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher","arguments":{"game":["--fml.neoForgeVersion","21.1.72"]}}"#,
        )
        .unwrap();

        // 3. 现代 Forge BootstrapLauncher + --fml.forgeVersion（真实 1.20.1 Forge）
        let p3 = base.join("versions").join("1.20.1-forge");
        std::fs::create_dir_all(&p3).unwrap();
        std::fs::write(
            p3.join("1.20.1-forge.json"),
            r#"{"id":"1.20.1-forge","inheritsFrom":"1.20.1","mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher","arguments":{"game":["--fml.forgeVersion","47.2.0","--fml.forgeGroup","net.minecraftforge"]},"libraries":[{"name":"net.minecraftforge:forge:1.20.1-47.2.0"}]}"#,
        )
        .unwrap();

        // 4. 1.20.1 NeoForge（47.1.x 官方安装器格式：沿用 --fml.forgeVersion 且 forgeGroup 为 net.minecraftforge，核心库位于 net.neoforged:forge）
        let p4 = base.join("versions").join("1.20.1-NeoForge_47.1.106");
        std::fs::create_dir_all(&p4).unwrap();
        std::fs::write(
            p4.join("1.20.1-NeoForge_47.1.106.json"),
            r#"{"id":"1.20.1-forge-47.1.106","inheritsFrom":"1.20.1","mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher","arguments":{"game":["--fml.forgeVersion","47.1.106","--fml.forgeGroup","net.minecraftforge"]},"libraries":[{"name":"net.neoforged:forge:1.20.1-47.1.106"},{"name":"net.neoforged:fmlloader:1.20.1-47.1.106"}]}"#,
        )
        .unwrap();

        // 5. 1.20.1 NeoForge（第三方启动器 patches 中 id 写为 "forge"，但库指向 net.neoforged）
        let p5 = base.join("versions").join("1.20.1-HMCL-Neo");
        std::fs::create_dir_all(&p5).unwrap();
        std::fs::write(
            p5.join("1.20.1-HMCL-Neo.json"),
            r#"{"id":"1.20.1-HMCL-Neo","patches":[{"id":"game","version":"1.20.1"},{"id":"forge","version":"47.1.106","libraries":[{"name":"net.neoforged:forge:1.20.1-47.1.106"}]}]}"#,
        )
        .unwrap();

        let scanned = scan_game_dir_versions(&base);
        assert_eq!(scanned.len(), 5);

        let v_fabric = scanned
            .iter()
            .find(|v| v.name == "1.21.4-HMCL-Fabric")
            .unwrap();
        assert_eq!(v_fabric.mc_version, "1.21.4");
        assert_eq!(v_fabric.loader_kind, LoaderKind::Fabric);
        assert_eq!(v_fabric.loader_version.as_deref(), Some("0.16.10"));

        let v_nf = scanned
            .iter()
            .find(|v| v.name == "neoforge-21.1.72")
            .unwrap();
        assert_eq!(v_nf.mc_version, "1.21.1");
        assert_eq!(v_nf.loader_kind, LoaderKind::NeoForge);
        assert_eq!(v_nf.loader_version.as_deref(), Some("21.1.72"));

        let v_fg = scanned.iter().find(|v| v.name == "1.20.1-forge").unwrap();
        assert_eq!(v_fg.mc_version, "1.20.1");
        assert_eq!(v_fg.loader_kind, LoaderKind::Forge);
        assert_eq!(v_fg.loader_version.as_deref(), Some("47.2.0"));

        let v_nf_1201 = scanned
            .iter()
            .find(|v| v.name == "1.20.1-NeoForge_47.1.106")
            .unwrap();
        assert_eq!(v_nf_1201.mc_version, "1.20.1");
        assert_eq!(v_nf_1201.loader_kind, LoaderKind::NeoForge);
        assert_eq!(v_nf_1201.loader_version.as_deref(), Some("47.1.106"));

        let v_nf_hmcl = scanned
            .iter()
            .find(|v| v.name == "1.20.1-HMCL-Neo")
            .unwrap();
        assert_eq!(v_nf_hmcl.mc_version, "1.20.1");
        assert_eq!(v_nf_hmcl.loader_kind, LoaderKind::NeoForge);
        assert_eq!(v_nf_hmcl.loader_version.as_deref(), Some("47.1.106"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rename_and_delete_version_instance_work_safely() {
        let base = std::env::temp_dir().join(format!("hatchy-ver-ops-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let old_dir = base.join("versions").join("1.21.4");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(
            old_dir.join("1.21.4.json"),
            r#"{"id":"1.21.4","mainClass":"net.minecraft.client.main.Main"}"#,
        )
        .unwrap();
        std::fs::write(old_dir.join("1.21.4.jar"), b"fake-jar").unwrap();

        let renamed =
            rename_version_instance(&base, "1.21.4", "生存服 · 1.21.4").expect("重命名版本失败");
        assert_eq!(renamed, "生存服 · 1.21.4");
        assert!(!old_dir.exists());

        let new_dir = base.join("versions").join("生存服 · 1.21.4");
        assert!(new_dir.join("生存服 · 1.21.4.jar").is_file());
        let json_raw = std::fs::read_to_string(new_dir.join("生存服 · 1.21.4.json")).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json_raw).unwrap();
        assert_eq!(val["id"], "生存服 · 1.21.4");
        assert_eq!(val["hatchyBaseVersion"], "1.21.4");

        // 校验路径穿越防护
        assert!(delete_version_instance(&base, "../outside").is_err());

        // 正常删除
        delete_version_instance(&base, "生存服 · 1.21.4").expect("删除版本失败");
        assert!(!new_dir.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
