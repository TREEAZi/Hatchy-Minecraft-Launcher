//! 统一临时文件原子落盘、Windows 文件锁退避重命名与安装目录事务守卫。

use std::path::{Path, PathBuf};
use std::time::Duration;

use tracing::info;

use crate::error::{CoreError, Result};
use crate::instance::detach_all_junctions_in_dir;

/// 计算目标下载文件对应的临时 `.hatchy.part` 路径。
pub fn part_file_path(dest: &Path) -> PathBuf {
    let mut tmp_name = dest
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    tmp_name.push(".hatchy.part");
    dest.with_file_name(tmp_name)
}

/// 临时 `.hatchy.part` 文件 RAII 自动清理守卫。
///
/// 在下载逻辑中先于文件句柄声明，确保即使协程被 `JoinSet::abort_all()` 或 `tokio::select!`
/// 强行中断，也会按 Rust 逆序 Drop 规则**先关闭文件句柄，再删除磁盘上的临时文件**。
pub struct PartFileGuard {
    path: PathBuf,
    active: bool,
}

impl PartFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    pub fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 将临时文件原子重命名为目标路径（针对 Windows 杀毒软件扫描或瞬时句柄占用内置短退避重试）。
///
/// 若所有重试均失败，会自动清理 `src` 临时文件避免磁盘残留。
pub async fn atomic_rename_with_retry(src: &Path, dest: &Path) -> Result<()> {
    const RETRY_DELAYS_MS: &[u64] = &[20, 60, 150];

    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..=RETRY_DELAYS_MS.len() {
        match tokio::fs::rename(src, dest).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                // Windows 下覆盖已存在目标时 `rename` 可能返回权限/已存在错误，先尝试移除旧目标再重命名
                if dest.exists() {
                    let _ = tokio::fs::remove_file(dest).await;
                    if tokio::fs::rename(src, dest).await.is_ok() {
                        return Ok(());
                    }
                }
                last_err = Some(err);
                if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt) {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }

    let _ = tokio::fs::remove_file(src).await;
    Err(CoreError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::other("原子重命名临时文件失败")
    })))
}

/// 原子写入内存字节到磁盘文件（写入带随机后缀的 `.tmp` 临时文件后带重试原子 `rename`，杜绝半截损坏文件）。
pub async fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }

    let mut rand_buf = [0u8; 4];
    let _ = getrandom::fill(&mut rand_buf);
    let suffix = crate::download::checksum::hex_lower(&rand_buf);
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("hatchy");
    let tmp = dest.with_file_name(format!("{file_name}.{suffix}.tmp"));

    if let Err(err) = tokio::fs::write(&tmp, bytes).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(CoreError::Io(err));
    }

    atomic_rename_with_retry(&tmp, dest).await
}

/// 安装目录事务守卫：保护版本/实例目录的新建安装过程。
///
/// - 在创建目标目录之前通过 [`InstallDirGuard::begin`] 记录该目录原本是否已存在；
/// - 只有当安装流程完整成功并调用 [`InstallDirGuard::commit`] 后才解除回滚；
/// - 一旦发生取消、下载失败、校验失败、处理器异常或提前返回（未 `commit`），
///   自动安全清理本次**新建**的目标目录及关联新建父目录（先解链目录内 Junction 防止误删共享资源），
///   而对**原本已存在**的目录（如启动前完整性校验或补全修复）绝不误删。
pub struct InstallDirGuard {
    primary_dir: PathBuf,
    existed_before: bool,
    extra_created_dirs: Vec<PathBuf>,
    committed: bool,
}

impl InstallDirGuard {
    /// 开始监控目标安装目录（必须在创建该目录之前调用）。
    pub fn begin(primary_dir: PathBuf) -> Self {
        let existed_before = primary_dir.exists();
        Self {
            primary_dir,
            existed_before,
            extra_created_dirs: Vec::new(),
            committed: false,
        }
    }

    /// 查询该主目录在安装开始前是否已存在。
    pub fn existed_before(&self) -> bool {
        self.existed_before
    }

    /// 登记本次安装顺带新建的其他临时/父版本目录（失败或取消时一并清理）。
    pub fn track_created_dir(&mut self, dir: PathBuf) {
        if !self.extra_created_dirs.iter().any(|d| d == &dir) {
            self.extra_created_dirs.push(dir);
        }
    }

    /// 批量登记本次安装顺带新建的目录。
    pub fn track_created_dirs(&mut self, dirs: impl IntoIterator<Item = PathBuf>) {
        for dir in dirs {
            self.track_created_dir(dir);
        }
    }

    /// 标记安装成功提交，解除自动回滚。
    pub fn commit(&mut self) {
        self.committed = true;
    }

    /// 异步执行未提交目录的安全回滚清理（优先在 async 流程结束前显式调用，避免在 Drop 中同步删除大目录）。
    pub async fn rollback_if_uncommitted(mut self, reason: &str) {
        if self.committed {
            return;
        }
        self.committed = true;
        if !self.existed_before && self.primary_dir.exists() {
            info!(
                dir = %self.primary_dir.display(),
                reason,
                "版本安装未完成，自动清理本次新建的版本文件夹"
            );
            let _ = detach_all_junctions_in_dir(&self.primary_dir);
            let _ = tokio::fs::remove_dir_all(&self.primary_dir).await;
        }
        for extra in self.extra_created_dirs.drain(..) {
            if extra.exists() {
                info!(
                    dir = %extra.display(),
                    reason,
                    "版本安装未完成，自动清理本次新建的关联父版本目录"
                );
                let _ = detach_all_junctions_in_dir(&extra);
                let _ = tokio::fs::remove_dir_all(&extra).await;
            }
        }
    }
}

impl Drop for InstallDirGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if !self.existed_before && self.primary_dir.exists() {
            let _ = detach_all_junctions_in_dir(&self.primary_dir);
            let _ = std::fs::remove_dir_all(&self.primary_dir);
        }
        for extra in &self.extra_created_dirs {
            if extra.exists() {
                let _ = detach_all_junctions_in_dir(extra);
                let _ = std::fs::remove_dir_all(extra);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_file_guard_cleans_temp_file_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("client.jar");
        let part = part_file_path(&dest);
        {
            let _guard = PartFileGuard::new(part.clone());
            std::fs::write(&part, b"partial").unwrap();
            assert!(part.is_file());
        }
        assert!(
            !part.exists(),
            "退出作用域后临时 .hatchy.part 文件应已自动清理"
        );
    }

    #[tokio::test]
    async fn write_file_atomic_overwrites_safely_without_leftover_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("data.json");

        write_file_atomic(&target, b"v1").await.unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"v1");

        write_file_atomic(&target, b"v2-updated").await.unwrap();
        assert_eq!(tokio::fs::read(&target).await.unwrap(), b"v2-updated");

        let leftover = std::fs::read_dir(target.parent().unwrap())
            .unwrap()
            .filter_map(std::result::Result::ok)
            .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("tmp"));
        assert!(!leftover, "原子写入后不应残留 .tmp 文件");
    }

    #[tokio::test]
    async fn install_dir_guard_rolls_back_only_new_dirs_unless_committed() {
        let root = tempfile::tempdir().unwrap();

        // 1. 新建目录未 commit -> 回滚删除
        let fresh_dir = root.path().join("versions").join("Fresh-1.21.4");
        let parent_dir = root.path().join("versions").join("1.21.4");
        {
            let mut guard = InstallDirGuard::begin(fresh_dir.clone());
            tokio::fs::create_dir_all(&fresh_dir).await.unwrap();
            tokio::fs::write(fresh_dir.join("Fresh-1.21.4.json"), b"{}")
                .await
                .unwrap();
            tokio::fs::create_dir_all(&parent_dir).await.unwrap();
            guard.track_created_dir(parent_dir.clone());
            guard.rollback_if_uncommitted("下载失败").await;
        }
        assert!(!fresh_dir.exists(), "未提交的新建版本目录应被回滚删除");
        assert!(!parent_dir.exists(), "未提交的新建关联父目录应被回滚删除");

        // 2. 新建目录已 commit -> 保留
        let committed_dir = root.path().join("versions").join("Ok-1.21.4");
        {
            let mut guard = InstallDirGuard::begin(committed_dir.clone());
            tokio::fs::create_dir_all(&committed_dir).await.unwrap();
            guard.commit();
            guard.rollback_if_uncommitted("不应触发").await;
        }
        assert!(committed_dir.is_dir(), "已提交的新建目录应保留");

        // 3. 原本已存在的目录未 commit -> 绝不误删
        let existing_dir = root.path().join("versions").join("Existing-1.21.4");
        tokio::fs::create_dir_all(&existing_dir).await.unwrap();
        tokio::fs::write(existing_dir.join("Existing-1.21.4.json"), b"{}")
            .await
            .unwrap();
        {
            let guard = InstallDirGuard::begin(existing_dir.clone());
            guard.rollback_if_uncommitted("补全校验失败").await;
        }
        assert!(
            existing_dir.join("Existing-1.21.4.json").is_file(),
            "原本已存在的目录回滚时不得误删"
        );
    }
}
