//! Headless process owner. The launcher's stdin pipe is also its lifetime lease.
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

const WORKER: &str = "--hatchy-supervised-child";

pub fn command(program: &Path) -> io::Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
    cmd.arg(WORKER).arg(program).stdin(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000).kill_on_drop(true);
    Ok(cmd)
}

pub fn handle_worker_mode() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(WORKER)) {
        return Ok(());
    }
    let program = args
        .next()
        .ok_or_else(|| anyhow::anyhow!("缺少子进程路径"))?;
    #[cfg(windows)]
    let _job = {
        let mut limits = win32job::ExtendedLimitInfo::new();
        limits.limit_kill_on_job_close();
        let job = win32job::Job::create_with_limit_info(&mut limits)?;
        job.assign_current_process()?;
        job
    };
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.args(args).stdin(Stdio::piped()).spawn()?;
    let mut input = child.stdin.take().expect("piped stdin");
    #[cfg(unix)]
    let group = rustix::process::Pid::from_child(&child);
    // Keep the lifetime monitor independent of a child that stops consuming stdin.
    let (writer, chunks) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        for chunk in chunks {
            if input.write_all(&chunk).is_err() {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        let mut source = io::stdin().lock();
        while let Ok(count) = source.read(&mut buf) {
            if count == 0 {
                break;
            }
            // Some child processes close stdin themselves. Keep watching the lease.
            let _ = writer.send(buf[..count].to_vec());
        }
        #[cfg(unix)]
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        std::process::exit(1);
    });
    let status = child.wait()?;
    #[cfg(unix)]
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    std::process::exit(status.code().unwrap_or(1));
}
