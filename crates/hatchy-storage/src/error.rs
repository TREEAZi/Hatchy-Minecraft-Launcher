//! 存储层统一错误类型定义。

use thiserror::Error;

/// `hatchy-storage` 统一结果类型别名。
pub type Result<T> = std::result::Result<T, StorageError>;

/// `hatchy-storage` 统一错误枚举。
#[derive(Debug, Error)]
pub enum StorageError {
    /// 文件系统 I/O 错误
    #[error("读写配置文件失败: {0}")]
    Io(#[from] std::io::Error),

    /// TOML 反序列化错误
    #[error("解析 TOML 配置失败: {0}")]
    TomlDe(#[from] toml::de::Error),

    /// TOML 序列化错误
    #[error("序列化 TOML 配置失败: {0}")]
    TomlSer(#[from] toml::ser::Error),

    /// 系统钥匙串访问错误
    #[error("系统钥匙串操作失败: {0}")]
    Keyring(String),

    /// SQLite 数据库读写错误
    #[error("SQLite 数据库操作失败: {0}")]
    Sqlite(#[from] rusqlite::Error),
}
