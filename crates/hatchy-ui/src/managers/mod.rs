//! 长期存活的业务状态管理器层（Manager / Store）。
//!
//! 架构职责：
//! - 全部业务状态、后台异步 `Task` 与 `CoreBridge` 通信均收口于本层，由根组件 `HatchyApp` 长期持有；
//! - 任何页面视图（`views::*`）只保存自身临时交互态（表单、筛选、滚动/焦点句柄），通过 `cx.observe(...)`
//!   监听对应 Manager 的状态变化，切换菜单销毁页面时绝不中断后台任务。

pub mod app_store;
pub mod download_manager;
pub mod multiplayer_manager;
pub mod server_manager;
pub mod wardrobe_manager;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::state::{
    AccountModalTab, AppRoute, DownloadTab, PendingGameDirAction, VersionManageTab,
};

pub use app_store::{AppStore, AppStoreSignal};
pub use download_manager::{DownloadManager, DownloadSignal, InstallTaskPhase, InstallTaskState};
pub use multiplayer_manager::MultiplayerManager;
pub use server_manager::{
    MAX_SERVER_LOGS, ServerInstallMeta, ServerInstallProgressState, ServerLiveState, ServerManager,
    ServerSignal,
};
pub use wardrobe_manager::WardrobeManager;

static NEXT_PAGE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

/// 分配全局单调递增的页面视图实例编号，确保不同页面及每次重建后的 `ElementId` 完全隔离。
pub fn next_page_instance_id() -> u64 {
    NEXT_PAGE_INSTANCE_ID.fetch_add(1, Ordering::Relaxed)
}

/// 子页面向根组件 `HatchyApp` 发起的导航与全局浮层请求（通过 `EventEmitter<NavAction>` 派发）。
#[derive(Debug, Clone)]
pub enum NavAction {
    /// 切换到指定游玩模式主页面（始终在事件回调内重建目标页面）
    SwitchRoute(AppRoute),
    /// 切换到下载中心并预选指定标签页（仅在无进行中下载任务时生效）
    SwitchToDownloadTab(DownloadTab),
    /// 进入某个已安装版本的独立管理模式
    EnterVersionManage {
        game_dir: PathBuf,
        ver_name: String,
        tab: VersionManageTab,
        return_route: AppRoute,
    },
    /// 当前正在管理的版本已重命名，同步侧边栏标题
    RenameManagingVersion(String),
    /// 退出版本独立管理模式，返回进入前来源页
    ExitVersionManage,
    /// 打开全局账号管理弹窗并定位到指定标签页
    OpenAccountModal(AccountModalTab),
    /// 打开全局自动更新弹窗
    OpenUpdateModal,
    /// 当前游戏目录为空时，弹出目录配置引导弹窗并挂起后续意图
    PromptEmptyGameDir(PendingGameDirAction),
    /// 为指定账号打开皮肤与披风管理页
    OpenWardrobeForAccount(String),
}
