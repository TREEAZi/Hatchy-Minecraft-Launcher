//! 启动器全局配置（`config.toml`）数据模型与安全持久化读写。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Result;

/// 界面主题风格（与设计稿双主题色板一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// 蛋壳浅色
    #[default]
    Light,
    /// 暖巢深色
    Dark,
}

/// 吉祥物与启动器像素图标组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IconPack {
    /// 新版像素图标组（`assets/icons/new_icon/`）
    #[default]
    New,
    /// 旧版图标组（历史吉祥物与像素蛋壳）
    Legacy,
}

/// 下载镜像源选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadMirror {
    /// BMCLAPI 社区镜像（国内推荐）
    #[default]
    Bmclapi,
    /// Mojang 官方源
    Official,
}

/// 启动器全局配置模型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 外观主题
    pub theme: ThemeMode,
    /// 当前启用的自定义主题名（对应 `.hatchy/theme/<主题名>.toml`；为 `Some` 时与内置 `theme` 互斥覆盖）
    #[serde(default)]
    pub custom_theme: Option<String>,
    /// 吉祥物与启动器图标组（新版像素 / 旧版图标）
    #[serde(default)]
    pub icon_pack: IconPack,
    /// 最大堆内存（MB，对应 `-Xmx`）
    pub max_memory_mb: u32,
    /// 用户手动指定的默认 Java 路径（为空时自动探测匹配）
    pub default_java_path: Option<PathBuf>,
    /// 资源下载源
    pub download_mirror: DownloadMirror,
    /// 下载并发数（默认 64）
    pub download_concurrency: usize,
    /// 用户添加的 Minecraft 游戏目录列表（版本列表实时扫描各目录的 `versions/`）
    pub game_dirs: Vec<PathBuf>,
    /// 实例管理当前正在浏览的游戏目录，同时作为下载中心默认安装目录（为 `None` 表示尚未配置目录）
    pub active_game_dir: Option<PathBuf>,
    /// 当前选定要启动的版本所属的游戏目录（与 `active_game_dir` 解耦，切换实例管理目录不更改选中版本）
    pub active_version_game_dir: Option<PathBuf>,
    /// 当前选定要启动的版本目录名（如 `Minecraft · 26.3`、`1.21.4`）
    pub active_version_name: Option<String>,
    /// 默认离线玩家名
    pub player_name: String,
    /// 可选全局 HTTP/HTTPS 网络代理地址（如 `http://127.0.0.1:7890`，为空则直连）
    pub proxy_url: Option<String>,
    /// 下载模组时自动在文件名前添加 MC 百科中文译名前缀（`[中文名]原文件名`）
    pub rename_mod_with_zh_name: bool,
    /// 全局共享资源目录配置（键为资源子目录名，如 `resourcepacks` / `shaderpacks` / `saves` / `screenshots`）
    #[serde(default)]
    pub shared_resource_dirs: BTreeMap<String, PathBuf>,
    /// 新版本创建或首次启动准备目录时，是否自动将已配置共享源的空/缺失资源目录通过 Junction 联接
    #[serde(default = "default_auto_link_shared_resources")]
    pub auto_link_shared_resources: bool,
    /// 减弱界面过渡动画（开启后联动 GPUI `reduce_motion`，所有动效即时收敛）
    #[serde(default)]
    pub reduce_motion: bool,
    /// 启动器打开时是否在后台静默自动检查新版本（默认开启，12 小时冷却）
    #[serde(default = "default_auto_check_update")]
    pub auto_check_update: bool,
    /// 用户主动选择跳过的更新版本号（后台静默检查跳过该版本，手动检查不受限）
    #[serde(default)]
    pub skipped_update_version: Option<String>,
    /// 最近一次完成自动更新检查的 Unix 秒级时间戳（用于 12 小时冷却节流）
    #[serde(default)]
    pub last_update_check_at: Option<i64>,
    /// 联机信令 Worker 地址（为空则使用内置默认 `https://mp.hatchy.top`）
    #[serde(default)]
    pub mp_signaling_url: Option<String>,
    /// 开房默认最大联机人数（默认 8）
    #[serde(default = "default_mp_max_players")]
    pub mp_default_max_players: u8,
}

const fn default_mp_max_players() -> u8 {
    8
}

const fn default_auto_link_shared_resources() -> bool {
    true
}

const fn default_auto_check_update() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Light,
            custom_theme: None,
            icon_pack: IconPack::New,
            max_memory_mb: 4096,
            default_java_path: None,
            download_mirror: DownloadMirror::Bmclapi,
            download_concurrency: 64,
            game_dirs: Vec::new(),
            active_game_dir: None,
            active_version_game_dir: None,
            active_version_name: None,
            player_name: "Player".to_string(),
            proxy_url: None,
            rename_mod_with_zh_name: true,
            shared_resource_dirs: BTreeMap::new(),
            auto_link_shared_resources: true,
            reduce_motion: false,
            auto_check_update: true,
            skipped_update_version: None,
            last_update_check_at: None,
            mp_signaling_url: None,
            mp_default_max_players: default_mp_max_players(),
        }
    }
}

impl AppConfig {
    /// 从指定路径读取配置文件；若文件不存在则返回默认配置。
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        let config = toml::from_str(&raw)?;
        Ok(config)
    }

    /// 将当前配置原子写入指定路径（先写临时文件再替换，避免异常中断损坏配置）。
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = toml::to_string_pretty(self)?;
        let tmp_path = path.with_extension("toml.tmp");
        std::fs::write(&tmp_path, content)?;
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_config_toml_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hatchy-cfg-test-{}", std::process::id()));
        let path = dir.join("config.toml");

        let cfg = AppConfig {
            theme: ThemeMode::Dark,
            custom_theme: Some("深海蓝".into()),
            icon_pack: IconPack::Legacy,
            max_memory_mb: 6144,
            default_java_path: Some(PathBuf::from(r"C:\Program Files\Zulu\zulu-21\bin\java.exe")),
            download_mirror: DownloadMirror::Official,
            download_concurrency: 32,
            game_dirs: vec![PathBuf::from(r"C:\Users\Demo\AppData\Roaming\.minecraft")],
            active_game_dir: Some(PathBuf::from(r"C:\Users\Demo\AppData\Roaming\.minecraft")),
            active_version_game_dir: Some(PathBuf::from(
                r"C:\Users\Demo\AppData\Roaming\.minecraft",
            )),
            active_version_name: Some("Minecraft · 26.3".into()),
            player_name: "TreeAzi".into(),
            proxy_url: Some("http://127.0.0.1:7890".into()),
            rename_mod_with_zh_name: false,
            shared_resource_dirs: BTreeMap::from([(
                "resourcepacks".to_string(),
                PathBuf::from(r"E:\MCShared\resourcepacks"),
            )]),
            auto_link_shared_resources: true,
            reduce_motion: true,
            auto_check_update: false,
            skipped_update_version: Some("0.2.0".into()),
            last_update_check_at: Some(1_765_123_456),
            mp_signaling_url: Some("https://mp.hatchy.top".into()),
            mp_default_max_players: 12,
        };

        cfg.save(&path).expect("保存 config.toml 失败");
        let loaded = AppConfig::load_or_default(&path).expect("读取 config.toml 失败");
        assert_eq!(cfg, loaded);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
