use crate::runtime::CoreEvent;
use anyhow::{Context, Result};
use async_channel::{Receiver, Sender};
use hatchy_core::multiplayer::{ActiveMultiplayerSession, HostRoomParams, probe_minecraft_slp};
use hatchy_core::server::{Instance, properties};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};

#[derive(Debug, Clone)]
pub enum Control {
    Line(String),
    Stop,
    Share(HostRoomParams),
    Unshare,
}

#[derive(Debug, Clone)]
pub enum Event {
    Log(String),
    Ready,
    Online(Option<(u64, u64)>),
    Room(Option<String>),
    RoomFailed(String),
    Stopping,
    Exit(String),
}

async fn logs(
    stream: impl AsyncRead + Unpin,
    tx: Sender<CoreEvent>,
    path: PathBuf,
    errors: bool,
    ready: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&line).trim_end().to_owned();
                if text.contains("Done (")
                    && text.contains("help")
                    && !ready.swap(true, Ordering::Release)
                {
                    let _ = tx.send(CoreEvent::Server(path.clone(), Event::Ready)).await;
                }
                let text = if errors {
                    format!("[stderr] {text}")
                } else {
                    text
                };
                if tx
                    .send(CoreEvent::Server(path.clone(), Event::Log(text)))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

pub async fn run(
    instance: Instance,
    default_java: Option<PathBuf>,
    commands: Receiver<Control>,
    tx: Sender<CoreEvent>,
) {
    let result = supervise(&instance, default_java, commands, &tx).await;
    let message = result.unwrap_or_else(|e| format!("{e:#}"));
    let _ = tx
        .send(CoreEvent::Server(instance.path, Event::Exit(message)))
        .await;
}

async fn supervise(
    instance: &Instance,
    default_java: Option<PathBuf>,
    commands: Receiver<Control>,
    tx: &Sender<CoreEvent>,
) -> Result<String> {
    let java = tokio::select! {
        result = instance.settings.resolve_java(default_java.as_deref()) => result?,
        _ = commands.recv() => return Ok("启动已取消".into()),
    };
    let raw = properties::read(&instance.path)?;
    let port = properties::value(&raw, "server-port")
        .unwrap_or_else(|| "25565".to_string())
        .trim()
        .parse::<u16>()
        .context("server-port 无效")?;
    let mut child = hatchy_core::supervised::command(&java)?
        .current_dir(&instance.path)
        .args(instance.settings.start_args(&instance.path)?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("无法打开控制台输入")?;
    let ready = Arc::new(AtomicBool::new(false));
    let out = tokio::spawn(logs(
        child.stdout.take().unwrap(),
        tx.clone(),
        instance.path.clone(),
        false,
        ready.clone(),
    ));
    let err = tokio::spawn(logs(
        child.stderr.take().unwrap(),
        tx.clone(),
        instance.path.clone(),
        true,
        ready.clone(),
    ));
    let send = |event| tx.send(CoreEvent::Server(instance.path.clone(), event));
    let mut room: Option<ActiveMultiplayerSession> = None;
    let mut opening = None;
    let mut stopping = false;
    let mut closing = None;
    let mut cancel_open = false;
    let mut tick = tokio::time::interval(Duration::from_secs(4));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let status = loop {
        tokio::select! {
            status = child.wait() => break status?,
            command = commands.recv(), if !stopping => {
                match command {
                    Ok(Control::Share(mut params)) if ready.load(Ordering::Acquire) && room.is_none() && opening.is_none() => {
                        params.local_mc_port = port;
                        cancel_open = false;
                        opening = Some(tokio::spawn(ActiveMultiplayerSession::start_host(params)));
                    }
                    Ok(Control::Unshare) if opening.is_some() => {cancel_open=true;}
                    Ok(Control::Unshare) => {
                        if let Some(session) = room.take() {
                            session.shutdown_with_reason("房主已关闭服务器联机房间").await;
                        }
                        let _ = send(Event::Room(None)).await;
                    }
                    Ok(Control::Share(_)) => (),
                    Ok(Control::Line(line)) if line.trim() != "stop" => {
                        if !line.contains(['\r','\n']) {
                            if let Err(e)=input.write_all(format!("{line}\n").as_bytes()).await { let _=send(Event::Log(format!("[ERROR] 指令发送失败：{e}"))).await; }
                        }
                    }
                    _ => {
                        stopping = true;
                        let _ = send(Event::Stopping).await;
                        let _ = tokio::time::timeout(Duration::from_secs(1),input.write_all(b"stop\n")).await;
                        if let Some(session) = room.take() {
                            closing = Some(tokio::spawn(async move {
                                session.shutdown_with_reason("房主服务器已停止，房间已关闭").await;
                            }));
                        }
                    }
                }
            }
            _ = tick.tick(), if !stopping => {
                if let Some(task) = opening.as_ref() && task.is_finished() {
                    match opening.take().unwrap().await? {
                        Ok(session) if cancel_open => {session.shutdown().await;let _=send(Event::Room(None)).await;}
                        Ok(session) => {
                            let _ = send(Event::Room(Some(session.summary.room_code.clone()))).await;
                            room = Some(session);
                        }
                        Err(e) => {
                            let _ = send(Event::RoomFailed(format!("联机创建失败：{e}"))).await;
                        }
                    }
                }
                if let Some(session) = room.as_mut() && let Some(message) = session.check_process_health() {
                    room.take().unwrap().shutdown().await;
                    let _ = send(Event::RoomFailed(message)).await;
                }
                if !ready.load(Ordering::Acquire) { continue; }
                let probe = tokio::time::timeout(Duration::from_millis(900), probe_minecraft_slp(port)).await;
                let count = if let Ok(Ok(probe)) = probe {
                    probe.online.zip(probe.capacity)
                } else {None};
                let _ = send(Event::Online(count)).await;
            }
        }
        if stopping {
            match tokio::time::timeout(Duration::from_secs(30), child.wait()).await {
                Ok(status) => break status?,
                Err(_) => {
                    let _ = send(Event::Log("[WARN] 保存超时，正在终止进程树".into())).await;
                    drop(input);
                    #[cfg(windows)]
                    let _ = child.start_kill();
                    break child.wait().await?;
                }
            }
        }
    };
    if let Some(session) = room {
        session
            .shutdown_with_reason("房主服务器已退出，房间已关闭")
            .await;
    }
    if let Some(task) = opening
        && let Ok(Ok(session)) = task.await
    {
        session.shutdown().await;
    }
    if let Some(task) = closing {
        let _ = task.await;
    }
    let _ = tokio::join!(out, err);
    Ok(format!("服务端已退出（{status}）"))
}
