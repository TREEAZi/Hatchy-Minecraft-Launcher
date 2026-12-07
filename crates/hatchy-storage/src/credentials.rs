//! 系统钥匙串凭据安全存储封装（基于 `keyring` 调用 Windows 凭据管理器 / macOS Keychain）。
//!
//! 用于加密保存微软正版账号的 OAuth Refresh Token，严禁明文落盘至任何 TOML/JSON 文件。

use keyring::Entry;

use crate::error::{Result, StorageError};

/// 注册在操作系统凭据管理器中的服务标识。
const KEYRING_SERVICE: &str = "com.hatchy.launcher";

fn entry_for_account(account_uuid: &str) -> Result<Entry> {
    let key = format!("ms-refresh-{account_uuid}");
    Entry::new(KEYRING_SERVICE, &key).map_err(|e| StorageError::Keyring(e.to_string()))
}

/// 将指定正版账号的微软 Refresh Token 安全写入系统钥匙串。
pub fn save_refresh_token(account_uuid: &str, refresh_token: &str) -> Result<()> {
    let entry = entry_for_account(account_uuid)?;
    entry
        .set_password(refresh_token)
        .map_err(|e| StorageError::Keyring(format!("写入 Refresh Token 失败: {e}")))
}

/// 从系统钥匙串读取指定正版账号的微软 Refresh Token；若不存在则返回 `Ok(None)`。
pub fn load_refresh_token(account_uuid: &str) -> Result<Option<String>> {
    let entry = entry_for_account(account_uuid)?;
    match entry.get_password() {
        Ok(token) => Ok(Some(token)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(StorageError::Keyring(format!(
            "读取 Refresh Token 失败: {err}"
        ))),
    }
}

/// 从系统钥匙串删除指定账号的 Refresh Token（账号退出或删除时调用）。
pub fn delete_refresh_token(account_uuid: &str) -> Result<()> {
    let entry = entry_for_account(account_uuid)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(StorageError::Keyring(format!(
            "删除 Refresh Token 失败: {err}"
        ))),
    }
}

fn entry_for_yggdrasil(account_id: &str) -> Result<Entry> {
    let key = format!("yggdrasil-{account_id}");
    Entry::new(KEYRING_SERVICE, &key).map_err(|e| StorageError::Keyring(e.to_string()))
}

/// 将外置登录（Authlib-Injector / Yggdrasil）令牌载荷安全写入系统钥匙串。
pub fn save_yggdrasil_token(account_id: &str, payload: &str) -> Result<()> {
    let entry = entry_for_yggdrasil(account_id)?;
    entry
        .set_password(payload)
        .map_err(|e| StorageError::Keyring(format!("写入外置登录凭据失败: {e}")))
}

/// 从系统钥匙串读取外置登录令牌载荷；若不存在则返回 `Ok(None)`。
pub fn load_yggdrasil_token(account_id: &str) -> Result<Option<String>> {
    let entry = entry_for_yggdrasil(account_id)?;
    match entry.get_password() {
        Ok(token) => Ok(Some(token)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(err) => Err(StorageError::Keyring(format!(
            "读取外置登录凭据失败: {err}"
        ))),
    }
}

/// 从系统钥匙串删除指定外置登录账号的凭据。
pub fn delete_yggdrasil_token(account_id: &str) -> Result<()> {
    let entry = entry_for_yggdrasil(account_id)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(err) => Err(StorageError::Keyring(format!(
            "删除外置登录凭据失败: {err}"
        ))),
    }
}
