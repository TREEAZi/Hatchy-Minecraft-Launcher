//! Dedicated server instances live independently of player game directories.
mod discover;
mod install;
pub mod properties;
#[cfg(test)]
mod tests;
pub use install::{
    CoreVersionOption, ServerInstallCancelled, ServerInstallProgress, install,
    install_with_progress, list_core_versions,
};

use crate::multiplayer::ExtraPortSpec;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const METADATA: &str = "hatchy-server.toml";

/// 服务端核心分组类别（用于新建向导分组展示与服务器列表筛选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoreCategory {
    /// 插件服（Paper / Purpur / Folia / Leaves）
    Plugin,
    /// 模组服（Fabric / NeoForge / Forge / Quilt）
    Mod,
    /// 其他（原版 / 自定义）
    Other,
}

impl CoreCategory {
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Plugin => "插件服",
            Self::Mod => "模组服",
            Self::Other => "其他",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Core {
    Vanilla,
    Paper,
    Purpur,
    Folia,
    Leaves,
    Fabric,
    NeoForge,
    Forge,
    Quilt,
    Custom,
}

impl Core {
    /// 面向 UI 的友好展示名称（Vanilla 统一显示为「原版」）。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Vanilla => "原版",
            Self::Paper => "Paper",
            Self::Purpur => "Purpur",
            Self::Folia => "Folia",
            Self::Leaves => "Leaves",
            Self::Fabric => "Fabric",
            Self::NeoForge => "NeoForge",
            Self::Forge => "Forge",
            Self::Quilt => "Quilt",
            Self::Custom => "自定义",
        }
    }

    /// 核心所属生态分组。
    pub const fn category(self) -> CoreCategory {
        match self {
            Self::Paper | Self::Purpur | Self::Folia | Self::Leaves => CoreCategory::Plugin,
            Self::Fabric | Self::NeoForge | Self::Forge | Self::Quilt => CoreCategory::Mod,
            Self::Vanilla | Self::Custom => CoreCategory::Other,
        }
    }

    /// 新建服务器向导中各分组可选的核心列表。
    pub const fn selectable_by_category(cat: CoreCategory) -> &'static [Self] {
        match cat {
            CoreCategory::Plugin => &[Self::Paper, Self::Purpur, Self::Folia, Self::Leaves],
            CoreCategory::Mod => &[Self::Fabric, Self::NeoForge, Self::Forge, Self::Quilt],
            CoreCategory::Other => &[Self::Vanilla],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub core: Core,
    pub version: String,
    pub min_mb: u32,
    pub max_mb: u32,
    pub java: Option<PathBuf>,
    pub jvm_args: Vec<String>,
    pub java_major: Option<u32>,
    pub loader: Option<String>,
    #[serde(default)]
    pub jar: Option<String>,
    /// EasyTier 联机房间可选密码（空字符串或 None 表示公开加入）
    #[serde(default)]
    pub easytier_password: Option<String>,
    /// EasyTier 联机附加模组端口列表（如语音模组 24454/UDP，最多 2 个）
    #[serde(default)]
    pub easytier_extra_ports: Vec<ExtraPortSpec>,
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.min_mb > 0 && self.min_mb <= self.max_mb,
            "最小内存必须为正数且不能超过最大内存"
        );
        Ok(())
    }

    pub async fn resolve_java(&self, default: Option<&Path>) -> Result<PathBuf> {
        use crate::java::*;
        if let Some(path) = self.java.as_deref().or(default) {
            return Ok(probe_java_executable(path).await?.path);
        }
        let major = required_java_major(&self.version, self.java_major);
        let candidates = discover_java_installations(None).await;
        Ok(select_best_java(&candidates, major)
            .with_context(|| format!("未找到 Java {major}，请在核心设置中选择 Java"))?
            .path
            .clone())
    }

    pub fn start_args(&self, dir: &Path) -> Result<Vec<String>> {
        self.validate()?;
        let mut args = vec![
            format!("-Xms{}M", self.min_mb),
            format!("-Xmx{}M", self.max_mb),
        ];
        args.extend(self.jvm_args.iter().cloned());
        if self.core == Core::Forge && self.jar.is_none() {
            let build = format!(
                "{}-{}",
                self.version,
                self.loader.as_deref().context("缺少 Forge 版本")?
            );
            validate_name(&build)?;
            let path = Path::new("libraries/net/minecraftforge/forge")
                .join(build)
                .join(if cfg!(windows) {
                    "win_args.txt"
                } else {
                    "unix_args.txt"
                });
            ensure!(dir.join(&path).is_file(), "Forge 启动参数文件缺失");
            args.push(format!("@{}", path.display()));
        } else if self.core == Core::NeoForge && self.jar.is_none() {
            let loader = self.loader.as_deref().context("缺少 NeoForge 版本")?;
            validate_name(loader)?;
            let path = Path::new("libraries/net/neoforged/neoforge")
                .join(loader)
                .join(if cfg!(windows) {
                    "win_args.txt"
                } else {
                    "unix_args.txt"
                });
            ensure!(dir.join(&path).is_file(), "NeoForge 启动参数文件缺失");
            args.push(format!("@{}", path.display()));
        } else {
            let jar = self.jar.as_deref().unwrap_or("server.jar");
            validate_name(jar)?;
            ensure!(dir.join(jar).is_file(), "找不到服务端核心 {jar}");
            args.extend(["-jar".into(), jar.into()]);
        }
        args.push("nogui".into());
        Ok(args)
    }
}

pub fn default_root() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("无法确定启动器目录")?
        .join("servers"))
}

pub fn validate_name(name: &str) -> Result<()> {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved_port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|s| {
            matches!(
                s,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    ensure!(
        !name.is_empty()
            && !name.starts_with('.')
            && !name.chars().any(char::is_control)
            && crate::loader::sanitize_instance_dir_name(name) == name
            && !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !reserved_port,
        "实例名称包含无效字符或保留名称"
    );
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Instance {
    pub path: PathBuf,
    pub name: String,
    pub settings: Settings,
}

pub fn scan(root: &Path) -> Result<(Vec<Instance>, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut items = Vec::new();
    if !root.try_exists()? {
        return Ok((items, warnings));
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type()?.is_dir() || name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let meta = path.join(METADATA);
        let discovered = if meta.is_file() {
            fs::read_to_string(&meta)
                .map_err(anyhow::Error::from)
                .and_then(|s| Ok(Some(toml::from_str(&s)?)))
        } else {
            discover::existing(&path)
        };
        let settings = match discovered {
            Ok(Some(settings)) => settings,
            Ok(None) => continue,
            Err(e) => {
                warnings.push(format!("无法读取 {name} 的配置：{e}"));
                continue;
            }
        };
        items.push(Instance {
            path,
            name,
            settings,
        });
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    Ok((items, warnings))
}

pub fn atomic_write(path: &Path, text: &str) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("无效的文件路径")?)?;
    tmp.write_all(text.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

pub fn save_settings(instance: &Instance, name: &str, settings: &Settings) -> Result<PathBuf> {
    validate_name(name)?;
    settings.validate()?;
    let content = toml::to_string_pretty(settings)?;
    let dest = instance.path.with_file_name(name);
    let changed = name != instance.name;
    if changed {
        ensure!(!dest.try_exists()?, "同名实例已经存在");
        fs::rename(&instance.path, &dest)?;
    }
    if let Err(e) = atomic_write(&dest.join(METADATA), &content) {
        if changed {
            fs::rename(&dest, &instance.path)?;
        }
        return Err(e);
    }
    Ok(dest)
}
