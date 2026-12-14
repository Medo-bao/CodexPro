use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_OBJECT_0},
        Storage::FileSystem::*,
        System::Threading::WaitForSingleObject,
    },
    core::HSTRING,
};

const BLOCK: u64 = 512 * 1024;
const CAP: u64 = 8 * 1024 * 1024;

// Skip the embedded final message even when it exceeds the normal event size limit.
#[derive(Deserialize)]
struct Completion<'a> {
    r#type: &'a str,
    #[serde(borrow)]
    payload: CompletionInfo<'a>,
}

#[derive(Deserialize)]
struct CompletionInfo<'a> {
    r#type: &'a str,
    turn_id: &'a str,
    time_to_first_token_ms: Option<u64>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Totals {
    pub tokens: u64,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
}

#[derive(Default, Serialize, Clone, Debug, PartialEq)]
pub struct Reading {
    pub speed: Option<f64>,
    pub session: Option<Totals>,
    pub ttft_ms: Option<u64>,
    pub previous_turn: bool,
    pub cache: Option<f64>,
    pub one: bool,
    pub used: Option<u64>,
    pub window: Option<u64>,
}

pub fn valid_id(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn find(home: &Path, id: &str) -> Option<PathBuf> {
    if !valid_id(id) {
        return None;
    }
    let roots: Vec<_> = ["sessions", "archived_sessions"]
        .iter()
        .filter_map(|d| home.join(d).canonicalize().ok())
        .collect();
    let suffix = format!("-{id}.jsonl");
    let check = |p: PathBuf| -> Option<PathBuf> {
        let p = p.canonicalize().ok()?;
        let name = p.file_name()?.to_str()?;
        (name.starts_with("rollout-")
            && name.ends_with(&suffix)
            && roots.iter().any(|r| p.starts_with(r)))
        .then_some(p)
    };
    // Use a short read-only query. Never keep the app's database locked between updates.
    for name in ["state_5.sqlite", "sqlite/codex.db"] {
        let file = home.join(name);
        if !file.is_file() {
            continue;
        }
        if let Ok(db) = Connection::open_with_flags(
            file,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = db.busy_timeout(Duration::from_millis(30));
            if let Ok(p) = db.query_row("SELECT rollout_path FROM threads WHERE id=?1", [id], |r| {
                r.get::<_, String>(0)
            }) && let Some(path) = check(PathBuf::from(p))
            {
                return Some(path);
            }
        }
    }
    // A new thread may not have reached SQLite yet. Local UUIDv7 encodes its creation time.
    let prefix = id[..13].replace('-', "");
    let date = DateTime::<Utc>::from_timestamp_millis(i64::from_str_radix(&prefix, 16).ok()?)?;
    for day in [0, 1, -1] {
        let dir = home.join("sessions").join(
            (date + chrono::Duration::days(day))
                .format("%Y/%m/%d")
                .to_string(),
        );
        if let Ok(files) = fs::read_dir(dir) {
            for entry in files.flatten().take(4096) {
                if entry.file_name().to_string_lossy().ends_with(&suffix)
                    && let Some(p) = check(entry.path())
                {
                    return Some(p);
                }
            }
        }
    }
    None
}

#[derive(Default)]
struct Stats {
    turn: Option<String>,
    has_thread_total: bool,
    has_turn_cache: bool,
    last_total: Option<(u64, u64)>,
    last: Option<(i64, u64)>,
    input: u64,
    cached: u64,
    output: u64,
    elapsed: u64,
    result: Reading,
}
impl Stats {
    fn remember_totals(&mut self, usage: &Value, thread_total: bool) {
        // The model's running total can reset independently of the thread total.
        if self.has_thread_total && !thread_total {
            return;
        }
        if let Some(tokens) = usage["total_tokens"].as_u64() {
            self.has_thread_total = thread_total;
            self.result.session = Some(Totals {
                tokens,
                input: usage["input_tokens"].as_u64(),
                output: usage["output_tokens"].as_u64(),
                cached: usage["cached_input_tokens"].as_u64(),
            });
        }
    }

    fn consume(&mut self, line: &[u8], thread: &str) {
        // Ignore tool output, messages, images, etc. Nothing from them is logged or retained.
        let Ok(line) = std::str::from_utf8(line) else {
            return;
        };
        if line.contains("\"task_complete\"")
            && let Ok(event) = serde_json::from_str::<Completion>(line)
            && event.r#type == "event_msg"
            && event.payload.r#type == "task_complete"
        {
            if self
                .turn
                .as_deref()
                .is_none_or(|current| current == event.payload.turn_id)
            {
                self.result.ttft_ms = event.payload.time_to_first_token_ms;
                self.result.previous_turn = false;
            }
            return;
        }
        if line.len() > 128 * 1024 {
            return;
        }
        if ![
            "\"token_count\"",
            "\"turn_context\"",
            "\"task_started\"",
            "\"token_usage_record\"",
        ]
        .iter()
        .any(|key| line.contains(key))
        {
            return;
        }
        let Ok(e) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let p = &e["payload"];
        let ty = match e["type"].as_str() {
            Some("token_usage_record") => {
                if p["thread_id"].as_str() == Some(thread) {
                    self.remember_totals(&p["thread_token_usage"], true);
                    let usage = &p["turn_token_usage"];
                    if let Some(turn) = self.turn.as_deref()
                        && p["turn_id"].as_str() == Some(turn)
                        && let Some(input) = usage["input_tokens"].as_u64().filter(|n| *n > 0)
                        && let Some(cached) = usage["cached_input_tokens"].as_u64()
                        && cached <= input
                    {
                        self.has_turn_cache = true;
                        self.result.cache = Some(cached as f64 * 100.0 / input as f64);
                        self.result.one = false;
                    }
                }
                return;
            }
            Some("turn_context") => "turn_context",
            Some("event_msg") => p["type"].as_str().unwrap_or_default(),
            _ => return,
        };
        if matches!(ty, "turn_context" | "task_started") {
            if let Some(t) = p["turn_id"].as_str().filter(|s| !s.is_empty())
                && self.turn.as_deref() != Some(t)
            {
                *self = Self {
                    turn: Some(t.into()),
                    last_total: self.last_total,
                    has_thread_total: self.has_thread_total,
                    result: Reading {
                        session: self.result.session.take(),
                        used: self.result.used,
                        window: self.result.window,
                        ttft_ms: self.result.ttft_ms,
                        previous_turn: self.result.ttft_ms.is_some(),
                        ..Reading::default()
                    },
                    ..Self::default()
                };
            }
            return;
        }
        if ty != "token_count" {
            return;
        }
        let i = &p["info"];
        let l = &i["last_token_usage"];
        let all = &i["total_token_usage"];
        self.remember_totals(all, false);
        let Some(used) = l["total_tokens"].as_u64().filter(|n| *n > 0) else {
            return;
        };
        let key = all["total_tokens"]
            .as_u64()
            .zip(all["output_tokens"].as_u64());
        if key.is_some() && key == self.last_total {
            return;
        }
        self.last_total = key;
        self.result.used = Some(used);
        self.result.window = i["model_context_window"].as_u64().filter(|n| *n > 0);
        if !self.has_turn_cache {
            self.result.one = self.turn.is_none();
            if self.result.one {
                self.input = 0;
                self.cached = 0;
            }
            if let (Some(input), Some(cached)) = (
                l["input_tokens"].as_u64(),
                l["cached_input_tokens"].as_u64(),
            ) && cached <= input
            {
                self.input = self.input.saturating_add(input);
                self.cached = self.cached.saturating_add(cached);
            }
            self.result.cache =
                (self.input > 0).then(|| self.cached as f64 * 100.0 / self.input as f64);
        }
        if self.turn.is_some()
            && let Some(out) = all["output_tokens"].as_u64()
            && let Some(t) = e["timestamp"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        {
            let now = t.timestamp_millis();
            if let Some((old, prior)) = self.last
                && out > prior
                && (500..=120000).contains(&(now - old))
            {
                self.elapsed += (now - old) as u64;
                self.output = self.output.saturating_add(out - prior);
                self.result.speed = Some(self.output as f64 * 1000.0 / self.elapsed as f64);
            }
            self.last = Some((now, out));
        }
    }
}

// Keep the start of an incomplete line as the next read offset. Never retain its content.
#[derive(Default)]
struct Tail {
    pos: u64,
    len: u64,
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    stats: Stats,
}
impl Tail {
    fn refresh(&mut self, path: &Path, thread: &str) -> std::io::Result<()> {
        let mut f = File::open(path)?;
        let meta = f.metadata()?;
        let n = meta.len();
        let created = meta.created().ok();
        let modified = meta.modified().ok();
        if self.len == n && created == self.created && modified == self.modified {
            return Ok(());
        }
        let reset = self.pos == 0
            || n <= self.len
            || n.saturating_sub(self.pos) > CAP
            || created != self.created;
        let mut span = BLOCK;
        loop {
            let start = if reset {
                n.saturating_sub(span)
            } else {
                self.pos
            };
            let mut buf = vec![0; (n - start) as usize];
            f.seek(SeekFrom::Start(start))?;
            f.read_exact(&mut buf)?;
            if reset {
                self.stats = Stats::default()
            }
            let mut cursor = 0;
            if reset && start != 0 {
                cursor = buf
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(buf.len(), |v| v + 1);
            }
            while let Some(size) = buf[cursor..].iter().position(|b| *b == b'\n') {
                self.stats.consume(&buf[cursor..cursor + size], thread);
                cursor += size + 1;
            }
            if reset
                && start > 0
                && span < CAP
                && (self.stats.turn.is_none()
                    || self.stats.result.ttft_ms.is_none()
                    || self.stats.result.session.is_none())
            {
                span = (span * 4).min(CAP);
                continue;
            }
            self.pos = start + cursor as u64;
            self.len = n;
            self.created = created;
            self.modified = modified;
            return Ok(());
        }
    }
}

struct Watch(HANDLE);
impl Watch {
    fn new(file: &Path) -> Option<Self> {
        let directory = HSTRING::from(file.parent()?.as_os_str());
        unsafe {
            FindFirstChangeNotificationW(
                &directory,
                false,
                FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_FILE_NAME,
            )
            .ok()
            .map(Self)
        }
    }
    fn fired(&self) -> bool {
        unsafe {
            if WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 {
                let _ = FindNextChangeNotification(self.0);
                return true;
            }
        }
        false
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            let _ = FindCloseChangeNotification(self.0);
        }
    }
}

#[derive(Default)]
pub struct Source {
    path: Option<PathBuf>,
    watch: Option<Watch>,
    tail: Tail,
    checked: Option<Instant>,
    changed: Option<Instant>,
}
impl Source {
    pub fn read(&mut self, home: &Path, id: &str) -> Reading {
        let active = self.changed.is_none_or(|at| at.elapsed().as_secs() < 120);
        // A writer holding the file open can defer Win32 change notifications. The
        // active UI tick (1.2s) checks the size directly; only throttle idle files.
        if !active
            && self.checked.is_some_and(|at| at.elapsed().as_secs() < 5)
            && !self.watch.as_ref().is_some_and(Watch::fired)
        {
            return self.tail.stats.result.clone();
        }
        self.checked = Some(Instant::now());
        if self.path.is_none() {
            self.path = find(home, id);
            self.watch = self.path.as_deref().and_then(Watch::new);
        }
        if let Some(p) = self.path.as_deref() {
            let n = self.tail.len;
            if self.tail.refresh(p, id).is_err() {
                self.path = None;
                self.watch = None;
                self.tail = Tail::default();
            } else if n != self.tail.len {
                self.changed = Some(Instant::now())
            }
        }
        self.tail.stats.result.clone()
    }
}
