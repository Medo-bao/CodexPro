#![windows_subsystem = "windows"]
mod admin;
mod bridge;
mod install;
mod platform;
mod usage;

use anyhow::{Context, Result, bail, ensure};
use platform::{App, Guard, notify};
use std::{
    env,
    net::TcpListener,
    path::{Path, PathBuf},
};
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
    // Serialize before the process snapshot, including startup and the first-run prompt.
    let guard = Guard::acquire()?;
    if guard.is_some()
        && let Err(err) = install::first_launch()
    {
        notify(&format!("快捷方式设置未完成，仍将启动 Codex。\n\n{err:#}"));
    }
    let path = platform::app_file()?;
    let admin = platform::is_admin()?;
    let existing = platform::existing(&path)?;
    if admin && let Some(app) = &existing {
        admin::verify_existing(app)?;
    }
    // A repeated click can only focus or resume the existing worker. Never
    // activate the package or start another watcher while startup is pending.
    let Some(guard) = guard else {
        if let Some(app) = existing {
            if admin {
                Guard::resume_private()?;
            }
            if app.focus_if_ready() {
                status("managed window focused");
            } else {
                status("managed window not ready");
            }
        } else {
            status("launch already in progress");
        }
        return Ok(());
    };

    let home = env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".codex")))
        .context("找不到用户目录")?;
    if let Some(mut app) = existing {
        if !admin {
            platform::verify_package(&app.process)?;
        }
        app.focus()?;
        if !admin && app.resume(&path).is_ok() {
            status("resuming existing client");
            return bridge::manage(&app, &guard, &home, None);
        }
        status("existing client not eligible");
        notify(
            "已切回原窗口。此次未加载用量状态栏。\n\n完成当前任务后，请从托盘完全退出 ChatGPT，再从「Codex」打开。",
        );
        return Ok(());
    }
    if admin {
        admin::start(path, &guard, &home)
    } else {
        start_standard(&path, &guard, &home)
    }
}

fn start_standard(path: &Path, guard: &Guard, home: &Path) -> Result<()> {
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let pid = platform::activate(port)?;
    let process = platform::official(pid, path).context("无法确认启动窗口身份，已停止挂载。")?;
    ensure!(
        !platform::elevated(process.0)?,
        "客户端权限与普通启动不一致，已停止挂载。"
    );
    status("standard client started");
    bridge::manage(&App { port, pid, process }, guard, home, None)
}

fn run() -> Result<()> {
    let _com = platform::Com::init()?;
    let arg = env::args().nth(1);
    match arg.as_deref() {
        None | Some("--launch") => launch(),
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
