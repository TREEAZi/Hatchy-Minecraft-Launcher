//! 统一高并发异步下载核心模块。
//!
//! 统一收口项目内所有文件与小资源下载能力：
//! - 全局共享 HTTP 连接池与代理管理（[`client`]）
//! - 多算法文件完整性校验（SHA1 / SHA-256 / SHA-512 / MD5，[`checksum`]）
//! - 原子写盘、Windows 锁重试与安装目录事务回滚守卫（[`atomic`]）
//! - 多镜像源改写、顺序故障转移与 Hedged 阶梯竞速（[`mirror`] / [`source`]）
//! - 暂停 / 继续 / 毫秒级取消控制（[`control`]）与实时速率统计（[`progress`]）
//! - 单文件、内存小文件与批量 `FailFast`/`BestEffort` 核心引擎（[`engine`]）
//! - Minecraft 完整版本补全安装（[`installer`]）

pub mod atomic;
pub mod checksum;
pub mod client;
pub mod control;
pub mod engine;
pub mod event;
pub mod installer;
pub mod mirror;
pub mod progress;
pub mod scheduler;
pub mod source;
pub mod verify;

pub use atomic::{
    InstallDirGuard, PartFileGuard, atomic_rename_with_retry, part_file_path, write_file_atomic,
};
pub use checksum::{
    Checksum, MultiHasher, compute_bytes_sha1, compute_bytes_sha256, compute_file_sha1,
    compute_file_sha256, hex_lower, verify_file_checksums, verify_file_integrity,
    verify_file_sha256,
};
pub use client::{
    DEFAULT_CHUNK_READ_TIMEOUT, DEFAULT_HEADER_TIMEOUT, GLOBAL_DOWNLOAD_CONCURRENCY_LIMIT,
    build_http_client, build_http_client_with_proxy, get_global_http_proxy,
    global_download_semaphore, set_global_http_proxy, test_http_proxy, validate_proxy_url,
};
pub use control::{ControlState, DownloadControl};
pub use engine::{
    BatchFailureMode, BatchOptions, BatchReport, BytesDownloadRequest, DownloadEngine,
    FileDownloadOutcome, FileDownloadRequest, TaskFailure, TransferPolicy,
};
pub use event::DownloadEvent;
pub use installer::{
    InstallReport, extract_natives_for_meta, install_version, install_version_controlled,
};
pub use mirror::{MCIM_MIRROR_ROOT, SourceStrategy, rewrite_cdn_url_to_mcim};
pub use progress::{SpeedTracker, TransferProgress};
pub use scheduler::{DownloadScheduler, DownloadSummary, DownloadTask};
/// 统一复用的共享 HTTP 客户端类型别名（避免上层 UI 直接依赖 `reqwest`）。
pub type HttpClient = reqwest::Client;
pub use source::{BmclapiSource, DownloadSource, MirrorSource, OfficialSource};
pub use verify::is_file_valid;
