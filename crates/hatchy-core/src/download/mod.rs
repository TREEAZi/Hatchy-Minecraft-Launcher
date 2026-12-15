//! 高并发异步下载引擎模块。
//!
//! 负责镜像源抽象（Mojang 官方源 / BMCLAPI 社区镜像）、并发调度、暂停/继续/取消控制、
//! SHA1 校验、进度事件与完整版本补全。

pub mod control;
pub mod event;
pub mod installer;
pub mod scheduler;
pub mod source;
pub mod verify;

pub use control::{ControlState, DownloadControl};
pub use event::DownloadEvent;
pub use installer::{
    InstallReport, extract_natives_for_meta, install_version, install_version_controlled,
};
pub use scheduler::{
    DownloadScheduler, DownloadSummary, DownloadTask, build_http_client,
    build_http_client_with_proxy, get_global_http_proxy, set_global_http_proxy, test_http_proxy,
    validate_proxy_url,
};
/// 统一复用的共享 HTTP 客户端类型别名（避免上层 UI 直接依赖 `reqwest`）。
pub type HttpClient = reqwest::Client;
pub use source::{BmclapiSource, DownloadSource, MirrorSource, OfficialSource};
pub use verify::{compute_file_sha1, is_file_valid};
