//! 单版本独立设置持久化（存放在 `<version_dir>/hatchy-version.toml`）。
//!
//! 设计原则：
//! - 所有覆写字段均设为可选，未设置时自动继承启动器全局设置；
//! - 配置文件随版本文件夹便携迁移，不污染游戏目录根结构；
//! - 若所有配置均恢复为默认值（继承全局），自动清理配置文件以保持版本文件夹洁净。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

/// 单版本独立配置文件名（位于 `<version_dir>/hatchy-version.toml`）。
pub const VERSION_SETTINGS_FILE: &str = "hatchy-version.toml";

/// 单版本 Java 运行时选择策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionJavaMode {
    /// 继承启动器全局 Java 设置（默认）
    #[default]
    InheritGlobal,
    /// 忽略全局手动指定的 Java，强制按当前 MC 版本自动匹配本机最佳 Java
    Auto,
    /// 使用该版本独立指定的 Java 可执行文件路径
    Custom,
}

/// 单个 Minecraft 版本的独立启动配置覆写模型。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VersionSettings {
    /// 独立最大堆内存（MB，对应 `-Xmx`）；`None` 表示继承全局设置
    pub max_memory_mb: Option<u32>,
    /// 单版本 Java 运行时策略（继承全局 / 强制自动匹配 / 独立指定路径）
    pub java_mode: VersionJavaMode,
    /// 当 `java_mode == Custom` 时使用的独立 Java 可执行文件路径
    pub java_path: Option<PathBuf>,
    /// 额外追加的自定义 JVM 参数（支持双引号/单引号包裹含空格参数）
    pub extra_jvm_args: String,
    /// 自定义启动窗口宽度（需与高度同时 `>= 320` 才生效）
    pub window_width: Option<u32>,
    /// 自定义启动窗口高度（需与宽度同时 `>= 240` 才生效）
    pub window_height: Option<u32>,
    /// 是否默认以全屏模式启动（附加 `--fullscreen`）
    pub fullscreen: bool,
    /// 该版本主动解除全局自动共享链接的资源目录名列表（如 `resourcepacks` / `shaderpacks`），
    /// 防止后续启动兜底钩子再次强行重新链接，尊重单版本独立管理决策。
    #[serde(default)]
    pub unlinked_shared_resources: Vec<String>,
}

impl VersionSettings {
    /// 判断是否全部处于「继承全局」的默认状态。
    pub fn is_default(&self) -> bool {
        self.max_memory_mb.is_none()
            && self.java_mode == VersionJavaMode::InheritGlobal
            && self.java_path.is_none()
            && self.extra_jvm_args.trim().is_empty()
            && self.window_width.is_none()
            && self.window_height.is_none()
            && !self.fullscreen
            && self.unlinked_shared_resources.is_empty()
    }

    /// 标记指定资源目录退出全局自动共享（主动解除链接后调用）。
    pub fn opt_out_shared_resource(&mut self, dir_name: &str) {
        let key = dir_name.trim().to_ascii_lowercase();
        if !key.is_empty() && !self.unlinked_shared_resources.iter().any(|k| k == &key) {
            self.unlinked_shared_resources.push(key);
        }
    }

    /// 清除指定资源目录的退出自动共享标记（用户重新链接后调用）。
    pub fn clear_shared_resource_opt_out(&mut self, dir_name: &str) {
        let key = dir_name.trim().to_ascii_lowercase();
        self.unlinked_shared_resources.retain(|k| k != &key);
    }

    /// 判断指定资源目录是否被当前版本主动排除了自动共享。
    pub fn is_shared_resource_opted_out(&self, dir_name: &str) -> bool {
        let key = dir_name.trim().to_ascii_lowercase();
        self.unlinked_shared_resources.iter().any(|k| k == &key)
    }

    /// 结合全局手动指定的 Java 路径，解析最终生效的 Java 路径：
    /// - `InheritGlobal`：沿用全局设置（全局指定则用全局，全局自动则自动）
    /// - `Auto`：返回 `None`，强制按该版本的 MC 版本号自动匹配最佳 Java
    /// - `Custom`：使用该版本独立指定的 `java_path`
    pub fn resolve_java_path(&self, global_java_path: Option<PathBuf>) -> Option<PathBuf> {
        match self.java_mode {
            VersionJavaMode::InheritGlobal => global_java_path,
            VersionJavaMode::Auto => None,
            VersionJavaMode::Custom => self.java_path.clone().or(global_java_path),
        }
    }

    /// 返回单版本配置文件的完整路径。
    pub fn file_path(version_dir: &Path) -> PathBuf {
        version_dir.join(VERSION_SETTINGS_FILE)
    }

    /// 从指定版本目录读取独立设置；若文件不存在或解析失败则返回默认继承配置。
    pub fn load_or_default(version_dir: &Path) -> Self {
        let path = Self::file_path(version_dir);
        if !path.is_file() {
            return Self::default();
        }
        let mut cfg: Self = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| toml::from_str(&raw).ok())
            .unwrap_or_default();
        // 向后兼容旧版无 java_mode 字段但已配置 java_path 的文件
        if cfg.java_mode == VersionJavaMode::InheritGlobal && cfg.java_path.is_some() {
            cfg.java_mode = VersionJavaMode::Custom;
        }
        cfg
    }

    /// 原子保存单版本独立配置；若全部恢复为默认继承状态则自动删除配置文件。
    pub fn save(&self, version_dir: &Path) -> Result<()> {
        let path = Self::file_path(version_dir);
        if self.is_default() {
            if path.is_file() {
                std::fs::remove_file(&path)?;
            }
            return Ok(());
        }

        std::fs::create_dir_all(version_dir)?;
        let content = toml::to_string_pretty(self)
            .map_err(|e| CoreError::Config(format!("序列化版本独立配置失败: {e}")))?;
        let tmp_path = path.with_extension("toml.tmp");
        std::fs::write(&tmp_path, content)?;
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&tmp_path, &path)?;
        Ok(())
    }

    /// 解析自定义的额外 JVM 参数列表（支持双引号与单引号包裹含空格的参数）。
    pub fn parsed_jvm_args(&self) -> Vec<String> {
        split_shell_args(&self.extra_jvm_args)
    }

    /// 返回生效的自定义启动窗口分辨率（仅在非全屏且宽高均有效时返回）。
    pub fn resolved_window_size(&self) -> Option<(u32, u32)> {
        if self.fullscreen {
            return None;
        }
        match (self.window_width, self.window_height) {
            (Some(w), Some(h)) if w >= 320 && h >= 240 => Some((w, h)),
            _ => None,
        }
    }
}

/// 将用户输入的 JVM 参数字符串拆分为独立参数数组，支持引号包裹。
pub fn split_shell_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => current.push(ch),
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                c if c.is_whitespace() => {
                    if !current.is_empty() {
                        args.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(ch),
            },
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_settings_roundtrip_and_auto_cleanup() {
        let dir = std::env::temp_dir().join(format!("hatchy-ver-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cfg = VersionSettings {
            max_memory_mb: Some(6144),
            java_mode: VersionJavaMode::Custom,
            java_path: Some(PathBuf::from(r"C:\Java\jdk-21\bin\java.exe")),
            extra_jvm_args: r#"-XX:+UseG1GC "-Duser.name=Demo Player""#.to_string(),
            window_width: Some(1280),
            window_height: Some(720),
            fullscreen: false,
            unlinked_shared_resources: vec!["resourcepacks".to_string()],
        };
        cfg.save(&dir).expect("保存版本配置失败");
        assert!(VersionSettings::file_path(&dir).is_file());

        let loaded = VersionSettings::load_or_default(&dir);
        assert_eq!(cfg, loaded);
        assert_eq!(loaded.resolved_window_size(), Some((1280, 720)));
        assert_eq!(
            loaded.parsed_jvm_args(),
            vec!["-XX:+UseG1GC", "-Duser.name=Demo Player"]
        );

        // 验证三种 Java 策略的解析语义
        let global = Some(PathBuf::from(r"C:\Java\global-21\bin\java.exe"));
        assert_eq!(
            VersionSettings {
                java_mode: VersionJavaMode::InheritGlobal,
                ..Default::default()
            }
            .resolve_java_path(global.clone()),
            global
        );
        assert_eq!(
            VersionSettings {
                java_mode: VersionJavaMode::Auto,
                ..Default::default()
            }
            .resolve_java_path(global.clone()),
            None
        );
        assert_eq!(
            loaded.resolve_java_path(global),
            Some(PathBuf::from(r"C:\Java\jdk-21\bin\java.exe"))
        );

        // 恢复为全默认后保存应自动删除文件，避免冗余垃圾
        VersionSettings::default()
            .save(&dir)
            .expect("重置默认配置失败");
        assert!(!VersionSettings::file_path(&dir).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
