//! 多账号非敏感元信息持久化（`accounts.toml`）。
//!
//! 仅保存玩家名、UUID、账号类型与本地头像缓存路径；
//! 微软 OAuth Refresh Token 统一交由 [`crate::credentials`] 存入操作系统钥匙串。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Result;

/// 持久化账号类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredAccountKind {
    Offline,
    Microsoft,
    AuthlibInjector,
}

/// 单个本地保存的账号元信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAccount {
    /// 账号唯一标识（微软账号用标准 UUID，离线账号用 `offline-<uuid>`，外置账号用 `yggdrasil-<uuid>`）
    pub id: String,
    /// 玩家显示名
    pub username: String,
    /// 标准带连字符 UUID
    pub uuid: String,
    /// 账号类型
    pub kind: StoredAccountKind,
    /// 皮肤地址（仅正版/外置账号）
    #[serde(default)]
    pub skin_url: Option<String>,
    /// 本地已缓存的 64px 头像 PNG 路径
    #[serde(default)]
    pub avatar_path: Option<PathBuf>,
    /// 外置登录（Authlib-Injector）皮肤站 API Root 地址
    #[serde(default)]
    pub auth_server_url: Option<String>,
    /// 外置登录皮肤站展示名称（如 `LittleSkin`）
    #[serde(default)]
    pub auth_server_name: Option<String>,
}

/// 多账号持久化容器（`accounts.toml`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountStore {
    /// 当前选中账号 ID
    #[serde(default)]
    pub active_account_id: Option<String>,
    /// 全部已保存账号列表
    #[serde(default)]
    pub accounts: Vec<StoredAccount>,
}

impl AccountStore {
    /// 读取多账号文件；不存在则返回空列表。
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        let store = toml::from_str(&raw)?;
        Ok(store)
    }

    /// 原子保存多账号配置至磁盘。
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

    /// 插入或按 `id` 更新账号，并可选择设为当前激活账号。
    pub fn upsert(&mut self, account: StoredAccount, set_active: bool) {
        let id = account.id.clone();
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.id == id) {
            *existing = account;
        } else {
            self.accounts.push(account);
        }
        if set_active || self.active_account_id.is_none() {
            self.active_account_id = Some(id);
        }
    }

    /// 移除指定 ID 的账号并自动维护 `active_account_id`。
    pub fn remove(&mut self, id: &str) -> Option<StoredAccount> {
        let pos = self.accounts.iter().position(|a| a.id == id)?;
        let removed = self.accounts.remove(pos);
        if self.active_account_id.as_deref() == Some(id) {
            self.active_account_id = self.accounts.first().map(|a| a.id.clone());
        }
        Some(removed)
    }

    /// 将指定 ID 的账号移动到目标索引位置（自动钳位边界，保持 `active_account_id` 不变）。
    /// 若顺序实际发生变化返回 `true`，否则返回 `false`。
    pub fn reorder(&mut self, from_id: &str, to_index: usize) -> bool {
        if self.accounts.len() < 2 {
            return false;
        }
        let Some(from_idx) = self.accounts.iter().position(|a| a.id == from_id) else {
            return false;
        };
        let clamped_to = to_index.min(self.accounts.len() - 1);
        if from_idx == clamped_to {
            return false;
        }
        let item = self.accounts.remove(from_idx);
        self.accounts.insert(clamped_to, item);
        true
    }

    /// 获取当前激活账号。
    pub fn active(&self) -> Option<&StoredAccount> {
        if let Some(id) = &self.active_account_id
            && let Some(found) = self.accounts.iter().find(|a| &a.id == id)
        {
            return Some(found);
        }
        self.accounts.first()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_store_roundtrip_and_switch() {
        let dir = std::env::temp_dir().join(format!("hatchy-acc-test-{}", std::process::id()));
        let path = dir.join("accounts.toml");

        let mut store = AccountStore::default();
        store.upsert(
            StoredAccount {
                id: "offline-1".into(),
                username: "Player".into(),
                uuid: "a01e3843-e521-3998-958a-f459800e4d11".into(),
                kind: StoredAccountKind::Offline,
                skin_url: None,
                avatar_path: None,
                auth_server_url: None,
                auth_server_name: None,
            },
            true,
        );
        store.upsert(
            StoredAccount {
                id: "069a79f4-44e9-4726-a5be-fca90e38aaf5".into(),
                username: "Notch".into(),
                uuid: "069a79f4-44e9-4726-a5be-fca90e38aaf5".into(),
                kind: StoredAccountKind::Microsoft,
                skin_url: Some("https://textures.minecraft.net/texture/demo".into()),
                avatar_path: None,
                auth_server_url: None,
                auth_server_name: None,
            },
            true,
        );
        store.save(&path).expect("保存 accounts.toml 失败");

        let mut loaded = AccountStore::load_or_default(&path).expect("读取 accounts.toml 失败");
        assert_eq!(loaded.accounts.len(), 2);
        assert_eq!(loaded.active().unwrap().username, "Notch");

        let removed = loaded.remove("069a79f4-44e9-4726-a5be-fca90e38aaf5");
        assert!(removed.is_some());
        assert_eq!(loaded.active().unwrap().username, "Player");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_store_reorder_persists_and_preserves_active() {
        let dir =
            std::env::temp_dir().join(format!("hatchy-acc-reorder-test-{}", std::process::id()));
        let path = dir.join("accounts.toml");
        let make_acc = |id: &str, name: &str| StoredAccount {
            id: id.into(),
            username: name.into(),
            uuid: "a01e3843-e521-3998-958a-f459800e4d11".into(),
            kind: StoredAccountKind::Offline,
            skin_url: None,
            avatar_path: None,
            auth_server_url: None,
            auth_server_name: None,
        };

        let mut store = AccountStore::default();
        store.upsert(make_acc("a1", "Alpha"), false);
        store.upsert(make_acc("a2", "Beta"), true);
        store.upsert(make_acc("a3", "Gamma"), false);

        // 将末尾账号拖到首位，激活账号应仍为 Beta
        assert!(store.reorder("a3", 0));
        assert_eq!(
            store
                .accounts
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a3", "a1", "a2"]
        );
        assert_eq!(store.active().unwrap().id, "a2");

        // 越界目标索引应安全钳位到末尾
        assert!(store.reorder("a3", 99));
        assert_eq!(
            store
                .accounts
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a1", "a2", "a3"]
        );
        assert!(!store.reorder("a1", 0));

        store.save(&path).expect("保存排序后的账号列表失败");
        let loaded = AccountStore::load_or_default(&path).expect("重新加载账号列表失败");
        assert_eq!(loaded.accounts, store.accounts);
        assert_eq!(loaded.active().unwrap().id, "a2");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
