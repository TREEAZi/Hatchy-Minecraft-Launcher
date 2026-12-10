//! 桌面端自举自动更新器（方案 2：`--apply-update` 无头模式与阶段 3 异步清理）。
//!
//! 严格零 `unsafe` 实现：
//! - 阶段 1（旧进程）：[`spawn_self_updater`] 校验目标目录写权限后，以无黑框模式拉起暂存目录新版 `hatchy.exe`
//! - 阶段 2（临时进程无头）：[`run_headless_apply_update`] 跳过 GUI，通过 `sysinfo` 轮询等待旧 PID 退出，
//!   执行 `.bak` 备份与覆盖替换（失败自动回滚），随后继承原工作目录拉起新版正式进程
//! - 阶段 3（新版进程）：[`spawn_post_update_cleanup`] 后台延迟重试清理 `.bak`、暂存 `stage` 目录与旧更新包

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tracing::{error, info, warn};

use crate::error::{CoreError, Result};
use crate::logging::init_launcher_logging_in_dir;
use crate::updater::{
    apply_staged_files_with_rollback, verify_dir_writable, wait_for_process_exit,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 阶段 2 无头更新器参数集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyUpdateArgs {
    /// 需要等待彻底退出的旧启动器进程 PID
    pub wait_pid: u32,
    /// 原启动器所在安装目录
    pub target_dir: PathBuf,
    /// 原启动器可执行文件名（如 `hatchy.exe`）
    pub target_exe: String,
    /// 原启动器工作目录（用于定位 `.hatchy/` 与重启继承）
    pub work_dir: PathBuf,
    /// 更新前的旧版本号
    pub from_version: String,
    /// 可选显式暂存目录（缺省时取当前可执行文件所在目录）
    pub stage_dir: Option<PathBuf>,
}

/// 正常 GUI 启动时携带的更新后置通知、清理任务与外部打开文件路径。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NormalStartupNotice {
    /// 需要后台异步清理的暂存目录（`--cleanup-update <stage_dir>`）
    pub cleanup_dir: Option<PathBuf>,
    /// 需要后台异步清理的旧版备份文件（`--cleanup-bak <bak_path>`）
    pub cleanup_bak: Option<PathBuf>,
    /// 刚刚完成更新前的旧版本号（`--updated-from <old_ver>`）
    pub updated_from: Option<String>,
    /// 若更新替换失败并已自动回滚，携带简短失败说明（`--update-failed <reason>`）
    pub update_failed: Option<String>,
    /// 命令行直接传入的外部文件路径（例如将 `.mrpack` 整合包拖到 `hatchy.exe` 上打开）
    pub open_paths: Vec<PathBuf>,
}

/// 启动器进程入口路由动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupAction {
    /// 无头自举更新模式（跳过 GUI 初始化）
    ApplyUpdate(ApplyUpdateArgs),
    /// 正常桌面 GUI 模式
    Normal(NormalStartupNotice),
}

/// 解析当前进程的命令行启动参数。
pub fn parse_current_startup_action() -> StartupAction {
    parse_startup_args(std::env::args_os().skip(1))
}

/// 解析启动参数（不含 `argv[0]`），保持向后兼容（忽略未识别开关，收集位置参数为文件路径）。
pub fn parse_startup_args<I, S>(args: I) -> StartupAction
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let list: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let mut is_apply_mode = false;
    let mut wait_pid: Option<u32> = None;
    let mut target_dir: Option<PathBuf> = None;
    let mut target_exe: Option<String> = None;
    let mut work_dir: Option<PathBuf> = None;
    let mut from_version: Option<String> = None;
    let mut stage_dir: Option<PathBuf> = None;

    let mut notice = NormalStartupNotice::default();

    let mut i = 0usize;
    while i < list.len() {
        let flag = list[i].to_string_lossy();
        match flag.as_ref() {
            "--apply-update" => {
                is_apply_mode = true;
                i += 1;
            }
            "--wait-pid" => {
                if let Some(val) = list.get(i + 1) {
                    wait_pid = val.to_string_lossy().trim().parse::<u32>().ok();
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--target-dir" => {
                if let Some(val) = list.get(i + 1) {
                    target_dir = Some(PathBuf::from(val));
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--target-exe" => {
                if let Some(val) = list.get(i + 1) {
                    let s = val.to_string_lossy().trim().to_string();
                    if !s.is_empty() {
                        target_exe = Some(s);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--work-dir" => {
                if let Some(val) = list.get(i + 1) {
                    work_dir = Some(PathBuf::from(val));
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--from-version" => {
                if let Some(val) = list.get(i + 1) {
                    let s = val.to_string_lossy().trim().to_string();
                    if !s.is_empty() {
                        from_version = Some(s);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--stage-dir" => {
                if let Some(val) = list.get(i + 1) {
                    stage_dir = Some(PathBuf::from(val));
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--cleanup-update" => {
                if let Some(val) = list.get(i + 1) {
                    notice.cleanup_dir = Some(PathBuf::from(val));
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--cleanup-bak" => {
                if let Some(val) = list.get(i + 1) {
                    notice.cleanup_bak = Some(PathBuf::from(val));
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--updated-from" => {
                if let Some(val) = list.get(i + 1) {
                    let s = val.to_string_lossy().trim().to_string();
                    if !s.is_empty() {
                        notice.updated_from = Some(s);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--update-failed" => {
                if let Some(val) = list.get(i + 1) {
                    let s = val.to_string_lossy().trim().to_string();
                    if !s.is_empty() {
                        notice.update_failed = Some(s);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => {
                // 收集非开关形式的位置参数（如 Windows 将整合包文件拖到 exe 上传入的文件路径）
                if !flag.starts_with('-') && !flag.trim().is_empty() {
                    notice.open_paths.push(PathBuf::from(&list[i]));
                }
                i += 1;
            }
        }
    }

    if is_apply_mode && let (Some(target_dir), Some(target_exe)) = (target_dir, target_exe) {
        let resolved_work_dir = work_dir.unwrap_or_else(|| target_dir.clone());
        return StartupAction::ApplyUpdate(ApplyUpdateArgs {
            wait_pid: wait_pid.unwrap_or(0),
            target_dir,
            target_exe,
            work_dir: resolved_work_dir,
            from_version: from_version.unwrap_or_else(|| "0.0.0".to_string()),
            stage_dir,
        });
    }

    StartupAction::Normal(notice)
}

/// 阶段 1（旧进程）：预检目录写权限后，无黑框拉起暂存目录中的新版自举更新器进程。
pub fn spawn_self_updater(stage_dir: &Path, stage_exe: &Path, from_version: &str) -> Result<()> {
    if !stage_exe.is_file() {
        return Err(CoreError::Updater(
            "就绪的新版程序文件不存在，请重新下载更新包".into(),
        ));
    }

    let current_exe = std::env::current_exe()
        .map_err(|e| CoreError::Updater(format!("无法定位当前启动器可执行文件路径: {e}")))?;
    let target_dir = current_exe
        .parent()
        .ok_or_else(|| CoreError::Updater("无法解析当前启动器所在目录".into()))?
        .to_path_buf();
    let target_exe = current_exe
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CoreError::Updater("无法解析当前启动器文件名".into()))?
        .to_string();
    let work_dir = std::env::current_dir().unwrap_or_else(|_| target_dir.clone());

    // 预检目标目录普通写权限，避免 Program Files 等只读目录白重启
    verify_dir_writable(&target_dir)
        .map_err(|e| CoreError::Updater(format!("目标安装目录无写入权限，请手动下载替换: {e}")))?;

    let pid = std::process::id();
    let mut cmd = Command::new(stage_exe);
    // 关键：子进程工作目录继承原 work_dir，绝不把 stage_dir 设为 cwd，避免退出后清理 stage 目录被锁
    cmd.current_dir(&work_dir)
        .arg("--apply-update")
        .arg("--wait-pid")
        .arg(pid.to_string())
        .arg("--target-dir")
        .arg(&target_dir)
        .arg("--target-exe")
        .arg(&target_exe)
        .arg("--work-dir")
        .arg(&work_dir)
        .arg("--from-version")
        .arg(from_version)
        .arg("--stage-dir")
        .arg(stage_dir);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    cmd.spawn()
        .map_err(|e| CoreError::Updater(format!("启动自举更新进程失败: {e}")))?;
    info!(
        stage_exe = %stage_exe.display(),
        target_dir = %target_dir.display(),
        target_exe = %target_exe,
        work_dir = %work_dir.display(),
        pid,
        "已成功拉起无头自举更新进程，旧进程即将退出"
    );
    Ok(())
}

/// 阶段 2（临时进程无头模式）：等待旧进程退出、原子备份替换（失败回滚）并重启正式版。
pub fn run_headless_apply_update(args: ApplyUpdateArgs) -> i32 {
    // 复用原工作目录下的 `.hatchy/logs/` 落盘，绝不往 stage 目录写日志
    let logs_dir = args.work_dir.join(".hatchy").join("logs");
    let _ = init_launcher_logging_in_dir(logs_dir);

    let stage_dir = args.stage_dir.clone().unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
    });

    info!(
        wait_pid = args.wait_pid,
        stage_dir = %stage_dir.display(),
        target_dir = %args.target_dir.display(),
        target_exe = %args.target_exe,
        work_dir = %args.work_dir.display(),
        from_version = %args.from_version,
        "进入无头自举更新模式（--apply-update）"
    );

    let target_exe_path = args.target_dir.join(&args.target_exe);

    // 1. 等待旧进程完全退出，释放 exe 句柄、config.toml 与 SQLite 连接
    if !wait_for_process_exit(args.wait_pid, Duration::from_secs(15)) {
        let msg = "旧版本进程未能在 15 秒内退出，请手动关闭后重试更新";
        error!(wait_pid = args.wait_pid, "{msg}");
        relaunch_target_with_failure(&target_exe_path, &args.work_dir, msg);
        return 1;
    }

    // 额外短暂停顿 150ms，等待操作系统回收已退出进程的内核文件映射句柄
    std::thread::sleep(Duration::from_millis(150));

    // 2. 执行 .bak 原子备份与新版文件覆盖（失败自动还原 .bak）
    match apply_staged_files_with_rollback(&stage_dir, &args.target_dir, &args.target_exe) {
        Ok(outcome) => {
            info!(
                replaced_files = outcome.replaced_files,
                backup = ?outcome.backup_exe_path,
                "新版文件替换成功，正在拉起正式版 Hatchy..."
            );
            let mut cmd = Command::new(&target_exe_path);
            cmd.current_dir(&args.work_dir)
                .arg("--cleanup-update")
                .arg(&stage_dir)
                .arg("--updated-from")
                .arg(&args.from_version);
            if let Some(bak) = &outcome.backup_exe_path {
                cmd.arg("--cleanup-bak").arg(bak);
            }
            if let Err(err) = cmd.spawn() {
                error!(
                    target = %target_exe_path.display(),
                    error = %err,
                    "替换完成后拉起新版正式进程失败"
                );
                return 1;
            }
            0
        }
        Err(err) => {
            error!(error = %err, "更新文件替换失败，已尝试自动回滚至原版本");
            let reason = format!("自动更新替换失败，已保留原版本：{err}");
            relaunch_target_with_failure(&target_exe_path, &args.work_dir, &reason);
            1
        }
    }
}

fn relaunch_target_with_failure(target_exe: &Path, work_dir: &Path, reason: &str) {
    if !target_exe.is_file() {
        return;
    }
    let mut cmd = Command::new(target_exe);
    cmd.current_dir(work_dir).arg("--update-failed").arg(reason);
    if let Err(err) = cmd.spawn() {
        error!(error = %err, "更新失败后重新拉起原启动器失败");
    }
}

/// 阶段 3（新版正式进程）：后台异步延迟重试清理 `.bak`、暂存 `stage` 目录与旧更新压缩包。
pub fn spawn_post_update_cleanup(cleanup_dir: Option<PathBuf>, cleanup_bak: Option<PathBuf>) {
    if cleanup_dir.is_none() && cleanup_bak.is_none() {
        return;
    }

    // 即使未显式传 `--cleanup-bak`，也自动推导当前正式 exe 同级 `.bak` 进行清理
    let derived_bak = cleanup_bak.or_else(|| {
        std::env::current_exe().ok().and_then(|exe| {
            let name = exe.file_name()?.to_str()?;
            Some(exe.with_file_name(format!("{name}.bak")))
        })
    });

    let _ = std::thread::Builder::new()
        .name("hatchy-update-cleanup".to_string())
        .spawn(move || {
            // 先稍等片刻让临时更新进程彻底释放文件句柄
            std::thread::sleep(Duration::from_millis(350));

            // 1. 清理原版 .bak 文件（严格限定文件名以 `.bak` 结尾）
            if let Some(bak_path) = derived_bak
                && is_safe_bak_path(&bak_path)
            {
                retry_remove_file(&bak_path, 12, Duration::from_millis(300));
            }

            // 2. 清理暂存 stage 目录及同级 `.hatchy/updates/` 下的旧更新包
            if let Some(stage_dir) = cleanup_dir {
                if is_safe_stage_dir(&stage_dir) {
                    retry_remove_dir(&stage_dir, 12, Duration::from_millis(300));
                } else {
                    warn!(
                        dir = %stage_dir.display(),
                        "跳过不满足安全护栏的清理目录"
                    );
                }

                // 若该暂存目录位于 `updates/` 下，顺手清理历史 `.zip` / `.part` 安装包释放空间
                if let Some(updates_dir) = stage_dir.parent()
                    && updates_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.eq_ignore_ascii_case("updates"))
                {
                    cleanup_old_update_archives(updates_dir);
                }
            }
        });
}

fn is_safe_bak_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".bak"))
}

fn is_safe_stage_dir(path: &Path) -> bool {
    let name_ok = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().starts_with("stage-"));
    let parent_ok = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("updates"));
    name_ok && parent_ok
}

fn retry_remove_file(path: &Path, max_attempts: usize, interval: Duration) {
    for attempt in 0..max_attempts.max(1) {
        if !path.exists() {
            return;
        }
        match fs::remove_file(path) {
            Ok(()) => {
                info!(path = %path.display(), "更新后清理旧备份文件完成");
                return;
            }
            Err(err) => {
                if attempt + 1 >= max_attempts {
                    warn!(path = %path.display(), error = %err, "更新后清理备份文件重试耗尽");
                    return;
                }
                std::thread::sleep(interval);
            }
        }
    }
}

fn retry_remove_dir(path: &Path, max_attempts: usize, interval: Duration) {
    for attempt in 0..max_attempts.max(1) {
        if !path.exists() {
            return;
        }
        match fs::remove_dir_all(path) {
            Ok(()) => {
                info!(dir = %path.display(), "更新后清理暂存 stage 目录完成");
                return;
            }
            Err(err) => {
                if attempt + 1 >= max_attempts {
                    warn!(dir = %path.display(), error = %err, "更新后清理暂存目录重试耗尽");
                    return;
                }
                std::thread::sleep(interval);
            }
        }
    }
}

fn cleanup_old_update_archives(updates_dir: &Path) {
    let Ok(entries) = fs::read_dir(updates_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if path.is_file()
            && lower.starts_with("hatchy-")
            && (lower.ends_with(".zip") || lower.ends_with(".part"))
        {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_startup_args_recognizes_apply_update_protocol() {
        let action = parse_startup_args([
            "--apply-update",
            "--wait-pid",
            "12345",
            "--target-dir",
            r"E:\Games\Hatchy",
            "--target-exe",
            "hatchy.exe",
            "--work-dir",
            r"E:\Games\Hatchy",
            "--from-version",
            "0.1.0",
            "--unknown-future-flag",
            "ignored",
        ]);

        assert_eq!(
            action,
            StartupAction::ApplyUpdate(ApplyUpdateArgs {
                wait_pid: 12345,
                target_dir: PathBuf::from(r"E:\Games\Hatchy"),
                target_exe: "hatchy.exe".to_string(),
                work_dir: PathBuf::from(r"E:\Games\Hatchy"),
                from_version: "0.1.0".to_string(),
                stage_dir: None,
            })
        );
    }

    #[test]
    fn parse_startup_args_recognizes_post_update_cleanup_and_failure_notices() {
        let ok_action = parse_startup_args([
            "--cleanup-update",
            r"E:\Games\Hatchy\.hatchy\updates\stage-0.2.0",
            "--cleanup-bak",
            r"E:\Games\Hatchy\hatchy.exe.bak",
            "--updated-from",
            "0.1.0",
        ]);
        assert_eq!(
            ok_action,
            StartupAction::Normal(NormalStartupNotice {
                cleanup_dir: Some(PathBuf::from(
                    r"E:\Games\Hatchy\.hatchy\updates\stage-0.2.0"
                )),
                cleanup_bak: Some(PathBuf::from(r"E:\Games\Hatchy\hatchy.exe.bak")),
                updated_from: Some("0.1.0".to_string()),
                update_failed: None,
                open_paths: Vec::new(),
            })
        );

        let fail_action = parse_startup_args(["--update-failed", "目标目录无写入权限"]);
        assert_eq!(
            fail_action,
            StartupAction::Normal(NormalStartupNotice {
                cleanup_dir: None,
                cleanup_bak: None,
                updated_from: None,
                update_failed: Some("目标目录无写入权限".to_string()),
                open_paths: Vec::new(),
            })
        );

        let drop_action = parse_startup_args([r"D:\Downloads\Fabulously Optimized.mrpack"]);
        assert_eq!(
            drop_action,
            StartupAction::Normal(NormalStartupNotice {
                cleanup_dir: None,
                cleanup_bak: None,
                updated_from: None,
                update_failed: None,
                open_paths: vec![PathBuf::from(r"D:\Downloads\Fabulously Optimized.mrpack")],
            })
        );
    }

    #[test]
    fn cleanup_safety_guards_reject_arbitrary_paths() {
        assert!(is_safe_bak_path(Path::new(r"C:\Apps\hatchy.exe.bak")));
        assert!(!is_safe_bak_path(Path::new(r"C:\Apps\hatchy.exe")));

        assert!(is_safe_stage_dir(Path::new(
            r"E:\Hatchy\.hatchy\updates\stage-0.2.0"
        )));
        assert!(!is_safe_stage_dir(Path::new(r"E:\Hatchy\.hatchy")));
        assert!(!is_safe_stage_dir(Path::new(r"C:\Windows\System32")));
    }
}
