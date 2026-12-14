#![windows_subsystem = "windows"]
mod admin;
mod bridge;
mod install;
mod platform;
mod usage;

use anyhow::{Context, Result, bail, ensure};
use platform::{App, Guard, notify};
use std::{env, net::TcpListener, path::PathBuf};
use windows::Win32::UI::WindowsAndMessaging::*;

// Fixed lifecycle messages only. Never record commands, ports or conversation data.
fn status(event: &'static str) {
    #[cfg(test)]
    eprintln!("{event}");
    #[cfg(not(test))]
    {
        use std::{fs::OpenOptions, io::Write, os::windows::fs::OpenOptionsExt, time::SystemTime};
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        let path = env::temp_dir().join("CodexPro-status.log");
        if let Ok(mut log) = OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
            && let Ok(info) = log.metadata()
            && info.is_file()
            && info.len() < 128 * 1024
        {
            let now = chrono::DateTime::<chrono::Utc>::from(SystemTime::now());
            let _ = writeln!(log, "{} {event}", now.to_rfc3339());
        }
    }
}

fn launch() -> Result<()> {
    let path = platform::app_file()?;
    let admin = platform::is_admin()?;
    let home = env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".codex")))
        .context("找不到用户目录")?;
    if let Some(mut app) = platform::existing(&path)? {
        if admin {
            ensure!(
                platform::elevated(app.process.0)?,
                "ChatGPT 正在以普通权限运行。请先保存工作并从托盘完全退出，再以管理员身份运行 CodexPro。已有窗口未被关闭。"
            );
            app.focus()?;
        } else if app.focus().is_err() {
            platform::activate(String::new())?;
        }
        if let Some(guard) = Guard::acquire()? {
            if !admin && app.resume(&path).is_ok() {
                status("resuming existing client");
                return bridge::manage(&app, &guard, &home, None);
            }
            status("existing client not eligible");
            notify(
                "已切回原窗口。此次未加载用量状态栏。\n\n完成当前任务后，请从托盘完全退出 ChatGPT，再从「Codex」打开。",
            );
        } else if admin {
            Guard::resume_private()?;
        }
        return Ok(());
    }
    let Some(guard) = Guard::acquire()? else {
        return Ok(());
    };
    if admin {
        let (app, pipes) = admin::launch(&path)?;
        let link = bridge::Private::connect(pipes);
        // Closing the control pipe can close ChatGPT. Pause the UI on --stop,
        // keeping the same pipe available for the next elevated launch.
        loop {
            let result = bridge::manage(&app, &guard, &home, Some(&link));
            if !guard.wait_for_resume(&app) {
                return result;
            }
            status("resuming private client");
        }
    }
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let pid = platform::activate(format!("{}{port}", platform::LOCAL_FLAGS))?;
    let process = platform::official(pid, &path).context("无法确认启动窗口身份，已停止挂载。")?;
    bridge::manage(&App { port, pid, process }, &guard, &home, None)
}

fn run() -> Result<()> {
    let _com = platform::Com::init()?;
    let arg = env::args().nth(1);
    match arg.as_deref() {
        None | Some("--launch") => {
            if let Err(err) = install::first_launch() {
                notify(&format!("快捷方式设置未完成，仍将启动 Codex。\n\n{err:#}"));
            }
            launch()
        }
        Some("--install") => install::install(),
        Some("--uninstall") => install::uninstall(),
        Some("--stop") => platform::stop_worker(false),
        Some(_) => bail!("可用参数为 --launch、--install、--uninstall 或 --stop。"),
    }
}
fn main() {
    std::panic::set_hook(Box::new(|_| status("unexpected panic")));
    if let Err(e) = run() {
        status("command failed");
        platform::message(&format!("{e:#}"), MB_OK | MB_ICONWARNING);
        std::process::exit(1);
    }
}
