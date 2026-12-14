use crate::{
    platform::{App, Guard},
    usage::{Source, valid_id},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};

const BAR: &str = include_str!("bar.js");
const WAIT: Duration = Duration::from_millis(850);

pub struct Private {
    writer: File,
    responses: mpsc::Receiver<Value>,
    seq: u64,
}
type Link = Rc<RefCell<Private>>;
impl Private {
    pub fn connect(mut pipes: crate::admin::Pipes) -> Link {
        let (tx, responses) = mpsc::sync_channel(8);
        std::thread::spawn(move || {
            let mut block = [0u8; 16384];
            let mut data = Vec::new();
            let mut skipping = false;
            while let Ok(n) = pipes.input.read(&mut block) {
                if n == 0 {
                    return;
                }
                for chunk in block[..n].split_inclusive(|&v| v == 0) {
                    // Discard only the oversized frame. Dropping the reader
                    // would permanently break this client's private pipe.
                    if skipping || data.len() + chunk.len() > 8 * 1024 * 1024 {
                        data.clear();
                        skipping = chunk.last() != Some(&0);
                        continue;
                    }
                    data.extend_from_slice(chunk);
                    if chunk.last() == Some(&0) {
                        data.pop();
                        if let Ok(msg) = serde_json::from_slice::<Value>(&data)
                            && msg.get("id").is_some()
                            && tx.send(msg).is_err()
                        {
                            return;
                        }
                        data.clear();
                    }
                }
            }
        });
        Rc::new(RefCell::new(Self {
            writer: pipes.output,
            responses,
            seq: 0,
        }))
    }
    fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let mut msg = json!({"id":self.seq,"method":method,"params":params});
        if let Some(id) = session {
            msg["sessionId"] = json!(id)
        }
        let mut data = serde_json::to_vec(&msg)?;
        data.push(0);
        self.writer.write_all(&data)?;
        let deadline = Instant::now() + WAIT;
        while let Ok(mut reply) = self
            .responses
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if reply["id"] == self.seq {
                ensure!(reply.get("error").is_none(), "私有页面通信失败");
                return Ok(reply["result"].take());
            }
        }
        bail!("等待私有页面响应超时")
    }
    fn pages(&mut self) -> Result<Vec<String>> {
        let result = self.call(None, "Target.getTargets", json!({}))?;
        let items = result["targetInfos"]
            .as_array()
            .context("无法读取窗口列表")?;
        Ok(page_ids(items, "targetId"))
    }
}

fn connect(app: &App) -> Result<TcpStream> {
    let addr = SocketAddr::from(([127, 0, 0, 1], app.port));
    let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(300))?;
    stream.set_write_timeout(Some(WAIT))?;
    stream.set_read_timeout(Some(WAIT))?;
    stream.set_nodelay(true)?;
    ensure!(
        app.owns(Some(stream.local_addr()?.port())),
        "窗口连接无法核实。"
    );
    Ok(stream)
}
fn main_page(url: &str) -> bool {
    #[cfg(test)]
    if url.starts_with("file:///") && url.ends_with("/codexpro-fixture.html") {
        return true;
    }
    let l = url.to_ascii_lowercase();
    l.split(['?', '#']).next() == Some("app://-/index.html")
        && ![
            "quick-chat",
            "avatar-overlay",
            "detached-window",
            "notification-overlay",
            "prewarm",
        ]
        .iter()
        .any(|s| l.contains(s))
}

#[cfg(test)]
#[path = "accept.rs"]
mod accept;
fn pages(app: &App) -> Result<Vec<String>> {
    let mut conn = connect(app)?;
    write!(
        conn,
        "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        app.port
    )?;
    let mut buf = vec![];
    let mut block = [0; 8192];
    let start = Instant::now();
    loop {
        let size = conn.read(&mut block)?;
        if size == 0 {
            break;
        }
        buf.extend_from_slice(&block[..size]);
        ensure!(buf.len() < 2 * 1024 * 1024 && start.elapsed() < WAIT);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&buf[..pos])?;
            if let Some(len) = headers.lines().find_map(|l| {
                l.to_lowercase()
                    .strip_prefix("content-length:")?
                    .trim()
                    .parse::<usize>()
                    .ok()
            }) && buf.len() - pos - 4 >= len
            {
                break;
            }
        }
    }
    let (_, body) = std::str::from_utf8(&buf)?
        .split_once("\r\n\r\n")
        .context("页面信息不完整")?;
    let entries: Vec<Value> = serde_json::from_str(body)?;
    Ok(page_ids(&entries, "id"))
}
fn page_ids(entries: &[Value], field: &str) -> Vec<String> {
    entries
        .iter()
        .filter(|t| t["type"] == "page" && t["url"].as_str().is_some_and(main_page))
        .filter_map(|t| t[field].as_str())
        .filter(|s| {
            !s.is_empty() && s.len() <= 128 && s.bytes().all(|v| v.is_ascii_hexdigit() || v == b'-')
        })
        .take(8)
        .map(String::from)
        .collect()
}

enum Channel {
    Socket(Box<WebSocket<TcpStream>>),
    Private(Link, String),
}
struct Page {
    channel: Channel,
    seq: u64,
    world: i64,
    thread: String,
    source: Source,
    previous: Value,
}
impl Page {
    fn open(app: &App, target: &str) -> Result<Self> {
        let conn = connect(app)?;
        let url = format!("ws://127.0.0.1:{}/devtools/page/{target}", app.port);
        let (ws, _) =
            tungstenite::client(url, conn).map_err(|_| anyhow::anyhow!("页面连接失败"))?;
        Self::attach(Channel::Socket(Box::new(ws)))
    }
    fn private(link: &Link, target: &str) -> Result<Self> {
        let reply = link.borrow_mut().call(
            None,
            "Target.attachToTarget",
            json!({"targetId":target,"flatten":true}),
        )?;
        let session = reply["sessionId"].as_str().context("窗口连接失败")?;
        Self::attach(Channel::Private(link.clone(), session.to_owned()))
    }
    fn attach(channel: Channel) -> Result<Self> {
        let mut p = Self {
            channel,
            seq: 0,
            world: 0,
            thread: String::new(),
            source: Source::default(),
            previous: Value::Null,
        };
        let info = p.call("Page.getFrameTree", json!({}))?;
        let frame = &info["frameTree"]["frame"];
        ensure!(
            frame["url"].as_str().is_some_and(main_page),
            "窗口与官方主页面不符"
        );
        let world = p.call(
            "Page.createIsolatedWorld",
            json!({"frameId":frame["id"],"worldName":"CodexPro.Usage"}),
        )?;
        p.world = world["executionContextId"]
            .as_i64()
            .context("无法创建独立界面环境")?;
        ensure!(p.eval(BAR)? == true);
        Ok(p)
    }
    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        let ws = match &mut self.channel {
            Channel::Private(link, session) => {
                return link.borrow_mut().call(Some(session), method, params);
            }
            Channel::Socket(ws) => ws,
        };
        ws.send(Message::text(
            json!({"id":self.seq,"method":method,"params":params}).to_string(),
        ))?;
        let start = Instant::now();
        while start.elapsed() < WAIT {
            match ws.read()? {
                Message::Text(t) => {
                    let mut msg: Value = serde_json::from_str(&t)?;
                    if msg["id"] == self.seq {
                        ensure!(msg.get("error").is_none(), "页面已切换或连接失效");
                        return Ok(msg["result"].take());
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        bail!("等待页面响应超时")
    }
    fn eval(&mut self, script: &str) -> Result<Value> {
        let mut reply = self.call(
            "Runtime.evaluate",
            json!({
                "expression":script,"contextId":self.world,"returnByValue":true,"silent":true
            }),
        )?;
        ensure!(reply.get("exceptionDetails").is_none(), "界面组件不可用");
        Ok(reply["result"]["value"].take())
    }
    fn tick(&mut self, home: &Path) -> Result<()> {
        let snapshot = self.eval("globalThis.codexPro.current()")?;
        let Some(id) = snapshot["id"].as_str().filter(|s| valid_id(s)) else {
            self.previous = Value::Null;
            return Ok(());
        };
        if id != self.thread {
            self.thread = id.into();
            self.source = Source::default();
        }
        let state = json!({"id":id,"revision":snapshot["revision"].as_u64(),"reading":self.source.read(home,id)});
        if state != self.previous {
            let applied = self.eval(&format!("globalThis.codexPro.update({state})"))?;
            self.previous = if applied == true { state } else { Value::Null };
        }
        Ok(())
    }
    fn close(&mut self) {
        let _ = self.eval("globalThis.codexPro?.stop()");
        if let Channel::Socket(ws) = &mut self.channel {
            let _ = ws.close(None);
        }
    }
}
impl Drop for Page {
    fn drop(&mut self) {
        if let Channel::Private(link, session) = &self.channel {
            let _ = link.borrow_mut().call(
                None,
                "Target.detachFromTarget",
                json!({"sessionId":session}),
            );
        }
    }
}

pub fn manage(app: &App, guard: &Guard, home: &Path, private: Option<&Link>) -> Result<()> {
    monitor(app, home, private, |ms| guard.stopping(app, ms))
}

fn monitor(
    app: &App,
    home: &Path,
    private: Option<&Link>,
    mut stopping: impl FnMut(u32) -> bool,
) -> Result<()> {
    let mut active = HashMap::<String, Page>::new();
    let started = Instant::now();
    let mut connected = false;
    let mut refresh = None;
    let mut retry_ms = 250;
    let mut warned = false;
    crate::status("monitor started");
    // The official process can outlive all its windows and renderer targets.
    // Keep its original handle and transport across tray hides and page reloads.
    while app.alive() && !stopping(0) {
        let was_active = !active.is_empty();
        if (active.is_empty() || refresh.is_none_or(|t: Instant| t.elapsed().as_secs() >= 5))
            && let Ok(ids) = target_ids(app, private)
        {
            refresh = Some(Instant::now());
            active.retain(|key, page| {
                if ids.contains(key) {
                    true
                } else {
                    page.close();
                    false
                }
            });
            for key in ids {
                if !active.contains_key(&key)
                    && let Ok(page) = match private {
                        Some(link) => Page::private(link, &key),
                        None => Page::open(app, &key),
                    }
                {
                    active.insert(key, page);
                }
            }
        }
        active.retain(|_, page| page.tick(home).is_ok());
        let delay = if active.is_empty() {
            if was_active {
                crate::status("page unavailable, retrying");
            }
            if !connected && !warned && started.elapsed() >= Duration::from_secs(15) {
                warned = true;
                crate::status("initial connection delayed");
                std::thread::spawn(|| {
                    crate::platform::notify(
                        "暂未连接到 ChatGPT 主窗口。状态栏会在后台继续尝试连接，可正常使用原窗口。",
                    );
                });
            }
            let delay = retry_ms;
            retry_ms = (retry_ms * 2).min(if connected || warned { 5000 } else { 1000 });
            delay
        } else {
            if !was_active {
                crate::status(if connected {
                    "page reconnected"
                } else {
                    "page connected"
                });
            }
            connected = true;
            retry_ms = 250;
            1200
        };
        if stopping(delay) {
            break;
        }
    }
    crate::status(if app.alive() {
        "stop requested"
    } else {
        "client exited"
    });
    for page in active.values_mut() {
        page.close()
    }
    if private.is_some() && !connected && !app.alive() {
        bail!("ChatGPT 在确认管理员窗口前退出，请先检查是否存在其他正在运行的实例。")
    }
    Ok(())
}
fn target_ids(app: &App, private: Option<&Link>) -> Result<Vec<String>> {
    if let Some(link) = private {
        return link.borrow_mut().pages();
    }
    ensure!(app.owns(None));
    pages(app)
}
