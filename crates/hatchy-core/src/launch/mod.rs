//! 游戏启动参数拼装、子进程管理与实时日志流模块。
//!
//! - 支持 1.13 前后的 `minecraftArguments` 与 `arguments.jvm` / `arguments.game`
//! - 完整替换 `${...}` 占位符与按系统分隔符构建 Classpath
//! - 通过 `tokio::process::Command` 异步拉起子进程并流式捕获 `stdout` / `stderr` 与退出码

pub mod diagnostics;

pub use diagnostics::{CrashDiagnosis, diagnose_crash};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::auth::Account;
use crate::core_version;
use crate::download::extract_natives_for_meta;
use crate::error::{CoreError, Result};
use crate::instance::{InstanceLayout, detect_version_capabilities};
use crate::java::{
    JavaInstallation, discover_java_installations, probe_java_executable, required_java_major,
    select_best_java,
};
use crate::meta::{RuleContext, VersionMeta, load_resolved_version_meta};

/// 启动游戏所需配置参数。
#[derive(Debug, Clone)]
pub struct LaunchOptions {
    /// Minecraft 共享数据根目录（包含 `versions/`、`libraries/`、`assets/`）
    pub mc_dir: PathBuf,
    /// 本次运行的游戏工作目录（存档 `saves/`、`mods/`、`options.txt` 所在目录）
    pub game_dir: PathBuf,
    /// 目标启动版本 ID（如 `1.21.4`）
    pub version_id: String,
    /// 玩家账号凭据
    pub account: Account,
    /// 手动指定的 Java 路径；为 `None` 时自动扫描并匹配本机最佳 Java
    pub java_path: Option<PathBuf>,
    /// 最大堆内存（MB，对应 `-Xmx`）
    pub max_memory_mb: u32,
    /// 最小堆内存（MB，对应 `-Xms`；默认自动计算）
    pub min_memory_mb: Option<u32>,
    /// 可选自定义窗口分辨率（宽, 高）
    pub window_size: Option<(u32, u32)>,
    /// 是否全屏启动（追加 `--fullscreen`）
    pub fullscreen: bool,
    /// 额外追加的 JVM 参数
    pub extra_jvm_args: Vec<String>,
}

/// 组装完成的启动命令方案（可直接检查、记录日志或拉起进程）。
#[derive(Debug, Clone)]
pub struct PreparedLaunch {
    /// 选中的 Java 详细信息
    pub java: JavaInstallation,
    /// 游戏运行工作目录
    pub working_dir: PathBuf,
    /// 完整命令行参数列表（JVM 参数 + 主类 + 游戏参数）
    pub args: Vec<String>,
    /// 合并后的完整版本元数据
    pub version_meta: VersionMeta,
}

/// 日志输出流来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameLogStream {
    Stdout,
    Stderr,
}

/// 游戏子进程生命周期与实时日志事件。
#[derive(Debug, Clone)]
pub enum GameEvent {
    /// 子进程已成功拉起
    Started { pid: u32 },
    /// 捕获到一行标准输出或错误日志
    Log { stream: GameLogStream, line: String },
    /// 子进程已退出
    Exited {
        exit_code: Option<i32>,
        /// 是否由用户通过启动器主动停止（关闭或强制终止），为 `true` 时不应误判为游戏崩溃
        user_stopped: bool,
    },
}

/// 游戏子进程控制指令。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GameControlCommand {
    /// 先请求进程关闭（如发送窗口关闭信号让游戏保存世界），超时再自动强制终止
    GracefulStop,
    /// 立即强制终止进程
    ForceKill,
}

/// 运行中游戏子进程的轻量控制句柄（支持关闭与强制终止）。
#[derive(Debug)]
pub struct GameHandle {
    /// 进程 PID
    pub pid: u32,
    ctrl_tx: mpsc::UnboundedSender<GameControlCommand>,
}

impl GameHandle {
    /// 请求游戏进程关闭（Windows 发送 `WM_CLOSE`，超时自动降级强杀）。
    pub fn stop(&self) {
        let _ = self.ctrl_tx.send(GameControlCommand::GracefulStop);
    }

    /// 立即强制终止游戏进程。
    pub fn force_kill(&self) {
        let _ = self.ctrl_tx.send(GameControlCommand::ForceKill);
    }

    /// 兼容旧接口：向监控协程发出强制终止游戏进程的信号。
    pub fn kill(&mut self) {
        self.force_kill();
    }
}

/// 组装完整的 Minecraft 启动命令（加载元数据、校验 Java、解压 Natives、拼装 Classpath 与参数）。
pub async fn prepare_launch(options: &LaunchOptions) -> Result<PreparedLaunch> {
    let meta = load_resolved_version_meta(&options.mc_dir, &options.version_id)?;

    // 1. 确定所需 Java 主版本并选择最佳匹配
    let required_major = required_java_major(
        &options.version_id,
        meta.java_version.as_ref().map(|j| j.major_version),
    );
    let java = resolve_java_for_launch(options.java_path.as_deref(), required_major).await?;

    // 2. 构建规则求值上下文
    let mut rule_ctx = RuleContext::current_host();
    if options.window_size.is_some() {
        rule_ctx = rule_ctx.with_feature("has_custom_resolution", true);
    }

    // 3. 按版本实际能力（原版/加载器/是否支持光影）按需创建隔离目录，绝不为原版硬建 mods 或 shaderpacks
    let ver_dir = options.mc_dir.join("versions").join(&options.version_id);
    let ver_json = ver_dir.join(format!("{}.json", options.version_id));
    let (supports_mods, supports_shaders) = detect_version_capabilities(&ver_dir, &ver_json);
    InstanceLayout::new(&options.game_dir)
        .ensure_directories_for(supports_mods, supports_shaders)?;
    let natives_dir = ver_dir.join("natives");
    extract_natives_for_meta(&options.mc_dir, &options.version_id, &meta, &rule_ctx).await?;

    // 4. 拼装 Classpath（Libraries + Client JAR）
    let classpath = build_classpath(&options.mc_dir, &meta, &rule_ctx)?;

    // 5. 构建占位符替换映射表
    let placeholders = build_placeholders(options, &meta, &natives_dir, &classpath);

    // 6. 拼装 JVM 参数
    let mut args = Vec::new();
    let max_mem = options.max_memory_mb.max(512);
    let min_mem = options
        .min_memory_mb
        .unwrap_or_else(|| max_mem.min(512))
        .min(max_mem);

    args.push(format!("-Xms{min_mem}M"));
    args.push(format!("-Xmx{max_mem}M"));
    args.push("-Dfile.encoding=UTF-8".to_string());
    args.extend(options.extra_jvm_args.iter().cloned());

    let jvm_template_args: Vec<String> = if let Some(arguments) = &meta.arguments
        && !arguments.jvm.is_empty()
    {
        arguments
            .jvm
            .iter()
            .flat_map(|entry| entry.evaluate(&rule_ctx))
            .collect()
    } else {
        // 1.13 之前版本未提供 `arguments.jvm`，使用标准默认 JVM 模板
        vec![
            "-Djava.library.path=${natives_directory}".to_string(),
            "-cp".to_string(),
            "${classpath}".to_string(),
        ]
    };

    for raw in jvm_template_args {
        let replaced = apply_placeholders(&raw, &placeholders);
        // 避免残留未解析的可选占位符参数干扰 JVM 启动
        if !contains_unresolved_placeholder(&replaced) {
            args.push(replaced);
        }
    }

    // 兜底检查：若模板中未包含 `-cp` / `-classpath`，补全 Classpath
    if !args.iter().any(|a| a == "-cp" || a == "-classpath") {
        args.push("-cp".to_string());
        args.push(classpath);
    }

    // 7. 主类入口
    let main_class = meta
        .main_class
        .clone()
        .ok_or_else(|| CoreError::Meta(format!("版本 `{}` 缺少 mainClass 字段", meta.id)))?;
    args.push(main_class);

    // 8. 拼装游戏参数（兼容新版 `arguments.game` 与 1.13 前 `minecraftArguments`）
    let game_template_args: Vec<String> = if let Some(arguments) = &meta.arguments
        && !arguments.game.is_empty()
    {
        arguments
            .game
            .iter()
            .flat_map(|entry| entry.evaluate(&rule_ctx))
            .collect()
    } else if let Some(legacy) = &meta.minecraft_arguments {
        legacy.split_whitespace().map(str::to_string).collect()
    } else {
        return Err(CoreError::Meta(format!(
            "版本 `{}` 既无 arguments.game 也无 minecraftArguments",
            meta.id
        )));
    };

    for raw in game_template_args {
        let replaced = apply_placeholders(&raw, &placeholders);
        if !contains_unresolved_placeholder(&replaced) {
            args.push(replaced);
        }
    }

    // 若模板未注入自定义宽高参数但用户设置了窗口尺寸，手动补全 `--width` 与 `--height`
    if let Some((w, h)) = options.window_size
        && !args.iter().any(|a| a == "--width")
    {
        args.push("--width".to_string());
        args.push(w.to_string());
        args.push("--height".to_string());
        args.push(h.to_string());
    }

    // 若用户启用了全屏启动，追加 `--fullscreen`
    if options.fullscreen && !args.iter().any(|a| a == "--fullscreen") {
        args.push("--fullscreen".to_string());
    }

    debug!(
        java = %java.path.display(),
        arg_count = args.len(),
        working_dir = %options.game_dir.display(),
        "Minecraft 启动参数拼装完成"
    );

    Ok(PreparedLaunch {
        java,
        working_dir: options.game_dir.clone(),
        args,
        version_meta: meta,
    })
}

/// 异步拉起 Minecraft 客户端子进程，返回控制句柄与实时事件流接收器。
pub fn spawn_game(
    prepared: &PreparedLaunch,
) -> Result<(GameHandle, mpsc::UnboundedReceiver<GameEvent>)> {
    let mut cmd = Command::new(&prepared.java.path);
    cmd.args(&prepared.args)
        .current_dir(&prepared.working_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    #[cfg(windows)]
    {
        // 游戏日志已通过管道捕获至启动器日志页，隐藏子进程附带的控制台黑框
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| CoreError::Launch(format!("拉起 Java 子进程失败: {e}")))?;

    let pid = child.id().unwrap_or(0);
    info!(
        pid,
        version = %prepared.version_meta.id,
        java = %prepared.java.display_label(),
        "Minecraft 客户端子进程已拉起"
    );

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let _ = event_tx.send(GameEvent::Started { pid });

    let stdout_task = child.stdout.take().map(|stdout| {
        let tx = event_tx.clone();
        tokio::spawn(async move {
            pump_stream_lines(stdout, GameLogStream::Stdout, tx).await;
        })
    });

    let stderr_task = child.stderr.take().map(|stderr| {
        let tx = event_tx.clone();
        tokio::spawn(async move {
            pump_stream_lines(stderr, GameLogStream::Stderr, tx).await;
        })
    });

    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<GameControlCommand>();

    tokio::spawn(async move {
        let mut user_stopped = false;
        let mut ctrl_open = true;

        let exit_code = loop {
            tokio::select! {
                status = child.wait() => {
                    break status.ok().and_then(|s| s.code());
                }
                maybe_cmd = ctrl_rx.recv(), if ctrl_open => {
                    match maybe_cmd {
                        Some(GameControlCommand::GracefulStop) => {
                            user_stopped = true;
                            info!(pid, "收到停止游戏请求，尝试关闭游戏窗口...");
                            let graceful_sent = request_graceful_process_close(pid).await;
                            if graceful_sent {
                                break wait_for_graceful_exit_or_kill(
                                    &mut child,
                                    pid,
                                    &mut ctrl_rx,
                                    Duration::from_secs(8),
                                )
                                .await;
                            } else {
                                debug!(pid, "进程暂无法响应关闭信号，回退为强制终止");
                                let _ = child.kill().await;
                                break child.wait().await.ok().and_then(|s| s.code());
                            }
                        }
                        Some(GameControlCommand::ForceKill) => {
                            user_stopped = true;
                            info!(pid, "收到强制终止游戏请求，立即结束游戏进程");
                            let _ = child.kill().await;
                            break child.wait().await.ok().and_then(|s| s.code());
                        }
                        None => {
                            // 仅控制句柄被释放，子进程继续独立运行，不再轮询已关闭通道
                            ctrl_open = false;
                        }
                    }
                }
            }
        };

        // 等待标准输出与错误流读取协程冲刷完毕后再发退出事件
        if let Some(t) = stdout_task {
            let _ = t.await;
        }
        if let Some(t) = stderr_task {
            let _ = t.await;
        }

        let _ = event_tx.send(GameEvent::Exited {
            exit_code,
            user_stopped,
        });
    });

    Ok((GameHandle { pid, ctrl_tx }, event_rx))
}

/// 尝试向游戏子进程发送关闭请求（Windows：`taskkill /PID` 发送 `WM_CLOSE`；Unix：`kill -TERM`）。
///
/// 返回 `true` 表示信号成功投递，可等待游戏保存世界并体面退出；返回 `false` 表示需直接回退强杀。
async fn request_graceful_process_close(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = Command::new("taskkill");
        cmd.args(["/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        match tokio::time::timeout(Duration::from_secs(3), cmd.status()).await {
            Ok(Ok(status)) => status.success(),
            _ => false,
        }
    }

    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("kill");
        cmd.args(["-TERM", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match tokio::time::timeout(Duration::from_secs(3), cmd.status()).await {
            Ok(Ok(status)) => status.success(),
            _ => false,
        }
    }
}

/// 在给定超时时间内等待退出；若期间收到 `ForceKill` 或超时未退出，则自动强制结束进程。
async fn wait_for_graceful_exit_or_kill(
    child: &mut tokio::process::Child,
    pid: u32,
    ctrl_rx: &mut mpsc::UnboundedReceiver<GameControlCommand>,
    timeout: Duration,
) -> Option<i32> {
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut ctrl_open = true;

    loop {
        tokio::select! {
            status = child.wait() => {
                let code = status.ok().and_then(|s| s.code());
                info!(pid, ?code, "游戏进程已响应关闭请求并退出");
                return code;
            }
            maybe_cmd = ctrl_rx.recv(), if ctrl_open => {
                match maybe_cmd {
                    Some(GameControlCommand::ForceKill) => {
                        info!(pid, "关闭等待期间收到强制终止请求，立即结束进程");
                        let _ = child.kill().await;
                        return child.wait().await.ok().and_then(|s| s.code());
                    }
                    Some(GameControlCommand::GracefulStop) => {}
                    None => {
                        ctrl_open = false;
                    }
                }
            }
            _ = &mut deadline => {
                warn!(pid, "关闭超时（{} 秒），自动强制终止游戏进程", timeout.as_secs());
                let _ = child.kill().await;
                return child.wait().await.ok().and_then(|s| s.code());
            }
        }
    }
}

async fn resolve_java_for_launch(
    manual_path: Option<&std::path::Path>,
    required_major: u32,
) -> Result<JavaInstallation> {
    if let Some(path) = manual_path {
        return probe_java_executable(path).await;
    }

    let found = discover_java_installations(None).await;
    if found.is_empty() {
        return Err(CoreError::Java(format!(
            "本机未扫描到任何可用 Java，请安装 Java {required_major} 或通过 --java 手动指定路径"
        )));
    }

    select_best_java(&found, required_major)
        .cloned()
        .ok_or_else(|| {
            let installed_list = found
                .iter()
                .map(JavaInstallation::display_label)
                .collect::<Vec<_>>()
                .join(", ");
            CoreError::Java(format!(
                "当前版本要求 Java {required_major}，但本机已安装版本不匹配（已发现：{installed_list}）"
            ))
        })
}

fn build_classpath(
    mc_dir: &std::path::Path,
    meta: &VersionMeta,
    rule_ctx: &RuleContext,
) -> Result<String> {
    let libraries_dir = mc_dir.join("libraries");
    let mut entries: Vec<String> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    for lib in &meta.libraries {
        if !lib.is_allowed(rule_ctx) {
            continue;
        }
        if let Some((rel_path, _)) = lib.resolve_main_artifact() {
            let abs = libraries_dir.join(rel_path);
            if !abs.exists() {
                return Err(CoreError::Launch(format!(
                    "缺少依赖库文件（请先执行 install 补全）: {}",
                    abs.display()
                )));
            }
            if seen.insert(abs.clone()) {
                entries.push(abs.to_string_lossy().into_owned());
            }
        }
    }

    // 末尾加入客户端主 JAR
    let jar_id = meta.client_jar_id();
    let client_jar = mc_dir
        .join("versions")
        .join(jar_id)
        .join(format!("{jar_id}.jar"));
    if !client_jar.exists() {
        return Err(CoreError::Launch(format!(
            "缺少客户端主文件（请先执行 install 补全）: {}",
            client_jar.display()
        )));
    }
    if seen.insert(client_jar.clone()) {
        entries.push(client_jar.to_string_lossy().into_owned());
    }

    Ok(entries.join(classpath_separator()))
}

fn build_placeholders(
    options: &LaunchOptions,
    meta: &VersionMeta,
    natives_dir: &std::path::Path,
    classpath: &str,
) -> HashMap<&'static str, String> {
    let assets_root = options.mc_dir.join("assets");
    let libraries_dir = options.mc_dir.join("libraries");

    let mut map = HashMap::new();
    map.insert("auth_player_name", options.account.username.clone());
    map.insert("version_name", meta.id.clone());
    map.insert(
        "game_directory",
        options.game_dir.to_string_lossy().into_owned(),
    );
    map.insert("assets_root", assets_root.to_string_lossy().into_owned());
    map.insert(
        "game_assets",
        assets_root
            .join("virtual")
            .join("legacy")
            .to_string_lossy()
            .into_owned(),
    );
    map.insert(
        "assets_index_name",
        meta.assets_index_id().unwrap_or("legacy").to_string(),
    );
    map.insert("auth_uuid", options.account.uuid_undashed());
    map.insert("auth_access_token", options.account.access_token.clone());
    map.insert("auth_session", options.account.access_token.clone());
    map.insert("clientid", "0".to_string());
    map.insert("auth_xuid", "0".to_string());
    map.insert(
        "user_type",
        options.account.account_type.mc_user_type().to_string(),
    );
    map.insert(
        "version_type",
        meta.version_type
            .clone()
            .unwrap_or_else(|| "release".to_string()),
    );
    map.insert("user_properties", "{}".to_string());
    map.insert(
        "natives_directory",
        natives_dir.to_string_lossy().into_owned(),
    );
    map.insert("launcher_name", "Hatchy".to_string());
    map.insert("launcher_version", core_version().to_string());
    map.insert("classpath", classpath.to_string());
    map.insert("classpath_separator", classpath_separator().to_string());
    map.insert(
        "library_directory",
        libraries_dir.to_string_lossy().into_owned(),
    );

    if let Some((w, h)) = options.window_size {
        map.insert("resolution_width", w.to_string());
        map.insert("resolution_height", h.to_string());
    }

    map
}

fn apply_placeholders(template: &str, values: &HashMap<&'static str, String>) -> String {
    let mut result = template.to_string();
    for (key, val) in values {
        let token = format!("${{{key}}}");
        if result.contains(&token) {
            result = result.replace(&token, val);
        }
    }
    result
}

fn contains_unresolved_placeholder(s: &str) -> bool {
    if let Some(start) = s.find("${")
        && let Some(end) = s[start + 2..].find('}')
    {
        return end > 0;
    }
    false
}

const fn classpath_separator() -> &'static str {
    if cfg!(windows) { ";" } else { ":" }
}

/// 按字节行流式读取子进程管道，兼容 Windows 控制台非 UTF-8 字符不中断。
async fn pump_stream_lines<R>(
    reader: R,
    stream: GameLogStream,
    tx: mpsc::UnboundedSender<GameEvent>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf_reader = BufReader::new(reader);
    let mut raw_line = Vec::with_capacity(256);

    loop {
        raw_line.clear();
        match buf_reader.read_until(b'\n', &mut raw_line).await {
            Ok(0) => break,
            Ok(_) => {
                while matches!(raw_line.last(), Some(b'\n' | b'\r')) {
                    raw_line.pop();
                }
                let line = String::from_utf8_lossy(&raw_line).into_owned();
                if tx.send(GameEvent::Log { stream, line }).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_replacement_works() {
        let mut map = HashMap::new();
        map.insert("auth_player_name", "Steve".to_string());
        map.insert("natives_directory", r"E:\mc\natives".to_string());

        assert_eq!(
            apply_placeholders("-Djava.library.path=${natives_directory}", &map),
            r"-Djava.library.path=E:\mc\natives"
        );
        assert_eq!(apply_placeholders("${auth_player_name}", &map), "Steve");
        assert!(contains_unresolved_placeholder("${unknown_var}"));
        assert!(!contains_unresolved_placeholder("Steve"));
    }

    #[test]
    fn game_handle_stop_and_force_kill_dispatch_expected_commands() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut handle = GameHandle {
            pid: 12345,
            ctrl_tx: tx,
        };
        handle.stop();
        assert_eq!(rx.try_recv().ok(), Some(GameControlCommand::GracefulStop));

        handle.force_kill();
        assert_eq!(rx.try_recv().ok(), Some(GameControlCommand::ForceKill));

        handle.kill();
        assert_eq!(rx.try_recv().ok(), Some(GameControlCommand::ForceKill));
    }
}
