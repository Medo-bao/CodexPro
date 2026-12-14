//! Windows can activate a second, unelevated client when a notification
//! belonging to the elevated client is clicked. Never target a manual launch.
use crate::{
    platform::{self, App, Handle},
    status,
};
use anyhow::{Result, ensure};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};
use windows::{
    Win32::{
        Foundation::*,
        System::{Threading::*, Variant::VARIANT, Wmi::*},
        UI::WindowsAndMessaging::*,
    },
    core::{BSTR, w},
};

pub fn start(pid: u32, path: PathBuf) {
    let started = std::thread::Builder::new()
        .name("notification-windows".into())
        .spawn(move || {
            let run = || -> Result<()> {
                let _com = platform::Com::init()?;
                let app = App {
                    pid,
                    port: 0,
                    process: platform::official(pid, &path)?,
                };
                watch(&app, &path)
            };
            if run().is_err() {
                status("notification watcher unavailable");
            }
        });
    if started.is_err() {
        status("notification watcher could not start");
    }
}

fn notification_service(services: &IWbemServices, pid: u32) -> Result<bool> {
    ensure!(pid != 0);
    let query = format!(
        "SELECT Name FROM Win32_Service WHERE ProcessId={pid} AND Name LIKE 'WpnUserService%'"
    );
    unsafe {
        let rows = services.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from(query),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )?;
        let mut service = [None];
        let mut found = 0;
        rows.Next(1500, &mut service, &mut found).ok()?;
        Ok(found == 1 && service[0].is_some())
    }
}

fn toast_command(path: &Path, command: &str, from_notifications: bool, elevated: bool) -> bool {
    if elevated || !from_notifications {
        return false;
    }
    let prefix = format!("\"{}\" type=click&tag=", path.display());
    command.trim_end().strip_prefix(&prefix).is_some_and(|tag| {
        !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit()) && tag.parse::<u64>().is_ok()
    })
}

const FRESH_MS: i64 = 8000;

fn fresh(primary: i64, candidate: i64, now: i64) -> bool {
    candidate > primary && (0..=FRESH_MS).contains(&(now - candidate))
}

fn now_ms() -> i64 {
    chrono::DateTime::<chrono::Utc>::from(SystemTime::now()).timestamp_millis()
}

fn windows() -> Result<Vec<(u32, HWND)>> {
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> windows::core::BOOL {
        unsafe {
            if IsWindowVisible(hwnd).as_bool() && platform::main_window(hwnd) {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let list = &mut *(data.0 as *mut Vec<(u32, HWND)>);
                list.push((pid, hwnd));
            }
        }
        true.into()
    }
    let mut list = Vec::new();
    unsafe {
        EnumWindows(Some(visit), LPARAM(std::ptr::addr_of_mut!(list) as isize))?;
    }
    Ok(list)
}

// Listen only for the registered client's process starts. A toast may be
// activated before Electron has created a window or installed a close handler.
fn starts(name: &str, primary: u32) -> Result<IEnumWbemClassObject> {
    ensure!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    );
    let query = format!(
        "SELECT * FROM Win32_ProcessStartTrace WHERE ProcessName='{name}' AND ParentProcessID <> {primary}"
    );
    unsafe {
        Ok(platform::wmi()?.ExecNotificationQuery(
            &BSTR::from("WQL"),
            &BSTR::from(query),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )?)
    }
}

fn next_start(events: &IEnumWbemClassObject, timeout: i32) -> Result<Option<u32>> {
    unsafe {
        let mut count = 0;
        let mut row = [None];
        events.Next(timeout, &mut row, &mut count).ok()?;
        let Some(event) = &row[0] else {
            return Ok(None);
        };
        let mut value = VARIANT::default();
        event.Get(w!("ProcessID"), 0, &mut value, None, None)?;
        Ok(Some(u32::try_from(&value)?))
    }
}

// Distinguish the only main window from a confirmation, tool window, or
// multiple windows. Never terminate a process with any visible top-level UI.
#[derive(PartialEq, Debug, Clone, Copy)]
enum Surface {
    Hidden,
    Single(HWND),
    Other,
}

fn surface(pid: u32) -> Result<Surface> {
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> windows::core::BOOL {
        unsafe {
            let probe = &mut *(data.0 as *mut (u32, Surface));
            let mut id = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut id));
            if id == probe.0 && IsWindowVisible(hwnd).as_bool() {
                probe.1 = if probe.1 == Surface::Hidden && platform::main_window(hwnd) {
                    Surface::Single(hwnd)
                } else {
                    Surface::Other
                };
            }
        }
        true.into()
    }
    let mut probe = (pid, Surface::Hidden);
    unsafe {
        EnumWindows(Some(visit), LPARAM(std::ptr::addr_of_mut!(probe) as isize))?;
    }
    Ok(probe.1)
}

#[derive(Debug, PartialEq)]
enum Action {
    Wait,
    Close(HWND),
    EndHidden,
    Leave,
}

#[derive(Default)]
struct Closing {
    first: Option<HWND>,
    last_request: Option<u64>,
    hidden_since: Option<u64>,
    wait_for_main: bool,
}

impl Closing {
    fn step(&mut self, ui: Surface, elapsed: u64) -> Action {
        if elapsed >= 10000 {
            return Action::Leave;
        }
        // During startup Electron can briefly expose several windows or a
        // window without a title. Observe only until the sole main window is
        // identifiable. Never treat a gap between those windows as an exit.
        match ui {
            Surface::Other if self.first.is_none() => {
                self.wait_for_main = true;
                self.hidden_since = None;
                Action::Wait
            }
            Surface::Other => Action::Leave,
            Surface::Hidden if self.wait_for_main => Action::Wait,
            Surface::Hidden => {
                // Confirm the hidden state twice. Allow a late window to
                // reappear if the first close raced the startup sequence.
                let since = *self.hidden_since.get_or_insert(elapsed);
                // A toast can create its splash within 200 ms of detection.
                // Recheck before that, keeping the longer post-close grace.
                let grace = if self.first.is_none() { 50 } else { 600 };
                if elapsed - since >= grace {
                    Action::EndHidden
                } else {
                    Action::Wait
                }
            }
            Surface::Single(hwnd) => {
                self.wait_for_main = false;
                if self.first.is_some_and(|first| first != hwnd) {
                    return Action::Leave;
                }
                self.hidden_since = None;
                if self.last_request.is_some_and(|last| elapsed - last < 2800) {
                    return Action::Wait;
                }
                self.first = Some(hwnd);
                self.last_request = Some(elapsed);
                Action::Close(hwnd)
            }
        }
    }
}

// A process-start event and a later window scan can describe the same launch.
// Once we commit to a close sequence, never restart it on a different HWND.
// Identity failures before confirmation leave the window fallback available.
#[derive(Default)]
struct Confirmed(HashSet<(u32, i64)>);

impl Confirmed {
    fn claim(&mut self, pid: u32, created: i64, now: i64) -> bool {
        self.0.retain(|&(_, time)| now - time <= FRESH_MS);
        self.0.insert((pid, created))
    }
}

fn check(primary: &App, path: &Path, pid: u32, confirmed: &mut Confirmed) -> Result<()> {
    if pid == 0 || pid == primary.pid {
        return Ok(());
    }
    // Keep both process handles open to pin their identities.
    let other = App {
        pid,
        port: 0,
        process: platform::official(pid, path)?,
    };
    let created = other.created_ms()?;
    let original = primary.created_ms()?;
    if !fresh(original, created, now_ms()) {
        return Ok(());
    }
    let services = platform::wmi()?;
    let (command, parent) = other.launch_info(&services)?;
    if !command.contains(" type=click&tag=") {
        return Ok(());
    }
    if !toast_command(
        path,
        &command,
        notification_service(&services, parent)?,
        platform::elevated(other.process.0)?,
    ) || !primary.alive()
        || !other.alive()
        || primary.window().is_none()
    {
        return Ok(());
    }
    let now = now_ms();
    if !fresh(original, created, now) || !confirmed.claim(pid, created, now) {
        return Ok(());
    }
    status("confirmed notification duplicate");
    let mut closing = Closing::default();
    let start = Instant::now();
    while primary.alive() && other.alive() && primary.window().is_some() {
        let ui = surface(pid)?;
        let elapsed = start.elapsed().as_millis() as u64;
        let waiting = closing.wait_for_main;
        match closing.step(ui, elapsed) {
            Action::Leave => {
                status(if elapsed >= 10000 {
                    "notification duplicate retained: timeout"
                } else {
                    "notification duplicate retained: window changed after close request"
                });
                return Ok(());
            }
            Action::Close(hwnd) => unsafe {
                let mut owner = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut owner));
                ensure!(
                    owner == pid
                        && primary.alive()
                        && primary.window().is_some()
                        && other.alive()
                        && surface(pid)? == Surface::Single(hwnd)
                );
                PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0))?;
                status("notification duplicate close requested");
                let _ = primary.focus();
            },
            Action::EndHidden => {
                if primary.alive() && primary.window().is_some() && end_hidden(&other)? {
                    status("hidden notification duplicate exit verified");
                    let _ = primary.focus();
                } else {
                    status("notification exit cancelled: state changed");
                }
                return Ok(());
            }
            Action::Wait if !waiting && closing.wait_for_main => {
                status("waiting for a single notification window");
            }
            Action::Wait => {}
        }
        unsafe {
            let poll = if closing.first.is_none() { 50 } else { 100 };
            if WaitForSingleObject(other.process.0, poll) == WAIT_OBJECT_0 {
                status("notification duplicate exited normally");
                return Ok(());
            }
        }
    }
    Ok(())
}

fn end_hidden(other: &App) -> Result<bool> {
    unsafe {
        let handle = Handle(OpenProcess(PROCESS_TERMINATE, false, other.pid)?);
        if !other.alive() || surface(other.pid)? != Surface::Hidden {
            return Ok(false);
        }
        TerminateProcess(handle.0, 0)?;
        if WaitForSingleObject(other.process.0, 2000) != WAIT_OBJECT_0 {
            status("notification duplicate exit unconfirmed");
            anyhow::bail!("通知副本退出超时");
        }
        Ok(true)
    }
}

fn watch(primary: &App, path: &Path) -> Result<()> {
    ensure!(platform::is_admin()? && platform::elevated(primary.process.0)?);
    let _lock = unsafe {
        let lock = Handle(CreateMutexW(
            None,
            false,
            w!("Local\\CodexPro.Notifications.v1"),
        )?);
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
        lock
    };
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let mut events = starts(name, primary.pid).ok();
    status(if events.is_some() {
        "notification process watcher started"
    } else {
        "notification window fallback only"
    });
    let mut confirmed = Confirmed::default();
    let mut seen = Vec::new();
    while primary.alive() {
        if let Some(source) = events.as_ref() {
            match next_start(source, 500) {
                Ok(Some(pid)) => {
                    if check(primary, path, pid, &mut confirmed).is_err()
                        && platform::official(pid, path).is_ok()
                    {
                        status("process check incomplete, waiting for window");
                    }
                }
                Ok(None) => {}
                Err(_) => {
                    status("notification process events lost, using windows");
                    events = None;
                }
            }
        }
        // Preserve an independent fallback for late process metadata or a
        // disabled WMI event provider. The same identity checks still apply.
        if let Ok(list) = windows() {
            for &(pid, hwnd) in &list {
                if pid != primary.pid
                    && !seen.contains(&(pid, hwnd))
                    && check(primary, path, pid, &mut confirmed).is_err()
                {
                    status("unverified window left untouched");
                }
            }
            seen = list;
        }
        unsafe {
            if events.is_none() && WaitForSingleObject(primary.process.0, 500) != WAIT_TIMEOUT {
                break;
            }
        }
    }
    status("notification watcher stopped");
    Ok(())
}

#[test]
fn window_fallback_cannot_restart_a_close_sequence() {
    let mut launches = Confirmed::default();
    assert!(launches.claim(42, 1000, 1050));
    assert!(launches.claim(43, 1100, 1300));
    // Even if the original window was replaced, the same launch stays protected.
    assert!(!launches.claim(42, 1000, 9000));
    assert!(launches.claim(42, 9001, 9100));
    assert!(!launches.claim(43, 1100, 9100));
    assert_eq!(launches.0.len(), 2);
}

#[test]
fn duplicate_startup_races() {
    let hwnd = HWND(std::ptr::dangling_mut());
    let mut c = Closing::default();
    assert_eq!(c.step(Surface::Hidden, 0), Action::Wait);
    assert_eq!(c.step(Surface::Hidden, 49), Action::Wait);
    assert_eq!(c.step(Surface::Hidden, 50), Action::EndHidden);
    assert_eq!(c.step(Surface::Hidden, 200), Action::EndHidden);
    let mut c = Closing::default();
    assert_eq!(c.step(Surface::Hidden, 0), Action::Wait);
    assert_eq!(c.step(Surface::Other, 50), Action::Wait);
    assert_eq!(c.step(Surface::Hidden, 800), Action::Wait);
    assert_eq!(c.step(Surface::Hidden, 1600), Action::Wait);
    assert_eq!(c.step(Surface::Other, 10000), Action::Leave);
    // A real activation showed ambiguous UI at both the process event
    // and the first visible-window scan, 1.81 seconds apart.
    let mut c = Closing::default();
    assert_eq!(c.step(Surface::Other, 0), Action::Wait);
    assert_eq!(c.step(Surface::Other, 1810), Action::Wait);
    assert_eq!(c.step(Surface::Single(hwnd), 3200), Action::Close(hwnd));
    assert_eq!(c.step(Surface::Other, 3300), Action::Leave);
    // The first request arrived before startup finished. The same window
    // remaining visible at 2500 ms must not cause us to forget the process.
    let mut c = Closing::default();
    let visible = Surface::Single(hwnd);
    assert_eq!(c.step(visible, 0), Action::Close(hwnd));
    assert_eq!(c.step(visible, 2500), Action::Wait);
    assert_eq!(c.step(visible, 2800), Action::Close(hwnd));
    assert_eq!(c.step(Surface::Hidden, 2900), Action::Wait);
    assert_eq!(c.step(visible, 3100), Action::Wait);
    assert_eq!(c.step(Surface::Hidden, 3200), Action::Wait);
    assert_eq!(c.step(Surface::Hidden, 3800), Action::EndHidden);
    assert_eq!(c.step(Surface::Other, 3900), Action::Leave);
    assert_eq!(
        c.step(Surface::Single(HWND::default()), 4000),
        Action::Leave
    );
    assert_eq!(c.step(visible, 10000), Action::Leave);
}

#[test]
fn process_start_and_hidden_exit() -> Result<()> {
    use std::{env, os::windows::process::CommandExt, process::Command, time::Duration};
    if env::var_os("CODEXPRO_TEST_TOAST_CHILD").is_some() {
        std::thread::sleep(Duration::from_secs(8));
        return Ok(());
    }
    // ProcessStartTrace is only used by the elevated build. Exercise it
    // against our own disposable test child; never launch a real client.
    let _com = platform::Com::init()?;
    let exe = env::current_exe()?;
    let events = if platform::is_admin()? {
        Some(starts(exe.file_name().unwrap().to_str().unwrap(), 0)?)
    } else {
        None
    };
    let start = Instant::now();
    let mut child = Command::new(&exe)
        .args(["--exact", "notifications::process_start_and_hidden_exit"])
        .env("CODEXPRO_TEST_TOAST_CHILD", "1")
        .creation_flags(0x08000000)
        .spawn()?;
    let pid = child.id();
    if let Some(events) = events {
        while next_start(&events, 500)? != Some(pid) {
            ensure!(
                start.elapsed() < Duration::from_secs(4),
                "未收到测试进程启动事件"
            );
        }
        eprintln!("ProcessStartTrace received after {:?}", start.elapsed());
    }
    let other = App {
        pid,
        port: 0,
        process: Handle(unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?
        }),
    };
    ensure!(other.alive() && surface(pid)? == Surface::Hidden);
    ensure!(end_hidden(&other)? && !other.alive());
    ensure!(child.wait()?.success());
    Ok(())
}

#[test]
fn only_new_toast_activations_qualify() {
    let path = Path::new(r"C:\Program Files\App\ChatGPT.exe");
    let command = |args: &str| format!("\"{}\" {args}", path.display());
    let click = command("type=click&tag=12345678901234567890");
    assert!(toast_command(path, &click, true, false));
    assert!(!toast_command(path, &click, false, false));
    assert!(!toast_command(path, &click, true, true));
    for arg in [
        "",
        "--launch",
        "type=click&tag=",
        "type=click&tag=123 --launch",
        "type=click&tag=-1",
        "type=open&tag=50",
        "--type=renderer",
    ] {
        assert!(!toast_command(path, &command(arg), true, false));
    }
    assert!(!toast_command(
        path,
        "\"other.exe\" type=click&tag=15",
        true,
        false
    ));
    assert!(fresh(100, 200, 900));
    assert!(!fresh(100, 100, 102));
    assert!(!fresh(100, 99, 101));
    assert!(!fresh(100, 200, 8300));
}
