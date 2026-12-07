//! 基于 Windows NTFS Junction（目录联接）的跨版本资源共享引擎（零 `unsafe`、零管理员权限）。
//!
//! 核心能力与安全保障：
//! 1. **跨版本共享资源**：将任意版本的 `resourcepacks` / `shaderpacks` / `saves` / `screenshots`
//!    直接联接到其他版本对应目录、全局共享目录或自定义目录，无需重复复制大体积资源包与光影包；
//! 2. **防数据丢失**：对非空本地目录绝不直接覆盖删除，提供「无损合并到目标（遇重名自动保留冲突备份）」
//!    与「备份原目录后链接」两种安全策略；
//! 3. **防循环与环路穿透**：自动解析目标端既有 Junction 指向最终真实源目录，拦截自链接、父子互链与环路；
//! 4. **删除版本防误删保护**：提供 `detach_all_junctions_in_dir`，在删除版本实例前先行安全拆除所有联接点，
//!    100% 保护目标共享源目录的文件不被递归误删。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::error::{CoreError, Result};
use crate::instance::settings::VersionSettings;

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// 支持通过 Junction 联接管理的版本资源/模组子目录类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharedResourceKind {
    ResourcePacks,
    ShaderPacks,
    /// 模组目录（不参与全局共享，主要用于在单版本内快速切换不同的 Mod 组合文件夹）
    Mods,
    Saves,
    Screenshots,
}

impl SharedResourceKind {
    /// 单版本「存档与资源管理」页展示的全部 5 类可联接目录。
    pub const ALL: [Self; 5] = [
        Self::ResourcePacks,
        Self::ShaderPacks,
        Self::Mods,
        Self::Saves,
        Self::Screenshots,
    ];

    /// 支持在「全局设置」中配置共享源并在新建版本时自动联接的 4 类资源目录（不含 `Mods`）。
    pub const GLOBAL_SHARED: [Self; 4] = [
        Self::ResourcePacks,
        Self::ShaderPacks,
        Self::Saves,
        Self::Screenshots,
    ];

    /// 该目录类型是否参与「全局跨版本资源共享」（`Mods` 仅用于切换组合，不参与全局共享）。
    pub const fn supports_global_sharing(self) -> bool {
        !matches!(self, Self::Mods)
    }

    /// 对应的版本隔离目录子文件夹名。
    pub const fn dir_name(self) -> &'static str {
        match self {
            Self::ResourcePacks => "resourcepacks",
            Self::ShaderPacks => "shaderpacks",
            Self::Mods => "mods",
            Self::Saves => "saves",
            Self::Screenshots => "screenshots",
        }
    }

    /// 中文展示名称。
    pub const fn display_zh(self) -> &'static str {
        match self {
            Self::ResourcePacks => "资源包",
            Self::ShaderPacks => "光影包",
            Self::Mods => "模组组合",
            Self::Saves => "世界存档",
            Self::Screenshots => "游戏截图",
        }
    }

    /// 带目录名的完整展示标题。
    pub const fn title_with_dir(self) -> &'static str {
        match self {
            Self::ResourcePacks => "资源包（resourcepacks）",
            Self::ShaderPacks => "光影包（shaderpacks）",
            Self::Mods => "模组组合（mods）",
            Self::Saves => "世界存档（saves）",
            Self::Screenshots => "游戏截图（screenshots）",
        }
    }

    /// 从目录名解析资源类型。
    pub fn from_dir_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "resourcepacks" => Some(Self::ResourcePacks),
            "shaderpacks" => Some(Self::ShaderPacks),
            "mods" => Some(Self::Mods),
            "saves" => Some(Self::Saves),
            "screenshots" => Some(Self::Screenshots),
            _ => None,
        }
    }
}

/// 单个资源子目录当前的链接状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceLinkStatus {
    /// 尚未创建该子目录
    Missing,
    /// 普通独立本地目录（附带可见条目数）
    LocalDir { entry_count: usize },
    /// 已通过 Junction（或 Unix 符号链接）联接到目标目录
    Linked {
        target: PathBuf,
        /// 目标目录当前是否真实可访问（`false` 表示失效悬空链接）
        target_exists: bool,
    },
}

/// 原位置已存在非空本地目录时的无损冲突处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingDirStrategy {
    /// 若原目录非空则中止并返回错误，供 UI 弹出无损二选一确认
    AbortIfNonEmpty,
    /// 将原目录文件无损合并移入目标目录（同名冲突自动隔离备份，绝不静默覆盖）后再建立 Junction
    MergeIntoTarget,
    /// 将原目录重命名为 `<dir>.backup.<时间戳>` 完整保留后再建立 Junction
    BackupAndReplace,
}

/// 建立 Junction 完成后的操作摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JunctionLinkReport {
    /// 最终建立的联接点路径
    pub link_path: PathBuf,
    /// 联接点最终指向的真实源目录路径
    pub target_path: PathBuf,
    /// 合并模式下成功移入目标目录的顶层条目数
    pub merged_entries: usize,
    /// 合并模式下因与目标目录重名而被安全保留在冲突备份目录中的条目数
    pub conflict_entries: usize,
    /// 若生成了本地备份/冲突目录，返回其路径供提示用户
    pub backup_dir: Option<PathBuf>,
}

/// 批量自动应用全局共享资源链接的执行结果摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutoLinkSummary {
    /// 本次新创建的 Junction 数量
    pub linked: usize,
    /// 原本就已是有效 Junction 的数量
    pub already_linked: usize,
    /// 因已有本地文件或被该版本主动排除而安全跳过的数量
    pub skipped: usize,
    /// 创建失败的错误详情列表
    pub errors: Vec<String>,
}

/// 判断给定路径本身是否为目录联接（NTFS Junction）或符号链接（不穿透目标，支持识别目标已缺失的悬空联接）。
pub fn is_junction_or_symlink(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
        junction::exists(path).unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 解析 Junction / 符号链接指向的目标路径，并规范化清理 Windows `\\?\` 与 `\??\` 前缀。
pub fn read_junction_target(path: &Path) -> Option<PathBuf> {
    if !is_junction_or_symlink(path) {
        return None;
    }
    #[cfg(windows)]
    if let Ok(target) = junction::get_target(path) {
        return Some(normalize_windows_device_prefix(&target));
    }
    // 兼容目标已删除的悬空 Junction（`junction::get_target` 会穿透检查 `exists()`）以及普通符号链接
    let raw = std::fs::read_link(path).ok()?;
    Some(normalize_windows_device_prefix(&raw))
}

/// 探测指定资源子目录当前的链接状态（缺失 / 独立本地目录 / 已链接 Junction）。
pub fn inspect_resource_link(path: &Path) -> ResourceLinkStatus {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return ResourceLinkStatus::Missing;
    };

    if is_junction_or_symlink(path) {
        let target = read_junction_target(path).unwrap_or_else(|| path.to_path_buf());
        let target_exists = std::fs::metadata(&target)
            .map(|m| m.is_dir())
            .unwrap_or(false);
        return ResourceLinkStatus::Linked {
            target,
            target_exists,
        };
    }

    if meta.is_dir() {
        let entry_count = count_dir_entries(path);
        ResourceLinkStatus::LocalDir { entry_count }
    } else {
        ResourceLinkStatus::Missing
    }
}

/// 将版本目录内的资源子目录通过 NTFS Junction（Unix 平台为符号链接）联接到目标目录。
///
/// 安全保证：
/// - 若目标目录不存在将自动创建；
/// - 若目标目录自身也是 Junction，自动解析至其最终真实目录避免多层套娃；
/// - 严格禁止自链接、父子目录互链与循环链接；
/// - 绝不静默删除原位置中的任何非空用户文件。
pub fn create_resource_junction(
    link_path: &Path,
    target_dir: &Path,
    strategy: ExistingDirStrategy,
) -> Result<JunctionLinkReport> {
    let link_abs = absolutize_path(link_path)?;
    let target_input_abs = absolutize_path(target_dir)?;

    if !target_input_abs.exists() {
        std::fs::create_dir_all(&target_input_abs)?;
    }
    if !target_input_abs.is_dir() {
        return Err(CoreError::Instance(format!(
            "目标路径不是有效文件夹：{}",
            target_input_abs.display()
        )));
    }

    // 穿透目标自身可能存在的 Junction，直接指向最终真实源目录（避免链式套娃与环路）
    let resolved_target = resolve_final_target_dir(&target_input_abs)?;
    validate_no_cycle(&link_abs, &resolved_target)?;

    if let Some(parent) = link_abs.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut merged_entries = 0usize;
    let mut conflict_entries = 0usize;
    let mut backup_dir: Option<PathBuf> = None;

    // 检查联接点原位置的当前状态
    if let Ok(meta) = std::fs::symlink_metadata(&link_abs) {
        if is_junction_or_symlink(&link_abs) {
            // 已经指向同一个最终目标则直接幂等返回
            if let Some(cur_target) = read_junction_target(&link_abs)
                && paths_equivalent(&cur_target, &resolved_target)
            {
                return Ok(JunctionLinkReport {
                    link_path: link_abs,
                    target_path: resolved_target,
                    merged_entries: 0,
                    conflict_entries: 0,
                    backup_dir: None,
                });
            }
            // 更换目标时仅安全拆除旧联接点，不动旧源目录文件
            remove_reparse_point_only(&link_abs)?;
        } else if meta.is_dir() {
            let count = count_dir_entries(&link_abs);
            if count == 0 {
                std::fs::remove_dir(&link_abs)?;
            } else {
                match strategy {
                    ExistingDirStrategy::AbortIfNonEmpty => {
                        return Err(CoreError::Instance(format!(
                            "当前目录已包含 {count} 个文件/文件夹，请先选择合并到目标或备份原目录"
                        )));
                    }
                    ExistingDirStrategy::BackupAndReplace => {
                        let backup = unique_sibling_backup_path(&link_abs, "backup");
                        std::fs::rename(&link_abs, &backup)?;
                        backup_dir = Some(backup);
                    }
                    ExistingDirStrategy::MergeIntoTarget => {
                        let (merged, conflicts, conflict_backup) =
                            merge_dir_into_target(&link_abs, &resolved_target)?;
                        merged_entries = merged;
                        conflict_entries = conflicts;
                        backup_dir = conflict_backup;
                        // 合并后源目录必然已空（若有冲突文件已全部安全移入 conflict_backup）
                        std::fs::remove_dir(&link_abs)?;
                    }
                }
            }
        } else {
            return Err(CoreError::Instance(format!(
                "路径 {} 已存在同名文件，无法创建目录联接",
                link_abs.display()
            )));
        }
    }

    create_platform_junction(&link_abs, &resolved_target)?;

    info!(
        link = %link_abs.display(),
        target = %resolved_target.display(),
        merged_entries,
        conflict_entries,
        "已建立资源目录 Junction 联接"
    );

    Ok(JunctionLinkReport {
        link_path: link_abs,
        target_path: resolved_target,
        merged_entries,
        conflict_entries,
        backup_dir,
    })
}

/// 安全解除单个资源目录的 Junction 联接点（绝不触碰目标源目录中的任何文件）。
///
/// 当 `recreate_empty_local_dir == true` 时，解除后会立即在原位置创建一个干净的空本地目录。
pub fn remove_resource_junction(link_path: &Path, recreate_empty_local_dir: bool) -> Result<()> {
    if !is_junction_or_symlink(link_path) {
        return Err(CoreError::Instance(format!(
            "路径 {} 不是目录联接（Junction），已拒绝解除操作",
            link_path.display()
        )));
    }
    remove_reparse_point_only(link_path)?;
    if recreate_empty_local_dir {
        std::fs::create_dir_all(link_path)?;
    }
    info!(link = %link_path.display(), "已安全解除资源目录 Junction 联接");
    Ok(())
}

/// 递归扫描指定目录（如待删除的版本隔离目录），先行安全拆除其中所有 Junction / 符号链接。
///
/// 关键安全设计：遇到任何 Reparse Point / 符号链接时**直接拆除联接点本身，绝不递归进入其内部**，
/// 保证后续调用 `std::fs::remove_dir_all` 删除版本目录时 100% 不会误删共享源目录的文件。
pub fn detach_all_junctions_in_dir(root_dir: &Path) -> Result<usize> {
    if !root_dir.exists() {
        return Ok(0);
    }
    if is_junction_or_symlink(root_dir) {
        remove_reparse_point_only(root_dir)?;
        return Ok(1);
    }

    let mut detached = 0usize;
    let Ok(entries) = std::fs::read_dir(root_dir) else {
        return Ok(0);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_junction_or_symlink(&path) {
            remove_reparse_point_only(&path)?;
            detached += 1;
        } else if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.is_dir()
        {
            detached += detach_all_junctions_in_dir(&path)?;
        }
    }
    Ok(detached)
}

/// 按全局共享资源配置，为指定版本目录自动建立空/缺失资源子目录的 Junction 链接。
///
/// 安全原则：
/// - 尊重 `VersionSettings::unlinked_shared_resources`（用户主动解链过的目录绝不自动复联）；
/// - 仅处理 `Missing` 或 `LocalDir { entry_count: 0 }`，已有本地文件的目录严格跳过不覆盖；
/// - 若目标共享目录已被用户删除或不可访问，安全跳过并记录日志。
pub fn apply_shared_resource_links_to_version(
    version_dir: &Path,
    shared_dirs: &BTreeMap<String, PathBuf>,
) -> AutoLinkSummary {
    let mut summary = AutoLinkSummary::default();
    if shared_dirs.is_empty() || !version_dir.is_dir() {
        return summary;
    }

    let ver_settings = VersionSettings::load_or_default(version_dir);
    for (dir_name, target_dir) in shared_dirs {
        let Some(kind) = SharedResourceKind::from_dir_name(dir_name) else {
            continue;
        };
        // `mods` 目录仅用于单版本切换组合，不参与全局自动共享链接
        if !kind.supports_global_sharing() {
            continue;
        }
        if ver_settings.is_shared_resource_opted_out(kind.dir_name()) {
            summary.skipped += 1;
            continue;
        }
        if !target_dir.is_dir() {
            summary.skipped += 1;
            continue;
        }

        let link_path = version_dir.join(kind.dir_name());
        match inspect_resource_link(&link_path) {
            ResourceLinkStatus::Linked {
                target_exists: true,
                ..
            } => {
                summary.already_linked += 1;
            }
            ResourceLinkStatus::LocalDir { entry_count: 1.. } => {
                // 已有本地文件（例如整合包自带资源包/光影包），严禁自动覆盖
                summary.skipped += 1;
            }
            ResourceLinkStatus::Missing
            | ResourceLinkStatus::LocalDir { entry_count: 0 }
            | ResourceLinkStatus::Linked {
                target_exists: false,
                ..
            } => {
                match create_resource_junction(
                    &link_path,
                    target_dir,
                    ExistingDirStrategy::AbortIfNonEmpty,
                ) {
                    Ok(_) => summary.linked += 1,
                    Err(err) => {
                        warn!(
                            version_dir = %version_dir.display(),
                            resource = kind.dir_name(),
                            error = %err,
                            "自动建立共享资源 Junction 失败"
                        );
                        summary.errors.push(format!("{}: {err}", kind.display_zh()));
                    }
                }
            }
        }
    }
    summary
}

/// 仅拆除 Reparse Point / 符号链接外壳，绝不触碰指向目标。
fn remove_reparse_point_only(path: &Path) -> Result<()> {
    // Windows 下优先使用 `junction::delete` 调用 Win32 `FSCTL_DELETE_REPARSE_POINT` 解除重解析点
    // （此时联接点变回普通空目录，双重保证绝不误删目标内容），随后再移除该空目录节点；
    // 若非 Junction（如悬空链接或文件符号链接），则安全回退 `remove_dir` / `remove_file`。
    #[cfg(windows)]
    {
        let _ = junction::delete(path);
    }
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(dir_err) => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(_) => Err(CoreError::Io(dir_err)),
        },
    }
}

/// 创建底层平台目录联接（Windows 使用 `junction` crate 直调 Win32 原生 API，Unix 降级为 `symlink`）。
fn create_platform_junction(link_path: &Path, target_path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        if let Err(err) = junction::create(target_path, link_path) {
            // 若 `junction::create` 在创建空壳目录后写入重解析点失败，顺手清理残留空目录
            if !is_junction_or_symlink(link_path) {
                let _ = std::fs::remove_dir(link_path);
            }
            return Err(CoreError::Instance(format!(
                "创建 NTFS Junction 失败（请确认路径位于 NTFS 分区）：{err}"
            )));
        }
        Ok(())
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target_path, link_path)?;
        Ok(())
    }
}

/// 将 `src_dir` 内的所有条目无损合并移入 `dst_dir`；
/// 若遇到同名文件/目录，绝不覆盖目标端内容，而是将其移入同级冲突备份目录保留。
fn merge_dir_into_target(
    src_dir: &Path,
    dst_dir: &Path,
) -> Result<(usize, usize, Option<PathBuf>)> {
    let mut merged = 0usize;
    let mut conflicts = 0usize;
    let mut conflict_backup: Option<PathBuf> = None;

    let entries: Vec<PathBuf> = std::fs::read_dir(src_dir)?
        .flatten()
        .map(|e| e.path())
        .collect();

    for entry_path in entries {
        let Some(name) = entry_path.file_name() else {
            continue;
        };
        let target_entry = dst_dir.join(name);
        if target_entry.exists() || is_junction_or_symlink(&target_entry) {
            // 同名冲突：安全隔离至本地冲突备份目录，绝不静默覆盖目标文件
            let backup_root = match &conflict_backup {
                Some(b) => b.clone(),
                None => {
                    let b = unique_sibling_backup_path(src_dir, "conflicts");
                    std::fs::create_dir_all(&b)?;
                    conflict_backup = Some(b.clone());
                    b
                }
            };
            move_entry_safely(&entry_path, &backup_root.join(name))?;
            conflicts += 1;
        } else {
            move_entry_safely(&entry_path, &target_entry)?;
            merged += 1;
        }
    }

    Ok((merged, conflicts, conflict_backup))
}

/// 同盘优先原子 `rename`，跨盘失败时自动执行递归拷贝 + 源端清理。
fn move_entry_safely(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    if is_junction_or_symlink(src)
        && let Some(target) = read_junction_target(src)
    {
        create_platform_junction(dst, &target)?;
        remove_reparse_point_only(src)?;
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_dir() {
        copy_dir_recursive(src, dst)?;
        detach_all_junctions_in_dir(src)?;
        std::fs::remove_dir_all(src)?;
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
        std::fs::remove_file(src)?;
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if is_junction_or_symlink(&path) {
            if let Some(link_target) = read_junction_target(&path) {
                create_platform_junction(&target, &link_target)?;
            }
        } else if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else {
            std::fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

fn resolve_final_target_dir(initial: &Path) -> Result<PathBuf> {
    let mut current = initial.to_path_buf();
    for _ in 0..8 {
        if !is_junction_or_symlink(&current) {
            break;
        }
        let Some(next) = read_junction_target(&current) else {
            break;
        };
        current = absolutize_path(&next)?;
    }
    let canonical = std::fs::canonicalize(&current).unwrap_or(current);
    Ok(normalize_windows_device_prefix(&canonical))
}

fn validate_no_cycle(link_abs: &Path, target_abs: &Path) -> Result<()> {
    // 对联接点与目标路径均规范化其已存在祖先（展开 Windows 8.3 短路径如 RUNNER~1 与上层符号链接），
    // 确保两端处于同一真实路径空间后再做自链接与父子循环校验。
    let link_canonical = canonicalize_link_location(link_abs);
    let target_canonical = canonicalize_existing_ancestor(target_abs);
    let link_norm = comparable_path_key(&link_canonical);
    let target_norm = comparable_path_key(&target_canonical);
    if link_norm == target_norm {
        return Err(CoreError::Instance("不能将目录链接到其自身".into()));
    }
    if target_norm.starts_with(&format!("{link_norm}/")) {
        return Err(CoreError::Instance(
            "不能将目录链接到其自身子目录，否则会形成无限循环".into(),
        ));
    }
    if link_norm.starts_with(&format!("{target_norm}/")) {
        return Err(CoreError::Instance(
            "不能将目录链接到其上级父目录，否则会形成无限循环".into(),
        ));
    }
    Ok(())
}

/// 规范化联接点自身所在物理位置：若联接点已存在且为 Junction/符号链接，仅规范化其父目录，
/// 避免把联接点本身穿透解析成旧目标；否则展开其最深已存在祖先目录（兼容 Windows 8.3 短路径）。
fn canonicalize_link_location(link_abs: &Path) -> PathBuf {
    if is_junction_or_symlink(link_abs)
        && let Some(parent) = link_abs.parent()
        && let Some(name) = link_abs.file_name()
    {
        return canonicalize_existing_ancestor(parent).join(name);
    }
    canonicalize_existing_ancestor(link_abs)
}

/// 向上回溯至最深的已存在祖先目录执行 `canonicalize`，再将尚未创建的后代路径组件拼接还原。
fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return normalize_windows_device_prefix(path);
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return normalize_windows_device_prefix(path);
        };
        cur = parent.to_path_buf();
    }
    let mut resolved = std::fs::canonicalize(&cur)
        .map(|p| normalize_windows_device_prefix(&p))
        .unwrap_or_else(|_| normalize_windows_device_prefix(&cur));
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    resolved
}

/// 跨平台规范化比对两个目录路径是否指向同一位置（兼容斜杠方向、大小写、8.3 短路径与 `\\?\` 前缀）。
pub fn paths_point_to_same_dir(a: &Path, b: &Path) -> bool {
    let a_res = canonicalize_existing_ancestor(a);
    let b_res = canonicalize_existing_ancestor(b);
    paths_equivalent(&a_res, &b_res)
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    comparable_path_key(a) == comparable_path_key(b)
}

fn comparable_path_key(path: &Path) -> String {
    let cleaned = normalize_windows_device_prefix(path);
    let s = cleaned
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn absolutize_path(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(normalize_windows_device_prefix(&abs))
}

/// 剥离 Windows 扩展设备路径前缀（`\\?\` / `\??\`），还原友好的普通盘符或 UNC 路径。
fn normalize_windows_device_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    if let Some(rest) = s.strip_prefix(r"\??\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn unique_sibling_backup_path(orig: &Path, tag: &str) -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base_name = orig
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("resource");
    let parent = orig.parent().unwrap_or_else(|| Path::new("."));
    let candidate = parent.join(format!("{base_name}.{tag}.{ts}"));
    if !candidate.exists() {
        return candidate;
    }
    for seq in 1..1000u32 {
        let next = parent.join(format!("{base_name}.{tag}.{ts}-{seq}"));
        if !next.exists() {
            return next;
        }
    }
    candidate
}

fn count_dir_entries(dir: &Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten().count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::delete_version_instance;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "hatchy-junction-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn junction_create_inspect_and_unlink_preserves_target_files() {
        let root = unique_test_dir("basic");
        let shared_rp = root.join("shared_rp");
        std::fs::create_dir_all(&shared_rp).unwrap();
        std::fs::write(shared_rp.join("faithfull.zip"), b"pack-bytes").unwrap();

        let ver_rp = root.join("ver_a").join("resourcepacks");
        let report =
            create_resource_junction(&ver_rp, &shared_rp, ExistingDirStrategy::AbortIfNonEmpty)
                .expect("创建 Junction 失败");
        assert!(ver_rp.join("faithfull.zip").is_file());

        match inspect_resource_link(&ver_rp) {
            ResourceLinkStatus::Linked {
                target,
                target_exists,
            } => {
                assert!(target_exists);
                assert!(paths_equivalent(&target, &report.target_path));
            }
            other => panic!("期望 Linked 状态，实际为: {other:?}"),
        }

        // 解除链接后源目录文件必须 100% 完好
        remove_resource_junction(&ver_rp, true).expect("解除 Junction 失败");
        assert!(matches!(
            inspect_resource_link(&ver_rp),
            ResourceLinkStatus::LocalDir { entry_count: 0 }
        ));
        assert!(shared_rp.join("faithfull.zip").is_file());

        let _ = detach_all_junctions_in_dir(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn junction_merge_and_backup_strategies_never_lose_data() {
        let root = unique_test_dir("conflict");
        let shared = root.join("shared_shaders");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("complementary.zip"), b"shared-version").unwrap();

        // 1. 测试 AbortIfNonEmpty 与 MergeIntoTarget（含重名冲突保护）
        let ver_b_sp = root.join("ver_b").join("shaderpacks");
        std::fs::create_dir_all(&ver_b_sp).unwrap();
        std::fs::write(ver_b_sp.join("bsl.zip"), b"bsl-data").unwrap();
        std::fs::write(ver_b_sp.join("complementary.zip"), b"local-version").unwrap();

        assert!(
            create_resource_junction(&ver_b_sp, &shared, ExistingDirStrategy::AbortIfNonEmpty)
                .is_err()
        );

        let merge_report =
            create_resource_junction(&ver_b_sp, &shared, ExistingDirStrategy::MergeIntoTarget)
                .expect("合并并建立 Junction 失败");
        assert_eq!(merge_report.merged_entries, 1);
        assert_eq!(merge_report.conflict_entries, 1);
        assert!(shared.join("bsl.zip").is_file());
        // 目标端原有重名文件不被覆盖，本地冲突文件安全保存在备份目录中
        assert_eq!(
            std::fs::read(shared.join("complementary.zip")).unwrap(),
            b"shared-version"
        );
        let conflict_dir = merge_report.backup_dir.expect("应生成冲突备份目录");
        assert_eq!(
            std::fs::read(conflict_dir.join("complementary.zip")).unwrap(),
            b"local-version"
        );

        // 2. 测试 BackupAndReplace
        let ver_c_sp = root.join("ver_c").join("shaderpacks");
        std::fs::create_dir_all(&ver_c_sp).unwrap();
        std::fs::write(ver_c_sp.join("makeup.zip"), b"makeup-data").unwrap();

        let backup_report =
            create_resource_junction(&ver_c_sp, &shared, ExistingDirStrategy::BackupAndReplace)
                .expect("备份并建立 Junction 失败");
        let backup_dir = backup_report.backup_dir.expect("应生成原目录备份");
        assert!(backup_dir.join("makeup.zip").is_file());
        assert!(ver_c_sp.join("bsl.zip").is_file());

        let _ = detach_all_junctions_in_dir(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn junction_rejects_self_and_cyclic_links() {
        let root = unique_test_dir("cycle");
        let dir_a = root.join("a");
        let dir_sub = dir_a.join("sub");
        std::fs::create_dir_all(&dir_sub).unwrap();

        let err_self =
            create_resource_junction(&dir_a, &dir_a, ExistingDirStrategy::AbortIfNonEmpty)
                .unwrap_err()
                .to_string();
        assert!(err_self.contains("自身"), "意外错误信息：{err_self}");

        let err_child =
            create_resource_junction(&dir_a, &dir_sub, ExistingDirStrategy::AbortIfNonEmpty)
                .unwrap_err()
                .to_string();
        assert!(err_child.contains("循环"), "意外错误信息：{err_child}");

        let err_parent =
            create_resource_junction(&dir_sub, &dir_a, ExistingDirStrategy::AbortIfNonEmpty)
                .unwrap_err()
                .to_string();
        assert!(err_parent.contains("循环"), "意外错误信息：{err_parent}");

        // 即使目标子目录尚未创建，也必须提前拦截子链父循环
        let dir_nested_new = dir_sub.join("deep").join("new_link");
        let err_nested = create_resource_junction(
            &dir_nested_new,
            &dir_a,
            ExistingDirStrategy::AbortIfNonEmpty,
        )
        .unwrap_err()
        .to_string();
        assert!(err_nested.contains("循环"), "意外错误信息：{err_nested}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_version_instance_detaches_junction_without_deleting_shared_target() {
        let root = unique_test_dir("safe_delete");
        let game_dir = root.join(".minecraft");
        let ver_dir = game_dir.join("versions").join("Fabric-1.21.4");
        std::fs::create_dir_all(&ver_dir).unwrap();
        std::fs::write(ver_dir.join("Fabric-1.21.4.json"), r#"{"id":"1.21.4"}"#).unwrap();

        let shared_rp = root.join("shared_pool").join("resourcepacks");
        std::fs::create_dir_all(&shared_rp).unwrap();
        std::fs::write(shared_rp.join("precious_pack.zip"), b"do-not-delete").unwrap();

        create_resource_junction(
            &ver_dir.join("resourcepacks"),
            &shared_rp,
            ExistingDirStrategy::AbortIfNonEmpty,
        )
        .expect("建立版本资源包 Junction 失败");

        // 删除版本实例后，版本目录应消失，但共享源目录中的资源包必须毫发无损！
        delete_version_instance(&game_dir, "Fabric-1.21.4").expect("删除带 Junction 的版本失败");
        assert!(!ver_dir.exists());
        assert_eq!(
            std::fs::read(shared_rp.join("precious_pack.zip")).unwrap(),
            b"do-not-delete"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auto_link_respects_non_empty_dirs_and_version_opt_out() {
        let root = unique_test_dir("auto_link");
        let shared_rp = root.join("shared_rp");
        let shared_sp = root.join("shared_sp");
        std::fs::create_dir_all(&shared_rp).unwrap();
        std::fs::create_dir_all(&shared_sp).unwrap();

        let mut shared_map = BTreeMap::new();
        shared_map.insert("resourcepacks".to_string(), shared_rp.clone());
        shared_map.insert("shaderpacks".to_string(), shared_sp.clone());
        // 即使配置误包含 mods，全局自动链接也必须跳过（mods 仅用于单版本手动切换组合）
        shared_map.insert("mods".to_string(), shared_rp.clone());

        let ver_dir = root.join("ver_auto");
        std::fs::create_dir_all(&ver_dir).unwrap();
        // shaderpacks 已有本地文件，应安全跳过；resourcepacks 缺失，应自动建立 Junction
        std::fs::create_dir_all(ver_dir.join("shaderpacks")).unwrap();
        std::fs::write(ver_dir.join("shaderpacks").join("custom.zip"), b"custom").unwrap();

        let summary = apply_shared_resource_links_to_version(&ver_dir, &shared_map);
        assert_eq!(summary.linked, 1);
        assert_eq!(summary.skipped, 1);
        assert!(is_junction_or_symlink(&ver_dir.join("resourcepacks")));
        assert!(!is_junction_or_symlink(&ver_dir.join("shaderpacks")));

        // 解除 resourcepacks 链接并写入版本排除标记，再次自动应用应跳过不再复联
        remove_resource_junction(&ver_dir.join("resourcepacks"), true).unwrap();
        let mut vs = VersionSettings::load_or_default(&ver_dir);
        vs.opt_out_shared_resource("resourcepacks");
        vs.save(&ver_dir).unwrap();

        let summary2 = apply_shared_resource_links_to_version(&ver_dir, &shared_map);
        assert_eq!(summary2.linked, 0);
        assert_eq!(summary2.skipped, 2);
        assert!(!is_junction_or_symlink(&ver_dir.join("resourcepacks")));

        let _ = detach_all_junctions_in_dir(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn junction_handles_special_chars_and_broken_target() {
        let root = unique_test_dir("special_broken");
        // 含中文、空格、感叹号、& 与括号路径，验证 Win32 原生 API 零转义压力
        let target = root.join("共享 资源! & (测试)");
        let link = root.join("版本 1.21! & (Fabric)").join("resourcepacks");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("pack.zip"), b"ok").unwrap();

        create_resource_junction(&link, &target, ExistingDirStrategy::AbortIfNonEmpty)
            .expect("含特殊字符路径创建 Junction 失败");
        assert!(is_junction_or_symlink(&link));
        assert_eq!(std::fs::read(link.join("pack.zip")).unwrap(), b"ok");

        // 删除源目录制造悬空链接，验证仍可准确识别并安全解除
        std::fs::remove_dir_all(&target).unwrap();
        assert!(is_junction_or_symlink(&link));
        assert!(matches!(
            inspect_resource_link(&link),
            ResourceLinkStatus::Linked {
                target_exists: false,
                ..
            }
        ));
        remove_resource_junction(&link, false).expect("解除悬空 Junction 失败");
        assert!(!is_junction_or_symlink(&link));

        let _ = std::fs::remove_dir_all(&root);
    }
}
