//! 本地实例索引持久化（`instances.toml`）。
//!
//! 记录实例名、Minecraft 版本、加载器、累计游玩时长、上次启动时间与独立游戏目录。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::Result;

/// 单个本地游戏实例的索引元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRecord {
    /// 实例唯一标识
    pub id: String,
    /// 实例展示名称
    pub name: String,
    /// Minecraft 版本号（例如 `1.21.4`）
    pub mc_version: String,
    /// 加载器描述（例如 `Vanilla`、`Fabric 0.16.10`）
    #[serde(default = "default_loader")]
    pub loader: String,
    /// 累计游玩时长（秒）
    #[serde(default)]
    pub play_time_secs: u64,
    /// 上次启动时间戳（Unix 秒，未启动过则为 `None`）
    #[serde(default)]
    pub last_played_at: Option<i64>,
    /// 实例独立运行目录（为空时使用默认 `.minecraft`）
    #[serde(default)]
    pub game_dir: Option<PathBuf>,
}

fn default_loader() -> String {
    "Vanilla".to_string()
}

impl InstanceRecord {
    /// 新建一个空白原版实例记录。
    pub fn new_vanilla(
        id: impl Into<String>,
        name: impl Into<String>,
        mc_version: impl Into<String>,
        game_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            mc_version: mc_version.into(),
            loader: "Vanilla".to_string(),
            play_time_secs: 0,
            last_played_at: None,
            game_dir,
        }
    }

    /// 格式化累计游玩时长（中文友好显示）。
    pub fn play_time_display(&self) -> String {
        if self.play_time_secs == 0 {
            return "尚未游玩".to_string();
        }
        if self.play_time_secs < 60 {
            return format!("累计 {} 秒", self.play_time_secs);
        }
        if self.play_time_secs < 3600 {
            return format!("累计 {} 分钟", self.play_time_secs / 60);
        }
        let hours = self.play_time_secs as f64 / 3600.0;
        format!("累计 {hours:.1} 小时")
    }

    /// 格式化上次启动相对时间。
    pub fn last_played_display(&self) -> String {
        let Some(ts) = self.last_played_at else {
            return "从未启动".to_string();
        };
        let now = unix_now_secs();
        let diff = (now - ts).max(0);
        if diff < 60 {
            "刚刚".to_string()
        } else if diff < 3600 {
            format!("{} 分钟前", diff / 60)
        } else if diff < 86400 {
            format!("{} 小时前", diff / 3600)
        } else {
            format!("{} 天前", diff / 86400)
        }
    }
}

/// 实例索引集合（持久化于 `instances.toml`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceIndex {
    /// 全部实例列表
    #[serde(default)]
    pub instances: Vec<InstanceRecord>,
}

impl InstanceIndex {
    /// 读取本地实例索引；若文件不存在则返回空索引。
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        let index = toml::from_str(&raw)?;
        Ok(index)
    }

    /// 原子保存实例索引至指定 TOML 文件。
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

    /// 插入或按 `id` 更新实例记录。
    pub fn upsert(&mut self, record: InstanceRecord) {
        if let Some(existing) = self.instances.iter_mut().find(|i| i.id == record.id) {
            *existing = record;
        } else {
            self.instances.push(record);
        }
    }

    /// 按 `id` 删除实例记录，返回是否实际删除。
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.instances.len();
        self.instances.retain(|i| i.id != id);
        self.instances.len() < before
    }

    /// 记录一次游戏运行会话（更新上次游玩时间戳并累加游玩时长）。
    pub fn record_play_session(&mut self, id: &str, elapsed_secs: u64) {
        if let Some(inst) = self.instances.iter_mut().find(|i| i.id == id) {
            inst.last_played_at = Some(unix_now_secs());
            inst.play_time_secs = inst.play_time_secs.saturating_add(elapsed_secs);
        }
    }
}

/// 获取当前系统 Unix 时间戳（秒）。
pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_index_crud_and_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hatchy-inst-test-{}", std::process::id()));
        let path = dir.join("instances.toml");

        let mut index = InstanceIndex::default();
        index.upsert(InstanceRecord::new_vanilla(
            "inst-1",
            "纯净原版 1.21.4",
            "1.21.4",
            None,
        ));
        index.record_play_session("inst-1", 3600);
        index.save(&path).expect("保存 instances.toml 失败");

        let mut loaded = InstanceIndex::load_or_default(&path).expect("读取 instances.toml 失败");
        assert_eq!(loaded.instances.len(), 1);
        assert_eq!(loaded.instances[0].play_time_secs, 3600);
        assert!(loaded.instances[0].last_played_at.is_some());

        assert!(loaded.remove("inst-1"));
        assert!(loaded.instances.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
