use anyhow::{Context, Result, bail, ensure};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use windows::{
    Win32::{
        Foundation::*,
        NetworkManagement::IpHelper::*,
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        Storage::Packaging::Appx::*,
        System::{
            Com::*, Diagnostics::ToolHelp::*, RemoteDesktop::ProcessIdToSessionId, Rpc::*,
            Threading::*, Wmi::*,
        },
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{BSTR, HSTRING, PCWSTR, PWSTR, w},
};
pub const FAMILY: &str = "OpenAI.Codex_2p2nqsd0c76g0";
pub const AUMID: &str = "OpenAI.Codex_2p2nqsd0c76g0!App";
const LOCAL_FLAGS: &str = "--remote-debugging-address=127.0.0.1 --remote-debugging-port=";

pub struct Com;
impl Com {
    pub fn init() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()? }
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
pub struct Handle(pub HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub fn message(body: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(body),
            w!("CodexPro · 用量状态栏"),
            flags,
        )
    }
}
pub fn notify(body: &str) {
    message(body, MB_OK | MB_ICONINFORMATION);
}

pub fn app_file() -> Result<PathBuf> {
    unsafe {
        let mut count = 0;
        let mut size = 0;
        let family = HSTRING::from(FAMILY);
        let _ = GetPackagesByPackageFamily(&family, &mut count, None, &mut size, None);
        ensure!(
            count > 0 && count < 512 && size < 1024 * 1024,
            "没有找到当前用户的官方 Codex 应用包。"
        );
        let mut names = vec![PWSTR::null(); count as usize];
        let mut buf = vec![0u16; size as usize];
        GetPackagesByPackageFamily(
            &family,
            &mut count,
            Some(names.as_mut_ptr()),
            &mut size,
            Some(PWSTR(buf.as_mut_ptr())),
        )
        .ok()?;
        for name in names.into_iter().take(count as usize) {
            let mut path = vec![0u16; 32768];
            let mut n = path.len() as u32;
            if GetPackagePathByFullName(PCWSTR(name.0), &mut n, Some(PWSTR(path.as_mut_ptr())))
                .is_ok()
            {
                let dir =
                    PathBuf::from(String::from_utf16_lossy(&path[..n as usize - 1])).join("app");
                for filename in ["ChatGPT.exe", "Codex.exe"] {
                    let p = dir.join(filename);
                    if p.is_file() {
                        return Ok(p);
                    }
                }
            }
        }
    }
    bail!("找不到 ChatGPT 桌面应用入口。请检查官方应用安装状态。")
}

pub fn elevated(process: HANDLE) -> Result<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let token = Handle(token);
        let mut level = TOKEN_ELEVATION::default();
        let mut n = 0;
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(std::ptr::addr_of_mut!(level).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut n,
        )?;
        Ok(level.TokenIsElevated != 0)
    }
}

pub fn is_admin() -> Result<bool> {
    elevated(unsafe { GetCurrentProcess() }).context("无法读取 CodexPro 的启动权限。")
}

// A renderer may have a restricted token even for an elevated application.
// Only compare the elevation of a root process in the official app's tree.
pub fn existing(app: &Path) -> Result<Option<App>> {
    unsafe {
        let h = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let h = Handle(h);
        let mut found = Vec::new();
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(h.0, &mut e);
        while ok.is_ok() {
            let path = String::from_utf16_lossy(&e.szExeFile);
            if path.split('\0').next().is_some_and(|name| {
                name.eq_ignore_ascii_case(&app.file_name().unwrap().to_string_lossy())
            }) && let Ok(process) = matching_image(e.th32ProcessID, app)
            {
                found.push((
                    e.th32ParentProcessID,
                    App {
                        port: 0,
                        pid: e.th32ProcessID,
                        process,
                    },
                ));
            }
            ok = Process32NextW(h.0, &mut e)
        }
        // During a toast activation the OS can leave two separate roots alive.
        // Always prefer the older client over the one just created by Windows.
        let roots = found
            .iter()
            .enumerate()
            .filter(|(_, (parent, entry))| {
                entry.alive() && !found.iter().any(|(_, p)| p.pid == *parent)
            })
            .min_by_key(|(_, (_, entry))| entry.created_ms().unwrap_or(i64::MAX))
            .map(|(i, _)| i);
        ensure!(
            roots.is_some() || !found.iter().any(|(_, p)| p.alive()),
            "ChatGPT 正在切换进程，已避免重复启动。"
        );
        Ok(roots.map(|i| found.swap_remove(i).1))
    }
}

pub fn official(pid: u32, app: &Path) -> Result<Handle> {
    let handle = matching_image(pid, app)?;
    verify_package(&handle)?;
    Ok(handle)
}

// A standard process may query an elevated window's path but not its package.
// Keep it in the tree so its sandboxed renderers never become apparent roots.
fn matching_image(pid: u32, app: &Path) -> Result<Handle> {
    unsafe {
        let h = Handle(OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )?);
        // Filter before selecting a root or activating a window. Another
        // signed-in Windows session may run the very same installed binary.
        let (mut current, mut target) = (0, 0);
        ProcessIdToSessionId(GetCurrentProcessId(), &mut current)?;
        ProcessIdToSessionId(pid, &mut target)?;
        ensure!(current == target, "应用不属于当前 Windows 会话。");
        let mut path = vec![0; 32768];
        let mut n = path.len() as u32;
        QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut n)?;
        ensure!(
            String::from_utf16_lossy(&path[..n as usize])
                .eq_ignore_ascii_case(&app.to_string_lossy()),
            "应用路径与注册的官方应用不符。"
        );
        Ok(h)
    }
}

pub fn verify_package(h: &Handle) -> Result<()> {
    unsafe {
        let mut family = [0u16; 256];
        let mut len = family.len() as u32;
        GetPackageFamilyName(h.0, &mut len, Some(PWSTR(family.as_mut_ptr()))).ok()?;
        ensure!(
            String::from_utf16_lossy(&family[..len as usize - 1]) == FAMILY,
            "应用包身份不匹配。"
        );
        Ok(())
    }
}

fn standard_port(path: &Path, command: &str) -> Result<u16> {
    let prefix = format!("\"{}\" {LOCAL_FLAGS}", path.display());
    let suffix = command
        .trim_end()
        .strip_prefix(&prefix)
        .context("原窗口未使用相同启动参数")?;
    let port = suffix.parse::<u16>()?;
    ensure!(port != 0 && suffix == port.to_string());
    Ok(port)
}

pub fn activate(port: u16) -> Result<u32> {
    ensure!(port != 0);
    let args = format!("{LOCAL_FLAGS}{port}");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<u32> {
            let _apt = Com::init()?;
            unsafe {
                let mgr: IApplicationActivationManager =
                    CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_ALL)?;
                let _ = CoAllowSetForegroundWindow(&mgr, None);
                Ok(mgr.ActivateApplication(&HSTRING::from(AUMID), &HSTRING::from(args), AO_NONE)?)
            }
        })();
        let _ = tx.send(result);
    });
    rx.recv_timeout(Duration::from_secs(15))
        .context("等待系统启动官方应用超时，请从原入口打开。")?
}

pub struct Guard {
    _mutex: Handle,
    stop: Handle,
}
#[cfg(not(test))]
const STOP: PCWSTR = w!("Local\\CodexPro.Statusbar.Stop.v1");
#[cfg(test)]
const STOP: PCWSTR = w!("Local\\CodexPro.Test.Stop.v1");
impl Guard {
    pub fn acquire() -> Result<Option<Self>> {
        unsafe {
            // An ordinary second click needs only presence, not write access
            // to the elevated worker's mutex.
            let h = Handle(CreateMutexExW(
                None,
                if cfg!(test) {
                    w!("Local\\CodexPro.Test.v1")
                } else {
                    w!("Local\\CodexPro.Statusbar.v1")
                },
                0,
                SYNCHRONIZATION_SYNCHRONIZE.0,
            )?);
            if GetLastError() == ERROR_ALREADY_EXISTS {
                return Ok(None);
            }
            let stop = Handle(CreateEventW(None, true, false, STOP)?);
            Ok(Some(Self { _mutex: h, stop }))
        }
    }
    pub fn stopping(&self, app: &App, ms: u32) -> bool {
        unsafe { WaitForMultipleObjects(&[app.process.0, self.stop.0], false, ms) != WAIT_TIMEOUT }
    }
    // An elevated client keeps its original pipe when --stop hides the bar.
    // Only an explicit elevated relaunch can resume that worker.
    pub fn resume_private() -> Result<()> {
        unsafe {
            let event = Handle(OpenEventW(EVENT_MODIFY_STATE, false, STOP)?);
            ResetEvent(event.0)?;
        }
        Ok(())
    }
    pub fn wait_for_resume(&self, app: &App) -> bool {
        unsafe {
            while WaitForSingleObject(self.stop.0, 0) == WAIT_OBJECT_0 {
                if WaitForSingleObject(app.process.0, 500) != WAIT_TIMEOUT {
                    return false;
                }
            }
        }
        app.alive()
    }
}
pub fn stop_worker(wait_for_exit: bool) -> Result<()> {
    unsafe {
        let event = match OpenEventW(EVENT_MODIFY_STATE, false, STOP) {
            Ok(h) => Handle(h),
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(()),
            Err(e) => return Err(e).context("无法停止辅助程序，请检查运行权限。"),
        };
        SetEvent(event.0)?;
        drop(event);
        if !wait_for_exit {
            return Ok(());
        }
        for _ in 0..60 {
            std::thread::sleep(Duration::from_millis(100));
            if Guard::acquire()?.is_some() {
                return Ok(());
            }
        }
        bail!("辅助程序仍在运行。管理员模式下请完全退出 ChatGPT 后再卸载。")
    }
}

pub struct App {
    pub port: u16,
    pub pid: u32,
    pub process: Handle,
}
impl App {
    pub fn created_ms(&self) -> Result<i64> {
        let mut start = FILETIME::default();
        unsafe {
            GetProcessTimes(
                self.process.0,
                &mut start,
                &mut FILETIME::default(),
                &mut FILETIME::default(),
                &mut FILETIME::default(),
            )?;
        }
        let ticks = ((start.dwHighDateTime as u64) << 32) | start.dwLowDateTime as u64;
        Ok((ticks / 10_000) as i64 - 11_644_473_600_000)
    }
}

pub fn wmi() -> Result<IWbemServices> {
    unsafe {
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let empty = BSTR::new();
        let services = locator.ConnectServer(
            &BSTR::from(r"ROOT\CIMV2"),
            &empty,
            &empty,
            &empty,
            0,
            &empty,
            None,
        )?;
        CoSetProxyBlanket(
            &services,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            None,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )?;
        Ok(services)
    }
}

impl App {
    pub fn launch_info(&self, services: &IWbemServices) -> Result<(String, u32)> {
        use windows::Win32::System::Variant::VARIANT;
        unsafe {
            let query = format!(
                "SELECT CommandLine,ParentProcessId FROM Win32_Process WHERE ProcessId={}",
                self.pid
            );
            let rows = services.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(query),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )?;
            let mut row = [None];
            let mut count = 0;
            rows.Next(1500, &mut row, &mut count).ok()?;
            let mut value = VARIANT::default();
            let process = row[0].as_ref().context("无法确认原窗口启动参数")?;
            process.Get(w!("CommandLine"), 0, &mut value, None, None)?;
            let command = BSTR::try_from(&value)?.to_string();
            let mut parent = VARIANT::default();
            process.Get(w!("ParentProcessId"), 0, &mut parent, None, None)?;
            Ok((command, u32::try_from(&parent)?))
        }
    }
    // Only the registered application in the current desktop session, with our
    // exact normal launch arguments, is eligible for an explicit second launch.
    pub fn resume(&mut self, path: &Path) -> Result<()> {
        ensure!(!elevated(self.process.0)?);
        let (command, _) = self.launch_info(&wmi()?)?;
        let port = standard_port(path, &command)?;
        self.port = port;
        ensure!(self.owns(None), "原窗口连接归属不符");
        Ok(())
    }
    pub fn focus(&self) -> Result<()> {
        ensure!(
            self.focus_if_ready(),
            "ChatGPT 已在后台运行，请从托盘打开或完全退出后再启动。"
        );
        Ok(())
    }
    pub fn focus_if_ready(&self) -> bool {
        let Some(hwnd) = self.window() else {
            return false;
        };
        unsafe {
            if IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            if !SetForegroundWindow(hwnd).as_bool() {
                let _ = FlashWindow(hwnd, true);
            }
        }
        true
    }
    pub fn window(&self) -> Option<HWND> {
        unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> windows::core::BOOL {
            unsafe {
                let probe = &mut *(data.0 as *mut (u32, Option<HWND>));
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == probe.0 && main_window(hwnd) {
                    probe.1 = Some(hwnd);
                    return (!IsWindowVisible(hwnd).as_bool()).into();
                }
                true.into()
            }
        }
        let mut probe = (self.pid, None::<HWND>);
        unsafe {
            let _ = EnumWindows(Some(visit), LPARAM(std::ptr::addr_of_mut!(probe) as isize));
        }
        probe.1
    }
    pub fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.0, 0) == WAIT_TIMEOUT }
    }
    // Check both listener and accepted TCP socket against the verified app PID.
    // A process handle pins that PID for this run.
    pub fn owns(&self, peer: Option<u16>) -> bool {
        if !self.alive() {
            return false;
        }
        let local = u32::from_ne_bytes([127, 0, 0, 1]);
        let mut size = 0;
        let mut buf: Vec<u32> = vec![];
        unsafe {
            for _ in 0..3 {
                let ptr = (!buf.is_empty()).then_some(buf.as_mut_ptr().cast());
                let err = GetExtendedTcpTable(ptr, &mut size, false, 2, TCP_TABLE_OWNER_PID_ALL, 0);
                if err == ERROR_INSUFFICIENT_BUFFER.0 && size < 32 * 1024 * 1024 {
                    buf.resize(size.div_ceil(4) as usize + 128, 0);
                    size = (buf.len() * 4) as u32;
                    continue;
                }
                if err != 0 || buf.is_empty() {
                    return false;
                }
                let mut found = false;
                for row in buf[1..].chunks_exact(6).take(buf[0] as usize) {
                    let r = &*(row.as_ptr() as *const MIB_TCPROW_OWNER_PID);
                    if u16::from_be(r.dwLocalPort as u16) != self.port {
                        continue;
                    }
                    if r.dwState == 2 && (r.dwLocalAddr != local || r.dwOwningPid != self.pid) {
                        return false;
                    }
                    if r.dwOwningPid == self.pid && r.dwLocalAddr == local {
                        found |= match peer {
                            None => r.dwState == 2,
                            Some(p) => {
                                r.dwState == 5
                                    && r.dwRemoteAddr == local
                                    && u16::from_be(r.dwRemotePort as u16) == p
                            }
                        }
                    }
                }
                return found;
            }
        }
        false
    }
}

pub fn main_window(hwnd: HWND) -> bool {
    unsafe {
        let mut class = [0; 64];
        let n = GetClassNameW(hwnd, &mut class);
        if n <= 0
            || &class[..n as usize] != w!("Chrome_WidgetWin_1").as_wide()
            || GetAncestor(hwnd, GA_ROOTOWNER) != hwnd
        {
            return false;
        }
        let mut title = [0; 16];
        let n = GetWindowTextW(hwnd, &mut title);
        n > 0
            && matches!(
                String::from_utf16_lossy(&title[..n as usize]).as_str(),
                "ChatGPT" | "Codex"
            )
    }
}

#[test]
fn resume_only_standard_launcher() {
    let path = Path::new(r"C:\Program Files\App\ChatGPT.exe");
    let command = |args: &str| format!("\"{}\" {args}", path.display());
    let valid = command(&format!("{LOCAL_FLAGS}8272"));
    assert_eq!(standard_port(path, &valid).unwrap(), 8272);
    assert!(standard_port(Path::new("other.exe"), &valid).is_err());
    for args in [
        "type=click&tag=123",
        "--no-startup-window --do-not-de-elevate",
        "--do-not-de-elevate --remote-debugging-pipe",
        "--remote-debugging-address=0.0.0.0 --remote-debugging-port=8272",
    ] {
        assert!(standard_port(path, &command(args)).is_err());
    }
    for suffix in [
        "0",
        "0007",
        "65536",
        "8272 --type=renderer",
        "8272 type=click&tag=1",
    ] {
        assert!(standard_port(path, &command(&format!("{LOCAL_FLAGS}{suffix}"))).is_err());
    }
}
