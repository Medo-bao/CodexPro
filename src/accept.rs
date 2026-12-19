use super::*;
use crate::platform::Handle;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    env, fs,
    io::Write,
    net::TcpListener,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Child, Command},
};
use windows::Win32::System::Threading::*;
const FIRST: &str = "019abc01-0123-7123-8123-000000000001";
const SECOND: &str = "019abc01-0123-7123-8123-000000000002";

struct FixtureDir(PathBuf);
impl Drop for FixtureDir {
    fn drop(&mut self) {
        // Chromium helpers can briefly hold profile files after Browser.close.
        for _ in 0..10 {
            if fs::remove_dir_all(&self.0).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Err(err) = fs::remove_dir_all(&self.0) {
            eprintln!("无法清理验收目录 {}: {err}", self.0.display());
        }
    }
}

struct Browser(Child);
impl Drop for Browser {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
fn token(seconds: u8, out: u64) -> String {
    json!({"timestamp":format!("2026-12-01T00:00:{seconds:02}Z"),"type":"event_msg","payload":{"type":"token_count",
    "info":{"model_context_window":400000,"last_token_usage":{"input_tokens":80000,"cached_input_tokens":72000,"total_tokens":82000},
    "total_token_usage":{"input_tokens":17571790,"cached_input_tokens":17229568,"output_tokens":out,"total_tokens":out+17571790}}}}).to_string()+"\n"
}
fn completed(id: &str, ms: u64) -> String {
    json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":id,"time_to_first_token_ms":ms,"duration_ms":10000}}).to_string()+"\n"
}
fn prepare(dir: &Path) -> Result<()> {
    let sessions = dir.join("sessions");
    fs::create_dir_all(&sessions)?;
    let db = rusqlite::Connection::open(dir.join("state_5.sqlite"))?;
    db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY,rollout_path TEXT);")?;
    for id in [FIRST, SECOND] {
        let mut path = sessions.join(format!("rollout-{id}.jsonl"));
        if id == FIRST {
            // The old recording still exists after the thread resumes.
            fs::write(&path, token(1, 25))?;
            path = sessions.join(format!("rollout-{id}_{SECOND}.jsonl"));
        }
        let mut f = fs::File::create(&path)?;
        let begin = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":id}});
        writeln!(f, "{begin}")?;
        if id == FIRST {
            writeln!(f, "{}", " ".repeat(610000))?;
            write!(f, "{}{}{}", token(1, 300), token(1, 300), token(11, 1560))?;
            write!(f, "{}", completed(id, 2348))?;
        }
        db.execute(
            "INSERT INTO threads VALUES(?,?)",
            rusqlite::params![id, path.to_str()],
        )?;
    }
    Ok(())
}
fn text(p: &mut Page) -> Result<String> {
    let result = p.call("Accessibility.getFullAXTree", json!({}))?;
    Ok(result["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|n| n["name"]["value"].as_str())
        .collect::<Vec<_>>()
        .join(" "))
}
#[test]
fn offline_window_and_usage() -> Result<()> {
    // Optional read-only acceptance check for the developer's current local session.
    // This data is never passed to the browser fixture.
    if let Ok(id) = env::var("CODEXPRO_CHECK_LOCAL_THREAD") {
        let file = crate::platform::app_file()?;
        let active = crate::platform::existing(&file)?.context("无法识别正在运行的官方应用")?;
        crate::platform::verify_package(&active.process)?;
        let home = env::var_os("CODEX_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(env::var_os("USERPROFILE").unwrap()).join(".codex")
            });
        let reading = Source::default().read(&home, &id);
        ensure!(
            reading.used.is_some() && reading.window.is_some() && reading.cache.is_some(),
            "无法读取会话用量"
        );
        eprintln!(
            "Verified running package and thread stats, window {:?}, session {:?}, ttft {:?} ms, speed {:?} tok/s, cache {:?}% (single call: {})",
            reading.window,
            reading.session,
            reading.ttft_ms,
            reading.speed,
            reading.cache,
            reading.one
        );
    }
    let target = env::current_dir()?.join("target");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let dir = target.join(format!("render-{}-{stamp}", std::process::id()));
    fs::create_dir(&dir)?;
    let _fixture = FixtureDir(dir.clone());
    prepare(&dir)?;
    let path = dir.join("codexpro-fixture.html");
    fs::write(&path, include_str!("../qa/fixture.html"))?;
    let port = TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port();
    let chrome = env::var_os("CODEXPRO_TEST_CHROME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| r"C:\Program Files\Google\Chrome\Application\chrome.exe".into());
    let mut browser = Browser(
        Command::new(&chrome)
            .args([
                "--headless=new",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-extensions",
                "--disable-sync",
                "--disable-component-update",
                "--window-size=740,350",
                "--remote-debugging-address=127.0.0.1",
            ])
            .arg(format!("--user-data-dir={}", dir.join("profile").display()))
            .arg(format!("--remote-debugging-port={port}"))
            .arg(&path)
            .creation_flags(0x08000000)
            .spawn()?,
    );
    let pid = browser.0.id();
    let process = Handle(unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )?
    });
    let mut app = App { port, pid, process };
    let start = Instant::now();
    let id = loop {
        if app.owns(None)
            && let Some(id) = pages(&app)?.into_iter().next()
        {
            break id;
        }
        ensure!(start.elapsed().as_secs() < 12, "本地样例页面未就绪");
        std::thread::sleep(Duration::from_millis(150));
    };
    app.pid = std::process::id();
    ensure!(!app.owns(None) && connect(&app).is_err());
    app.pid = pid;
    ensure!(
        !main_page("https://other.invalid")
            && !main_page("app://-/index.html?initialRoute=%2Favatar-overlay")
    );
    let mut p = Page::open(&app, &id)?;
    p.tick(&dir)?;
    ensure!(
        p.thread == FIRST
            && p.previous["reading"]["speed"] == 126.0
            && p.previous["reading"]["whole_turn"] == false
            && p.previous["reading"]["session"]["tokens"] == 17573350
            && p.previous["reading"]["ttft_ms"] == 2348
            && p.previous["reading"]["one"] == false,
        "snapshot={}",
        p.previous
    );
    let a = text(&mut p)?;
    ensure!(
        a.contains("126 tok/s")
            && a.contains("90.0%")
            && a.contains("21%")
            && a.contains("2.35s")
            && a.contains("17.57M")
            && a.contains("17,573,350"),
        "{a}"
    );
    for (name, width) in [("dark", 740), ("light", 320)] {
        p.call(
            "Emulation.setDeviceMetricsOverride",
            json!({"width":width,"height":176,"deviceScaleFactor":2,"mobile":false}),
        )?;
        if name == "light" {
            p.eval("document.body.className='light'")?;
        }
        let pic = p.call("Page.captureScreenshot", json!({"format":"png"}))?;
        fs::write(
            dir.join(format!("{name}.png")),
            STANDARD.decode(pic["data"].as_str().unwrap())?,
        )?;
    }
    p.eval(&format!("document.querySelector('section').setAttribute('data-response-annotation-conversation','{FIRST}');document.querySelector('main').firstElementChild.setAttribute('data-above-composer-conversation-id','')"))?;
    p.tick(&dir)?;
    ensure!(p.previous.is_null() && !text(&mut p)?.contains("CodexPro 用量"));
    p.eval(&format!("document.querySelector('section').removeAttribute('data-response-annotation-conversation');document.querySelector('main').firstElementChild.setAttribute('data-above-composer-conversation-id','{SECOND}')"))?;
    p.tick(&dir)?;
    ensure!(
        p.thread == SECOND
            && !text(&mut p)?.contains("90.0%")
            && p.previous["reading"]["ttft_ms"].is_null()
            && p.previous["reading"]["session"].is_null()
    );
    let file = dir.join("sessions").join(format!("rollout-{SECOND}.jsonl"));
    let mut f = fs::OpenOptions::new().append(true).open(&file)?;
    let update = token(10, 650);
    write!(f, "{}{}", token(1, 200), &update[..30])?;
    f.flush()?;
    std::thread::sleep(Duration::from_millis(100));
    p.tick(&dir)?;
    ensure!(
        p.previous["reading"]["speed"].is_null() && p.previous["reading"]["used"] == 82000,
        "incomplete line snapshot {}",
        p.previous
    );
    write!(f, "{}", &update[30..])?;
    drop(f);
    std::thread::sleep(Duration::from_millis(100));
    p.tick(&dir)?;
    ensure!(text(&mut p)?.contains("50 tok/s"));
    let mut f = fs::OpenOptions::new().append(true).open(&file)?;
    let next = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"next"}});
    writeln!(f, "{}{}", completed(SECOND, 350), next)?;
    f.flush()?;
    p.tick(&dir)?;
    ensure!(
        p.previous["reading"]["previous_turn"] == true
            && p.previous["reading"]["session"]["tokens"] == 17572440
            && p.previous["reading"]["cache"].is_null()
            && p.previous["reading"]["used"] == 82000
            && text(&mut p)?.contains("350ms")
    );
    let record = json!({"type":"token_usage_record","payload":{"thread_id":SECOND,"turn_id":"next",
        "thread_token_usage":{"total_tokens":18100200},"turn_token_usage":{"input_tokens":1000,"cached_input_tokens":750,"output_tokens":300}}});
    // A lower model total can follow the thread snapshot for the same call.
    write!(
        f,
        "{record}\n{record}\n{}{}{}",
        token(12, 900),
        completed("next", 1020),
        completed(SECOND, 9100)
    )?;
    drop(f);
    p.tick(&dir)?;
    ensure!(
        p.previous["reading"]["previous_turn"] == false
            && p.previous["reading"]["session"]["tokens"] == 18100200
            && p.previous["reading"]["cache"] == 75.0
            && p.previous["reading"]["ttft_ms"] == 1020
            && p.previous["reading"]["speed"] == 30.0
            && p.previous["reading"]["whole_turn"] == true
            && text(&mut p)?.contains("本轮平均输出速度 30 tok/s")
    );
    p.eval("const x=document.querySelector('main');x.querySelector('[data-codexpro]').remove();x.replaceWith(x.cloneNode(true));true")?;
    p.tick(&dir)?;
    ensure!(p.eval("document.querySelectorAll('[data-codexpro]').length")? == 1);
    // This time clone the marker too. A count of one alone could be an empty div.
    p.eval("document.querySelector('main').replaceWith(document.querySelector('main').cloneNode(true));true")?;
    p.tick(&dir)?;
    let rebuilt = text(&mut p)?;
    ensure!(
        rebuilt.matches("CodexPro 用量").count() == 1
            && rebuilt.contains("18.1M")
            && rebuilt.contains("75.0%")
            && rebuilt.contains("1.02s")
    );
    p.eval("globalThis.codexPro.stop()")?;
    ensure!(p.eval("document.querySelectorAll('[data-codexpro]').length")? == 0);
    // Keep the browser alive without a matching page beyond the old 5s exit
    // threshold. The controller observes the UI but never reinjects the bar.
    let url = p.eval("location.href")?;
    p.eval("const stale=document.createElement('div');stale.dataset.codexpro='usage';document.querySelector('main').append(stale);true")?;
    let mut away = None;
    let mut returned = None;
    let mut recovered = false;
    let deadline = Instant::now() + Duration::from_secs(22);
    monitor(&app, &dir, None, |ms| {
        if Instant::now() >= deadline {
            return true;
        }
        if ms == 0 {
            return false;
        }
        let ui = text(&mut p).unwrap_or_default();
        if away.is_none() && ui.contains("18.1M") {
            assert_eq!(ui.matches("CodexPro 用量").count(), 1);
            p.call("Page.navigate", json!({"url":"about:blank"}))
                .unwrap();
            away = Some(Instant::now());
        } else if returned.is_none() && away.is_some_and(|t| t.elapsed().as_secs() >= 7) {
            assert!(!ui.contains("CodexPro 用量"));
            p.call("Page.navigate", json!({"url":url})).unwrap();
            returned = Some(Instant::now());
        } else if returned.is_some() && ui.contains("126 tok/s") {
            assert_eq!(ui.matches("CodexPro 用量").count(), 1);
            assert!(
                ui.contains("90.0%")
                    && ui.contains("21%")
                    && ui.contains("2.35s")
                    && ui.contains("17.57M")
            );
            recovered = true;
            return true;
        }
        std::thread::sleep(Duration::from_millis(ms.into()));
        false
    })?;
    ensure!(
        recovered && app.alive() && !text(&mut p)?.contains("CodexPro 用量"),
        "recovery failed: away={away:?}, returned={returned:?}, recovered={recovered}"
    );
    let _ = p.call("Browser.close", json!({}));
    for _ in 0..20 {
        if browser.0.try_wait()?.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Exercise the private transport with a disposable, non-elevated browser only.
    let app_path = crate::platform::app_file()?;
    let _alias = crate::admin::alias(&app_path)?;
    let flags = format!(
        "--headless=new --disable-extensions --disable-background-networking --no-first-run --no-default-browser-check --disable-sync --disable-component-update --user-data-dir=\"{}\" \"{}\"",
        dir.join("pipe-profile").display(),
        path.display()
    );
    let (child, pipes) = crate::admin::spawn(&chrome, &dir, &flags)?;
    ensure!(crate::platform::elevated(child.process.0)? == crate::platform::is_admin()?);
    let link = Private::connect(pipes);
    let guard = Guard::acquire()?.context("测试实例冲突")?;
    ensure!(Guard::acquire()?.is_none());
    for click in (0..4)
        .map(|_| std::thread::spawn(|| Guard::acquire().map(|g| g.is_none())))
        .collect::<Vec<_>>()
    {
        ensure!(click.join().unwrap()?);
    }
    let started = Instant::now();
    // Target metadata can precede the actual document navigation. Mirror the
    // production attach loop without relaxing the main-frame identity check.
    let mut page = loop {
        let attempt = target_ids(&child, Some(&link))
            .and_then(|ids| ids.into_iter().next().context("私有管道没有发现测试窗口"))
            .and_then(|id| Page::private(&link, &id));
        match attempt {
            Ok(page) => break page,
            Err(error) if !child.alive() || started.elapsed().as_secs() >= 12 => return Err(error),
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    page.tick(&dir)?;
    let a = text(&mut page)?;
    ensure!(
        a.contains("126 tok/s")
            && a.contains("90.0%")
            && a.contains("21%")
            && a.contains("2.35s")
            && a.contains("17.57M"),
        "{a}"
    );
    crate::platform::stop_worker(false)?;
    ensure!(guard.stopping(&child, 0));
    page.close();
    ensure!(page.eval("document.querySelectorAll('[data-codexpro]').length")? == 0);
    drop(page);
    Guard::resume_private()?;
    ensure!(!guard.stopping(&child, 0) && guard.wait_for_resume(&child));
    let id = target_ids(&child, Some(&link))?
        .into_iter()
        .next()
        .context("暂停后测试窗口丢失")?;
    let mut resumed = Page::private(&link, &id)?;
    resumed.tick(&dir)?;
    ensure!(text(&mut resumed)?.contains("17.57M"));
    resumed.close();
    drop(resumed);
    let _ = link.borrow_mut().call(None, "Browser.close", json!({}));
    ensure!(guard.stopping(&child, 5000) && !child.alive());
    eprintln!(
        "Private pipe + alias + inherited child token verified (admin={})",
        crate::platform::is_admin()?
    );
    Ok(())
}

#[test]
fn private_pipe_skips_oversized_frame() -> Result<()> {
    let path = env::current_dir()?
        .join("target")
        .join(format!("oversize-{}.bin", std::process::id()));
    let mut data = fs::File::create_new(&path)?;
    let block = [b'x'; 16384];
    for _ in 0..513 {
        data.write_all(&block)?;
    }
    data.write_all(b"\0{\"id\":1,\"result\":{\"ok\":true}}\0")?;
    drop(data);
    let link = Private::connect(crate::admin::Pipes {
        input: fs::File::open(&path)?,
        output: fs::File::create("NUL")?,
    });
    let reply = link
        .borrow_mut()
        .call(None, "Target.getTargets", json!({}))?;
    fs::remove_file(path)?;
    ensure!(reply["ok"] == true);
    Ok(())
}
