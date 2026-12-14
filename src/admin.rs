//! Admin mode only inherits an already elevated caller. Never request UAC here.
mod notifications;

use crate::{
    bridge, install,
    platform::{self, AUMID, App, FAMILY, Guard, Handle},
    status,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{File, OpenOptions},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ},
        System::{
            IO::DeviceIoControl, Ioctl::FSCTL_GET_REPARSE_POINT, Pipes::CreatePipe,
            SystemServices::IO_REPARSE_TAG_APPEXECLINK, Threading::*,
        },
        UI::Shell::FOLDERID_LocalAppData,
    },
    core::{HSTRING, PWSTR},
};

pub(super) fn alias(app: &Path) -> Result<(PathBuf, File)> {
    // Never resolve a program via PATH or run an arbitrary file from the user's profile.
    let path = install::folder(&FOLDERID_LocalAppData)?
        .join("Microsoft\\WindowsApps")
        .join(FAMILY)
        .join("chatgpt-desktop.exe");
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&path)
        .context(
            "未找到 ChatGPT 的 Windows 应用执行别名，请在系统设置里检查 chatgpt-desktop.exe。",
        )?;
    let mut buf = [0u8; 16384];
    let mut used = 0;
    unsafe {
        DeviceIoControl(
            HANDLE(lock.as_raw_handle()),
            FSCTL_GET_REPARSE_POINT,
            None,
            0,
            Some(buf.as_mut_ptr().cast()),
            buf.len() as u32,
            Some(&mut used),
            None,
        )?
    }
    ensure!(
        used >= 12 && u32::from_le_bytes(buf[..4].try_into()?) == IO_REPARSE_TAG_APPEXECLINK,
        "ChatGPT 入口不是已注册的应用别名。"
    );
    let data: Vec<u16> = buf[12..used as usize]
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let mut fields = data.split(|c| *c == 0).map(String::from_utf16_lossy);
    ensure!(
        fields.next().as_deref() == Some(FAMILY)
            && fields.next().as_deref() == Some(AUMID)
            && fields
                .next()
                .is_some_and(|p| p.eq_ignore_ascii_case(&app.to_string_lossy())),
        "执行别名与官方 ChatGPT 包不符，已取消启动。"
    );
    Ok((path, lock))
}

pub struct Pipes {
    pub input: File,
    pub output: File,
}
fn pipe() -> Result<(File, File)> {
    unsafe {
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut read, &mut write, None, 65536)?;
        Ok((
            File::from_raw_handle(read.0),
            File::from_raw_handle(write.0),
        ))
    }
}
struct Attributes(LPPROC_THREAD_ATTRIBUTE_LIST);
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.0) }
    }
}

// The child's read and write handles are the only inheritable handles on its list.
// No port, profile copy, external script or persistent elevation setting.
pub(super) fn spawn(exe: &Path, work: &Path, options: &str) -> Result<(App, Pipes)> {
    let (child_in, output) = pipe()?;
    let (input, child_out) = pipe()?;
    let handles = [
        HANDLE(child_in.as_raw_handle()),
        HANDLE(child_out.as_raw_handle()),
    ];
    let mut cmd: Vec<u16> = format!(
        "\"{}\" {options} --remote-debugging-pipe --remote-debugging-io-pipes={},{}\0",
        exe.display(),
        handles[0].0 as usize,
        handles[1].0 as usize
    )
    .encode_utf16()
    .collect();
    let mut info = PROCESS_INFORMATION::default();
    unsafe {
        for handle in handles {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)?;
        }
        let mut size = 0;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut size);
        ensure!(size > 0);
        let mut bytes = vec![0usize; size.div_ceil(size_of::<usize>())];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(bytes.as_mut_ptr().cast());
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut size)?;
        let attrs = Attributes(list);
        UpdateProcThreadAttribute(
            attrs.0,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(handles.as_ptr().cast()),
            size_of_val(&handles),
            None,
            None,
        )?;
        let startup = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                ..Default::default()
            },
            lpAttributeList: attrs.0,
        };
        CreateProcessW(
            &HSTRING::from(exe.as_os_str()),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            true,
            EXTENDED_STARTUPINFO_PRESENT,
            None,
            &HSTRING::from(work.as_os_str()),
            &startup.StartupInfo,
            &mut info,
        )
        .context("Windows 未能启动 ChatGPT。")?;
    }
    drop(Handle(info.hThread));
    Ok((
        App {
            pid: info.dwProcessId,
            process: Handle(info.hProcess),
            port: 0,
        },
        Pipes { input, output },
    ))
}

fn launch(app: &Path) -> Result<(App, Pipes)> {
    ensure!(
        platform::is_admin()?,
        "请通过 Windows 以管理员身份运行 CodexPro。"
    );
    let (exe, _lock) = alias(app)?;
    let (child, pipes) = spawn(
        &exe,
        app.parent().context("缺少应用目录")?,
        "--do-not-de-elevate",
    )?;
    let official =
        platform::official(child.pid, app).context("未确认 ChatGPT 官方进程身份，已停止挂载。")?;
    ensure!(
        platform::elevated(official.0)?,
        "Windows 未授予 ChatGPT 管理员权限，请完全退出已有实例后重试。"
    );
    Ok((child, pipes))
}

pub fn verify_existing(app: &App) -> Result<()> {
    platform::verify_package(&app.process)?;
    ensure!(
        platform::elevated(app.process.0)?,
        "ChatGPT 正在以普通权限运行。请直接双击「Codex」继续使用原窗口。切换权限前请从托盘完全退出 ChatGPT。"
    );
    Ok(())
}

pub fn start(path: PathBuf, guard: &Guard, home: &Path) -> Result<()> {
    let (app, pipes) = launch(&path)?;
    status("elevated client started");
    notifications::start(app.pid, path);
    let link = bridge::Private::connect(pipes);
    // Closing the control pipe can close ChatGPT. Pause the UI on --stop,
    // keeping the same pipe available for the next elevated launch.
    loop {
        let result = bridge::manage(&app, guard, home, Some(&link));
        if !guard.wait_for_resume(&app) {
            return result;
        }
        status("resuming private client");
    }
}
