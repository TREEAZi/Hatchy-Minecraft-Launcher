//! Hatchy 本地持久化层。
//!
//! 负责：
//! - 全局配置 `config.toml` 读写（[`config`]）
//! - 本地实例索引 `instances.toml` 持久化（[`instance_index`]）
//! - 多账号元信息 `accounts.toml` 持久化（[`accounts`]）
//! - 系统钥匙串凭据安全存储封装（[`credentials`]）
//! - SQLite 数据库（`hatchy.db`）：游戏时间会话统计（[`playtime`]）与本地皮肤收藏库（[`skin_library`]）

pub mod accounts;
pub mod config;
pub mod credentials;
pub mod custom_theme;
pub mod db;
pub mod error;
pub mod instance_index;
pub mod playtime;
pub mod skin_library;

pub use accounts::{AccountStore, StoredAccount, StoredAccountKind};
pub use config::{AppConfig, DownloadMirror, IconPack, ThemeMode, WallpaperConfig};
pub use custom_theme::{
    CustomThemeColors, CustomThemeSpec, infer_theme_mode_from_bg, parse_custom_theme_str,
    parse_hex_rgb, scan_custom_themes,
};
pub use credentials::{
    delete_refresh_token, delete_yggdrasil_token, load_refresh_token, load_yggdrasil_token,
    save_refresh_token, save_yggdrasil_token,
};
pub use db::open_hatchy_db;
pub use error::{Result, StorageError};
pub use instance_index::{InstanceIndex, InstanceRecord, unix_now_secs};
pub use playtime::{
    HeatmapDayCell, NewPlaytimeSession, PlaytimeDashboardSnapshot, PlaytimeRange,
    PlaytimeRepository, PlaytimeSessionRecord, VersionPlaytimeSummary,
};
pub use skin_library::{
    OFFICIAL_DEFAULT_SKINS, OfficialDefaultSkinSpec, SavedSkinEntry, SkinLibraryRepository,
    SkinModelVariant,
};
