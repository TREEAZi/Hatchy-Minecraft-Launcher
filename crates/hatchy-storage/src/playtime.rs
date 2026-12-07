//! 基于 SQLite 的游戏时间会话记录、60 秒防丢心跳与热力图统计聚合仓库。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};

use crate::Result;
use crate::db::open_hatchy_db;

/// 热力图默认展示的周数（26 周 ≈ 半年，横向 26 列 × 纵向周一至周日 7 行）。
pub const HEATMAP_WEEKS: usize = 26;

/// 游戏时间统计页的时间窗口筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaytimeRange {
    Last7Days,
    #[default]
    Last30Days,
    AllTime,
}

impl PlaytimeRange {
    /// 返回用于 SQL 过滤的相对天数（`None` 表示不限时间）。
    pub const fn days(self) -> Option<i64> {
        match self {
            Self::Last7Days => Some(7),
            Self::Last30Days => Some(30),
            Self::AllTime => None,
        }
    }

    pub const fn display_zh(self) -> &'static str {
        match self {
            Self::Last7Days => "近 7 天",
            Self::Last30Days => "近 30 天",
            Self::AllTime => "全部时间",
        }
    }
}

/// 单次游玩会话明细记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaytimeSessionRecord {
    pub id: i64,
    pub game_dir: PathBuf,
    pub version_name: String,
    pub mc_version: String,
    pub loader_label: String,
    pub account_name: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub duration_secs: u64,
    pub exit_code: Option<i32>,
    pub in_progress: bool,
    pub local_date: String,
}

impl PlaytimeSessionRecord {
    /// 是否属于 `< 5 秒` 且非 0 退出码的典型启动闪退异常会话。
    pub const fn is_short_crash(&self) -> bool {
        !self.in_progress
            && self.duration_secs < 5
            && matches!(self.exit_code, Some(code) if code != 0)
    }
}

/// 按游戏实例聚合的游玩时长汇总条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionPlaytimeSummary {
    pub game_dir: PathBuf,
    pub version_name: String,
    pub mc_version: String,
    pub loader_label: String,
    pub total_secs: u64,
    pub launch_count: u64,
    pub longest_session_secs: u64,
    pub last_played_at: i64,
}

/// 日历热力图中的单个日期格子。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeatmapDayCell {
    /// 本地日期 `YYYY-MM-DD`
    pub date: String,
    /// 月份（1..=12）
    pub month: u32,
    /// 日（1..=31）
    pub day: u32,
    /// 星期索引（0 = 周一 .. 6 = 周日）
    pub weekday_mon0: u8,
    /// 当日有效累计游玩时长（秒）
    pub duration_secs: u64,
    /// 当日有效启动次数
    pub session_count: u32,
    /// 热力强度等级（0 = 无游玩，1..=4 由浅到深）
    pub level: u8,
    /// 是否属于本周内尚未到来的未来日期（置灰占位）
    pub is_future: bool,
}

/// 游戏时间统计页完整仪表板快照。
#[derive(Debug, Clone, Default)]
pub struct PlaytimeDashboardSnapshot {
    pub range: PlaytimeRange,
    pub total_secs: u64,
    pub active_days: usize,
    pub launch_count: u64,
    pub avg_session_secs: u64,
    pub longest_session_secs: u64,
    pub top_version_name: Option<String>,
    pub top_version_secs: u64,
    /// 26 周 × 7 天（周一到周日）的热力图矩阵，列按时间从左到右排列
    pub heatmap_weeks: Vec<[HeatmapDayCell; 7]>,
    /// 热力图周期内总游玩秒数与最高单日秒数
    pub heatmap_total_secs: u64,
    pub heatmap_max_day_secs: u64,
    /// 按实例聚合排行（按累计时长倒序）
    pub version_rankings: Vec<VersionPlaytimeSummary>,
    /// 近期启动会话明细（按开始时间倒序，最多 60 条）
    pub recent_sessions: Vec<PlaytimeSessionRecord>,
}

/// 开始一次新游玩会话所需的上下文参数。
#[derive(Debug, Clone)]
pub struct NewPlaytimeSession<'a> {
    pub game_dir: &'a Path,
    pub version_name: &'a str,
    pub mc_version: &'a str,
    pub loader_label: &'a str,
    pub account_uuid: &'a str,
    pub account_name: &'a str,
    pub started_at: i64,
}

/// SQLite 游戏时间仓库（每次操作短连接打开，安全支持多处按需读写）。
#[derive(Debug, Clone)]
pub struct PlaytimeRepository {
    db_path: PathBuf,
}

impl PlaytimeRepository {
    pub fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    fn connect(&self) -> Result<Connection> {
        open_hatchy_db(&self.db_path)
    }

    /// 启动器启动时调用：将上次因断电或强杀遗留的 `in_progress = 1` 会话安全封口。
    pub fn reconcile_unfinished_sessions(&self) -> Result<usize> {
        let conn = self.connect()?;
        let affected = conn.execute(
            "UPDATE playtime_sessions
             SET in_progress = 0
             WHERE in_progress = 1",
            [],
        )?;
        Ok(affected)
    }

    /// 游戏启动成功时写入一条进行中的会话记录并返回自增 `id`。
    pub fn begin_session(&self, info: &NewPlaytimeSession<'_>) -> Result<i64> {
        let conn = self.connect()?;
        let local_date: String = conn.query_row(
            "SELECT date(?1, 'unixepoch', 'localtime')",
            params![info.started_at],
            |row| row.get(0),
        )?;
        conn.execute(
            "INSERT INTO playtime_sessions
                (game_dir, version_name, mc_version, loader_label, account_uuid, account_name,
                 started_at, ended_at, duration_secs, exit_code, in_progress, local_date)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 0, NULL, 1, ?8)",
            params![
                info.game_dir.to_string_lossy().as_ref(),
                info.version_name,
                info.mc_version,
                info.loader_label,
                info.account_uuid,
                info.account_name,
                info.started_at,
                local_date,
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// 游戏运行期间每 60 秒增量落盘一次已玩秒数（防断电/强杀丢失数据）。
    pub fn checkpoint_session(
        &self,
        session_id: i64,
        now_secs: i64,
        elapsed_secs: u64,
    ) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE playtime_sessions
             SET ended_at = ?1, duration_secs = ?2
             WHERE id = ?3 AND in_progress = 1",
            params![now_secs, elapsed_secs as i64, session_id],
        )?;
        Ok(())
    }

    /// 游戏进程退出时结算最终精准游玩时长并封口。
    pub fn finish_session(
        &self,
        session_id: i64,
        ended_at: i64,
        elapsed_secs: u64,
        exit_code: Option<i32>,
    ) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE playtime_sessions
             SET ended_at = ?1, duration_secs = ?2, exit_code = ?3, in_progress = 0
             WHERE id = ?4",
            params![ended_at, elapsed_secs as i64, exit_code, session_id],
        )?;
        Ok(())
    }

    /// 删除单条游玩会话记录。
    pub fn delete_session(&self, session_id: i64) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "DELETE FROM playtime_sessions WHERE id = ?1",
            params![session_id],
        )?;
        Ok(())
    }

    /// 清空全部游玩时间统计记录。
    pub fn clear_all(&self) -> Result<()> {
        let conn = self.connect()?;
        conn.execute("DELETE FROM playtime_sessions", [])?;
        Ok(())
    }

    /// 查询「游戏时间」独立页完整统计快照（SQL 聚合 KPI、26 周日历热力图、实例排行与近期会话）。
    pub fn query_dashboard(&self, range: PlaytimeRange) -> Result<PlaytimeDashboardSnapshot> {
        let conn = self.connect()?;

        // 有效统计过滤：排除 < 5 秒且非 0 退出码的闪退启动
        let valid_clause =
            "(in_progress = 1 OR duration_secs >= 5 OR exit_code IS NULL OR exit_code = 0)";

        // 计算筛选起始本地日期
        let since_date: Option<String> = match range.days() {
            Some(days) => {
                let offset = format!("-{} days", days - 1);
                let d: String = conn.query_row(
                    "SELECT date('now', 'localtime', ?1)",
                    params![offset],
                    |r| r.get(0),
                )?;
                Some(d)
            }
            None => None,
        };

        // 1. 聚合 KPI（总时长、有效启动次数、活跃天数、最长单次）
        let (total_secs, launch_count, active_days, longest_session_secs): (u64, u64, usize, u64) =
            if let Some(since) = &since_date {
                let sql = format!(
                    "SELECT COALESCE(SUM(duration_secs), 0),
                            COUNT(*),
                            COUNT(DISTINCT local_date),
                            COALESCE(MAX(duration_secs), 0)
                     FROM playtime_sessions
                     WHERE {valid_clause} AND local_date >= ?1"
                );
                conn.query_row(&sql, params![since], |r| {
                    Ok((
                        r.get::<_, i64>(0)?.max(0) as u64,
                        r.get::<_, i64>(1)?.max(0) as u64,
                        r.get::<_, i64>(2)?.max(0) as usize,
                        r.get::<_, i64>(3)?.max(0) as u64,
                    ))
                })?
            } else {
                let sql = format!(
                    "SELECT COALESCE(SUM(duration_secs), 0),
                            COUNT(*),
                            COUNT(DISTINCT local_date),
                            COALESCE(MAX(duration_secs), 0)
                     FROM playtime_sessions
                     WHERE {valid_clause}"
                );
                conn.query_row(&sql, [], |r| {
                    Ok((
                        r.get::<_, i64>(0)?.max(0) as u64,
                        r.get::<_, i64>(1)?.max(0) as u64,
                        r.get::<_, i64>(2)?.max(0) as usize,
                        r.get::<_, i64>(3)?.max(0) as u64,
                    ))
                })?
            };
        let avg_session_secs = total_secs.checked_div(launch_count).unwrap_or(0);

        // 2. 按实例聚合排行
        let mut version_rankings = Vec::new();
        {
            let sql = if since_date.is_some() {
                format!(
                    "SELECT game_dir,
                            version_name,
                            MAX(mc_version),
                            MAX(loader_label),
                            COALESCE(SUM(duration_secs), 0) AS total_s,
                            COUNT(*),
                            COALESCE(MAX(duration_secs), 0),
                            MAX(ended_at)
                     FROM playtime_sessions
                     WHERE {valid_clause} AND local_date >= ?1
                     GROUP BY game_dir, version_name
                     ORDER BY total_s DESC, MAX(ended_at) DESC"
                )
            } else {
                format!(
                    "SELECT game_dir,
                            version_name,
                            MAX(mc_version),
                            MAX(loader_label),
                            COALESCE(SUM(duration_secs), 0) AS total_s,
                            COUNT(*),
                            COALESCE(MAX(duration_secs), 0),
                            MAX(ended_at)
                     FROM playtime_sessions
                     WHERE {valid_clause}
                     GROUP BY game_dir, version_name
                     ORDER BY total_s DESC, MAX(ended_at) DESC"
                )
            };
            let mut stmt = conn.prepare(&sql)?;
            let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<VersionPlaytimeSummary> {
                Ok(VersionPlaytimeSummary {
                    game_dir: PathBuf::from(r.get::<_, String>(0)?),
                    version_name: r.get(1)?,
                    mc_version: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    loader_label: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    total_secs: r.get::<_, i64>(4)?.max(0) as u64,
                    launch_count: r.get::<_, i64>(5)?.max(0) as u64,
                    longest_session_secs: r.get::<_, i64>(6)?.max(0) as u64,
                    last_played_at: r.get::<_, i64>(7)?,
                })
            };
            if let Some(since) = &since_date {
                let rows = stmt.query_map(params![since], map_row)?;
                for item in rows {
                    version_rankings.push(item?);
                }
            } else {
                let rows = stmt.query_map([], map_row)?;
                for item in rows {
                    version_rankings.push(item?);
                }
            }
        }

        let (top_version_name, top_version_secs) = version_rankings
            .first()
            .map(|v| (Some(v.version_name.clone()), v.total_secs))
            .unwrap_or((None, 0));

        // 3. 构造最近 26 周（周一对齐）的日历热力图矩阵
        let (heatmap_weeks, heatmap_total_secs, heatmap_max_day_secs) =
            build_heatmap_matrix(&conn, valid_clause, HEATMAP_WEEKS)?;

        // 4. 近期游玩会话明细（保留全部会话，含闪退标记）
        let mut recent_sessions = Vec::new();
        {
            let sql = if since_date.is_some() {
                "SELECT id, game_dir, version_name, mc_version, loader_label, account_name,
                        started_at, ended_at, duration_secs, exit_code, in_progress, local_date
                 FROM playtime_sessions
                 WHERE local_date >= ?1
                 ORDER BY started_at DESC, id DESC
                 LIMIT 60"
            } else {
                "SELECT id, game_dir, version_name, mc_version, loader_label, account_name,
                        started_at, ended_at, duration_secs, exit_code, in_progress, local_date
                 FROM playtime_sessions
                 ORDER BY started_at DESC, id DESC
                 LIMIT 60"
            };
            let mut stmt = conn.prepare(sql)?;
            let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<PlaytimeSessionRecord> {
                Ok(PlaytimeSessionRecord {
                    id: r.get(0)?,
                    game_dir: PathBuf::from(r.get::<_, String>(1)?),
                    version_name: r.get(2)?,
                    mc_version: r.get(3)?,
                    loader_label: r.get(4)?,
                    account_name: r.get(5)?,
                    started_at: r.get(6)?,
                    ended_at: r.get(7)?,
                    duration_secs: r.get::<_, i64>(8)?.max(0) as u64,
                    exit_code: r.get(9)?,
                    in_progress: r.get::<_, i64>(10)? != 0,
                    local_date: r.get(11)?,
                })
            };
            if let Some(since) = &since_date {
                let rows = stmt.query_map(params![since], map_row)?;
                for item in rows {
                    recent_sessions.push(item?);
                }
            } else {
                let rows = stmt.query_map([], map_row)?;
                for item in rows {
                    recent_sessions.push(item?);
                }
            }
        }

        Ok(PlaytimeDashboardSnapshot {
            range,
            total_secs,
            active_days,
            launch_count,
            avg_session_secs,
            longest_session_secs,
            top_version_name,
            top_version_secs,
            heatmap_weeks,
            heatmap_total_secs,
            heatmap_max_day_secs,
            version_rankings,
            recent_sessions,
        })
    }
}

/// 利用 SQLite 本地日历函数构造连续 `weeks` 周（周一至周日）的热力图矩阵。
fn build_heatmap_matrix(
    conn: &Connection,
    valid_clause: &str,
    weeks: usize,
) -> Result<(Vec<[HeatmapDayCell; 7]>, u64, u64)> {
    // 取得今天本地日期与星期（SQLite %w: 0=周日, 1=周一 .. 6=周六）
    let (today_str, today_w_sun0): (String, i64) = conn.query_row(
        "SELECT date('now', 'localtime'), CAST(strftime('%w', 'now', 'localtime') AS INTEGER)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // 转换为周一为 0 .. 周日为 6
    let today_mon0 = (today_w_sun0 + 6) % 7;
    let total_days = (weeks as i64) * 7;
    // 最早一格（第 0 周周一）相对今天的偏移天数
    let start_offset_days = -(today_mon0 + ((weeks as i64) - 1) * 7);

    // 一次 SQL 查出该跨度内每天的有效总时长与启动次数
    let start_date_str: String = conn.query_row(
        "SELECT date('now', 'localtime', ?1)",
        params![format!("{start_offset_days} days")],
        |r| r.get(0),
    )?;
    let mut daily_map: HashMap<String, (u64, u32)> = HashMap::new();
    {
        let sql = format!(
            "SELECT local_date, COALESCE(SUM(duration_secs), 0), COUNT(*)
             FROM playtime_sessions
             WHERE {valid_clause} AND local_date >= ?1
             GROUP BY local_date"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![start_date_str], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?.max(0) as u64,
                r.get::<_, i64>(2)?.max(0) as u32,
            ))
        })?;
        for row in rows {
            let (d, secs, cnt) = row?;
            daily_map.insert(d, (secs, cnt));
        }
    }

    // 通过 SQLite 递归 CTE 一次生成全部日期（自动处理闰年、大小月）
    let mut raw_days: Vec<(String, u32, u32, u8, bool)> = Vec::with_capacity(total_days as usize);
    {
        let mut stmt = conn.prepare(
            "WITH RECURSIVE seq(n) AS (
                 SELECT 0
                 UNION ALL
                 SELECT n + 1 FROM seq WHERE n + 1 < ?1
             )
             SELECT date(?2, '+' || n || ' days') AS d,
                    CAST(strftime('%m', date(?2, '+' || n || ' days')) AS INTEGER),
                    CAST(strftime('%d', date(?2, '+' || n || ' days')) AS INTEGER),
                    (n % 7)
             FROM seq",
        )?;
        let rows = stmt.query_map(params![total_days, start_date_str], |r| {
            let date: String = r.get(0)?;
            let month: u32 = r.get::<_, i64>(1)? as u32;
            let day: u32 = r.get::<_, i64>(2)? as u32;
            let wd: u8 = r.get::<_, i64>(3)? as u8;
            let is_future = date > today_str;
            Ok((date, month, day, wd, is_future))
        })?;
        for r in rows {
            raw_days.push(r?);
        }
    }

    let mut total_secs = 0u64;
    let mut max_day_secs = 0u64;
    for (date, _, _, _, is_future) in &raw_days {
        if !is_future && let Some(&(secs, _)) = daily_map.get(date) {
            total_secs = total_secs.saturating_add(secs);
            max_day_secs = max_day_secs.max(secs);
        }
    }

    // 基准缩放：即使总时长较少也能有清晰阶梯感（最低参考上限按 2 小时，超过则自适应）
    let scale_ref = max_day_secs.max(3600) as f64;
    let mut cells: Vec<HeatmapDayCell> = Vec::with_capacity(raw_days.len());
    for (date, month, day, weekday_mon0, is_future) in raw_days {
        let (duration_secs, session_count) = if is_future {
            (0, 0)
        } else {
            daily_map.get(&date).copied().unwrap_or((0, 0))
        };
        let level = if is_future || duration_secs == 0 {
            0
        } else {
            let ratio = (duration_secs as f64) / scale_ref;
            if ratio >= 0.75 {
                4
            } else if ratio >= 0.45 {
                3
            } else if ratio >= 0.18 {
                2
            } else {
                1
            }
        };
        cells.push(HeatmapDayCell {
            date,
            month,
            day,
            weekday_mon0,
            duration_secs,
            session_count,
            level,
            is_future,
        });
    }

    let mut weeks_vec: Vec<[HeatmapDayCell; 7]> = Vec::with_capacity(weeks);
    let mut iter = cells.into_iter();
    for _ in 0..weeks {
        let mut week: Vec<HeatmapDayCell> = Vec::with_capacity(7);
        for _ in 0..7 {
            if let Some(c) = iter.next() {
                week.push(c);
            }
        }
        if let Ok(arr) = <[HeatmapDayCell; 7]>::try_from(week) {
            weeks_vec.push(arr);
        }
    }

    Ok((weeks_vec, total_secs, max_day_secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unix_now_secs;

    #[test]
    fn playtime_sqlite_lifecycle_crash_filter_and_heatmap_work() {
        let dir = std::env::temp_dir().join(format!(
            "hatchy-playtime-test-{}-{}",
            std::process::id(),
            unix_now_secs()
        ));
        let db_path = dir.join("hatchy.db");
        let repo = PlaytimeRepository::new(db_path);
        let now = unix_now_secs();

        // 1. 正常游玩会话 + 60s checkpoint + 正常退出
        let s1 = repo
            .begin_session(&NewPlaytimeSession {
                game_dir: Path::new("E:/MC/.minecraft"),
                version_name: "1.21.4-Fabric",
                mc_version: "1.21.4",
                loader_label: "Fabric",
                account_uuid: "uuid-1",
                account_name: "Steve",
                started_at: now - 3600,
            })
            .expect("begin_session 失败");
        repo.checkpoint_session(s1, now - 1800, 1800)
            .expect("checkpoint 失败");
        repo.finish_session(s1, now, 3600, Some(0))
            .expect("finish 失败");

        // 2. < 5 秒崩溃闪退会话（保留在历史，但不计入总时长）
        let s2 = repo
            .begin_session(&NewPlaytimeSession {
                game_dir: Path::new("E:/MC/.minecraft"),
                version_name: "1.21.4-Fabric",
                mc_version: "1.21.4",
                loader_label: "Fabric",
                account_uuid: "uuid-1",
                account_name: "Steve",
                started_at: now - 10,
            })
            .expect("begin_session 失败");
        repo.finish_session(s2, now - 8, 2, Some(1))
            .expect("finish 失败");

        // 3. 异常断电未闭合会话 + 启动回收
        let s3 = repo
            .begin_session(&NewPlaytimeSession {
                game_dir: Path::new("E:/MC/.minecraft"),
                version_name: "1.20.1-Forge",
                mc_version: "1.20.1",
                loader_label: "Forge",
                account_uuid: "uuid-1",
                account_name: "Steve",
                started_at: now - 600,
            })
            .expect("begin_session 失败");
        repo.checkpoint_session(s3, now - 300, 300)
            .expect("checkpoint 失败");
        assert_eq!(repo.reconcile_unfinished_sessions().unwrap(), 1);

        let snap = repo
            .query_dashboard(PlaytimeRange::AllTime)
            .expect("查询统计快照失败");
        assert_eq!(snap.total_secs, 3900);
        assert_eq!(snap.launch_count, 2);
        assert_eq!(snap.version_rankings.len(), 2);
        assert_eq!(snap.version_rankings[0].version_name, "1.21.4-Fabric");
        assert_eq!(snap.recent_sessions.len(), 3);
        assert!(snap.recent_sessions.iter().any(|r| r.is_short_crash()));
        assert_eq!(snap.heatmap_weeks.len(), HEATMAP_WEEKS);
        assert!(snap.heatmap_total_secs >= 3900);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
