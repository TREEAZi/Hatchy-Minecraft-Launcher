//! 核心引擎统一错误类型定义。

use thiserror::Error;

/// `hatchy-core` 统一结果类型别名。
pub type Result<T> = std::result::Result<T, CoreError>;

/// `hatchy-core` 统一错误枚举。
#[derive(Debug, Error)]
pub enum CoreError {
    /// 文件系统 I/O 错误
    #[error("文件系统操作失败: {0}")]
    Io(#[from] std::io::Error),

    /// HTTP 网络请求错误
    #[error("网络请求失败: {0}")]
    Http(#[from] reqwest::Error),

    /// JSON 解析或序列化错误
    #[error("JSON 数据处理失败: {0}")]
    Json(#[from] serde_json::Error),

    /// ZIP 解压错误
    #[error("压缩包解压失败: {0}")]
    Zip(#[from] zip::result::ZipError),

    /// 版本元数据无效或缺失
    #[error("版本元数据错误: {0}")]
    Meta(String),

    /// 下载或校验失败
    #[error("资源下载失败: {0}")]
    Download(String),

    /// 用户主动取消下载或安装任务
    #[error("任务已取消")]
    Cancelled,

    /// 模组加载器或平台 API 错误
    #[error("加载器/平台服务失败: {0}")]
    Loader(String),

    /// Java 环境缺失或不匹配
    #[error("Java 运行时错误: {0}")]
    Java(String),

    /// 认证与账号凭据错误
    #[error("账号认证失败: {0}")]
    Auth(String),

    /// 游戏进程启动或运行异常
    #[error("游戏启动失败: {0}")]
    Launch(String),

    /// 配置文件读写或格式错误
    #[error("配置处理失败: {0}")]
    Config(String),

    /// 实例目录运维操作错误（重命名/删除等）
    #[error("实例操作失败: {0}")]
    Instance(String),

    /// 内置联机服务（信令、协议守卫、EasyTier 隧道）错误
    #[error("联机服务错误: {0}")]
    Multiplayer(String),

    /// 启动器自动更新错误
    #[error("自动更新失败: {0}")]
    Updater(String),

    /// 尚未实现的功能占位错误
    #[error("功能尚未实现: {0}")]
    Unimplemented(&'static str),
}
