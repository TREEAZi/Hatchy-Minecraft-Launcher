//! Hatchy SQLite 数据库连接与表结构初始化（`.hatchy/hatchy.db`）。
//!
//! 采用 WAL 日志模式 + 索引查询，专用于结构化数据统计持久化（皮肤文件统一存放在 `.hatchy/skins/` 文件夹中）：
//! - `playtime_sessions`：每次 Minecraft 启动会话的精确游玩时长与日期归档。

use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;

use crate::Result;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS playtime_sessions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    game_dir      TEXT    NOT NULL,
    version_name  TEXT    NOT NULL,
    mc_version    TEXT    NOT NULL DEFAULT '',
    loader_label  TEXT    NOT NULL DEFAULT '',
    account_uuid  TEXT    NOT NULL DEFAULT '',
    account_name  TEXT    NOT NULL DEFAULT '',
    started_at    INTEGER NOT NULL,
    ended_at      INTEGER NOT NULL,
    duration_secs INTEGER NOT NULL DEFAULT 0,
    exit_code     INTEGER,
    in_progress   INTEGER NOT NULL DEFAULT 1,
    local_date    TEXT    NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_playtime_started_at
    ON playtime_sessions(started_at DESC);

CREATE INDEX IF NOT EXISTS idx_playtime_version
    ON playtime_sessions(game_dir, version_name);

CREATE INDEX IF NOT EXISTS idx_playtime_local_date
    ON playtime_sessions(local_date);

-- 皮肤改由 `.hatchy/skins/` 文件夹直接管理，若旧库存在遗留皮肤表则自动清理
DROP TABLE IF EXISTS saved_skins;
"#;

/// 打开（或初始化）Hatchy SQLite 数据库连接，启用 WAL 模式并确保核心表与索引存在。
pub fn open_hatchy_db(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(db_path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;",
    )?;
    conn.execute_batch(SCHEMA_SQL)?;
    Ok(conn)
}
