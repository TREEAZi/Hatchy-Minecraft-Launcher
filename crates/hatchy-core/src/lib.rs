//! Hatchy 核心引擎库（零 GUI 依赖）。
//!
//! 按功能域划分为以下模块：
//! - [`auth`]：离线账号与微软正版 OAuth2 认证链路
//! - [`meta`]：版本清单、版本详情 JSON、`rules` 求值与 `inheritsFrom` 合并
//! - [`download`]：高并发异步下载、SHA1 校验与镜像源抽象
//! - [`java`]：本机 Java 探测、版本匹配与自动下载
//! - [`launch`]：JVM/游戏参数拼装、子进程拉起与日志流
//! - [`loader`]：Fabric / Quilt / NeoForge / Forge 加载器安装
//! - [`instance`]：实例管理与版本目录隔离
//! - [`platform`]：Modrinth / CurseForge 平台 API 封装
//! - [`updater`]：启动器自动更新（双源清单、SHA-256 校验、安全解压与自举替换）

pub mod auth;
pub mod download;
pub mod error;
pub mod error_text;
pub mod instance;
pub mod java;
pub mod launch;
pub mod loader;
pub mod logging;
pub mod meta;
pub mod multiplayer;
pub mod platform;
pub mod server;
pub mod supervised;
pub mod system;
pub mod updater;

pub use error::{CoreError, Result};
pub use error_text::brief_ui_error;
pub use system::{SystemMemoryInfo, query_system_memory};

/// 返回当前核心引擎版本号。
pub const fn core_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
