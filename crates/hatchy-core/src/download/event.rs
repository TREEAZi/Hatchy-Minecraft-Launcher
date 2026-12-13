//! 结构化下载进度事件定义（供 CLI 进度条与 Phase 2 GPUI 异步通道复用）。

use std::path::PathBuf;

/// 并发下载调度器发出的进度事件。
#[derive(Debug, Clone)]
pub enum DownloadEvent {
    /// 下载批次开始
    Started {
        /// 本次总任务文件数
        total_files: usize,
        /// 已知总字节数（用于进度条展示）
        total_bytes: u64,
    },
    /// 本地文件已存在且 SHA1/大小校验完整，直接跳过
    FileSkipped {
        /// 文件逻辑名称
        name: String,
        /// 本地路径
        path: PathBuf,
        /// 跳过的字节数
        bytes: u64,
    },
    /// 单个文件收到分块数据
    FileProgress {
        /// 文件逻辑名称
        name: String,
        /// 本次增量下载字节数
        downloaded_delta: u64,
    },
    /// 单个文件下载并校验完成
    FileCompleted {
        /// 文件逻辑名称
        name: String,
        /// 文件总字节数
        bytes: u64,
    },
    /// 单个文件下载失败，正在进行指数退避重试
    FileRetrying {
        /// 文件逻辑名称
        name: String,
        /// 当前重试序号（从 1 开始）
        attempt: u32,
        /// 失败原因
        error: String,
    },
    /// 整个下载批次全部完成
    Finished {
        /// 实际下载的文件数
        downloaded_files: usize,
        /// 校验通过跳过的文件数
        skipped_files: usize,
        /// 涉及的总字节数
        total_bytes: u64,
    },
    /// 安装子阶段状态变更（如进入无法暂停的外部安装器/处理器执行环节）
    StageChanged {
        /// 阶段中文说明
        stage: String,
        /// 当前阶段是否支持暂停（外部 Java 处理器/安装器执行期间为 `false`）
        can_pause: bool,
    },
}
