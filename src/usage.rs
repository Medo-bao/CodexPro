use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION, HANDLE, WAIT_OBJECT_0, WIN32_ERROR,
        },
        Storage::FileSystem::*,
        System::Threading::WaitForSingleObject,
    },
    core::HSTRING,
};

const BLOCK: u64 = 512 * 1024;
const CAP: u64 = 8 * 1024 * 1024;
const EVENT_LIMIT: usize = 128 * 1024;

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
    duration_ms: Option<u64>,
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
    pub whole_turn: bool,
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

// A resumed thread may use <thread>_<session>. The session suffix alone
// never identifies the thread, even when it happens to match another ID.
fn rollout_name(name: &str, id: &str) -> bool {
    let name = name.strip_suffix(".zst").unwrap_or(name);
    let Some(stem) = name
        .strip_prefix("rollout-")
        .and_then(|s| s.strip_suffix(".jsonl"))
    else {
        return false;
    };
    let base = match stem.split_once('_') {
        Some((base, session)) if valid_id(session) => base,
        Some(_) => return false,
        None => stem,
    };
    base.strip_suffix(id)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('-'))
}

fn find(home: &Path, id: &str, current: Option<&Path>) -> Option<PathBuf> {
    if !valid_id(id) {
        return None;
    }
    let roots: Vec<_> = ["sessions", "archived_sessions"]
        .iter()
        .filter_map(|d| home.join(d).canonicalize().ok())
        .collect();
    let check = |p: PathBuf| -> Option<PathBuf> {
        // Codex may compress an inactive recording but leave the original
        // JSONL path in SQLite. Prefer the plain file once writing resumes.
        let p = if p.extension().is_some_and(|ext| ext == "zst") && p.with_extension("").is_file() {
            p.with_extension("")
        } else {
            p
        };
        let p = match p.canonicalize() {
            Ok(path) => path,
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && p.extension().is_some_and(|ext| ext == "jsonl") =>
            {
                p.with_extension("jsonl.zst").canonicalize().ok()?
            }
            _ => return None,
        };
        let name = p.file_name()?.to_str()?;
        (rollout_name(name, id) && roots.iter().any(|r| p.starts_with(r))).then_some(p)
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
    // A busy index must not roll a resumed thread back to its creation day.
    let mut newest = current.and_then(|p| check(p.to_owned()));
    for day in [0, 1, -1] {
        let dir = home.join("sessions").join(
            (date + chrono::Duration::days(day))
                .format("%Y/%m/%d")
                .to_string(),
        );
        if let Ok(files) = fs::read_dir(dir) {
            for entry in files.flatten().take(4096) {
                if rollout_name(&entry.file_name().to_string_lossy(), id)
                    && let Some(p) = check(entry.path())
                    && newest
                        .as_ref()
                        .is_none_or(|old| p.file_name() > old.file_name())
                {
                    // Rollout filenames start with the local recording timestamp.
                    newest = Some(p);
                }
            }
        }
    }
    newest
}

#[derive(Default)]
struct Stats {
    turn: Option<String>,
    inferred_turn: bool,
    has_thread_total: bool,
    has_turn_cache: bool,
    turn_output: Option<u64>,
    sampled_output: u64,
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
                if let Some(ms) = event.payload.time_to_first_token_ms {
                    self.result.ttft_ms = Some(ms);
                    self.result.previous_turn = false;
                }
                // A single model call has no adjacent samples. Its output
                // includes reasoning before the first visible token, so use
                // the full duration, never duration minus TTFT.
                let tokens = self.turn_output.unwrap_or(self.sampled_output);
                if self.result.speed.is_none()
                    && self.turn.as_deref() == Some(event.payload.turn_id)
                    && tokens > 0
                    && let Some(ms) = event.payload.duration_ms.filter(|&n| n > 0)
                {
                    self.result.speed = Some(tokens as f64 * 1000.0 / ms as f64);
                    self.result.whole_turn = true;
                }
            }
            return;
        }
        if line.len() > EVENT_LIMIT {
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
                    // Image-heavy turns can start before the bounded tail.
                    // Use the thread's own usage record to anchor later samples.
                    if self.turn.is_none()
                        && let Some(turn) = p["turn_id"].as_str().filter(|t| !t.is_empty())
                    {
                        self.turn = Some(turn.to_owned());
                        self.inferred_turn = true;
                    }
                    let usage = &p["turn_token_usage"];
                    if self.turn.is_none() || p["turn_id"].as_str() != self.turn.as_deref() {
                        return;
                    }
                    self.turn_output = usage["output_tokens"].as_u64();
                    if let Some(input) = usage["input_tokens"].as_u64().filter(|n| *n > 0)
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
                    // Codex can repeat turn_context after compaction. Only
                    // task_started proves that all samples are in the tail.
                    inferred_turn: ty == "turn_context",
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
        // A repeated sample can still carry a changed context capacity.
        self.result.used = Some(used);
        self.result.window = i["model_context_window"].as_u64().filter(|n| *n > 0);
        if key.is_some() && key == self.last_total {
            return;
        }
        self.last_total = key;
        // Older recordings have only per-call counts. A partial tail cannot
        // supply the numerator for an average over the entire turn.
        if self.turn.is_some()
            && !self.inferred_turn
            && key.is_some()
            && let Some(tokens) = l["output_tokens"].as_u64()
        {
            self.sampled_output = self.sampled_output.saturating_add(tokens);
        }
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
                self.result.whole_turn = false;
            }
            self.last = Some((now, out));
        }
    }
}

// Compressed recordings are immutable snapshots. Decode only the selected
// thread, in bounded batches, without unpacking a file or blocking UI polling.
struct Archive {
    reader: BufReader<zstd::Decoder<'static, BufReader<File>>>,
    stats: Stats,
    skipping: bool,
}
impl Archive {
    fn open(file: File) -> std::io::Result<Self> {
        let mut decoder = zstd::Decoder::new(file)?;
        decoder.window_log_max(23)?;
        Ok(Self {
            reader: BufReader::with_capacity(64 * 1024, decoder),
            stats: Stats::default(),
            skipping: false,
        })
    }

    fn poll(&mut self, thread: &str) -> std::io::Result<bool> {
        let start = Instant::now();
        let mut line = Vec::new();
        let mut bytes = 0;
        loop {
            line.clear();
            let n = self
                .reader
                .by_ref()
                .take(EVENT_LIMIT as u64 + 1)
                .read_until(b'\n', &mut line)?;
            if n == 0 {
                return Ok(true);
            }
            // A completion can embed a long final message before the timings.
            // Give it the plain reader's limit without buffering large images.
            if !self.skipping
                && n > EVENT_LIMIT
                && !line.ends_with(b"\n")
                && line
                    .split(|&b| b == b'"')
                    .any(|key| key == b"task_complete" || key == b"last_agent_message")
            {
                self.reader
                    .by_ref()
                    .take(CAP - n as u64)
                    .read_until(b'\n', &mut line)?;
            }
            let complete = line.last() == Some(&b'\n');
            if complete && !self.skipping {
                self.stats.consume(&line[..line.len() - 1], thread);
            }
            self.skipping = !complete;
            bytes += line.len();
            if bytes >= 2 * CAP as usize || start.elapsed() >= Duration::from_millis(30) {
                return Ok(false);
            }
        }
    }
}

// Keep the start of an incomplete line as the next read offset. Never retain its content.
#[derive(Default)]
struct Tail {
    pos: u64,
    len: u64,
    skipping: bool,
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    stats: Stats,
    archive: Option<Box<Archive>>,
}
impl Tail {
    fn refresh(&mut self, path: &Path, thread: &str) -> std::io::Result<()> {
        let mut f = File::open(path)?;
        let meta = f.metadata()?;
        let n = meta.len();
        let created = meta.created().ok();
        let modified = meta.modified().ok();
        let unchanged = self.len == n && created == self.created && modified == self.modified;
        if path.extension().is_some_and(|ext| ext == "zst") {
            if !unchanged {
                self.stats = Stats::default();
                self.archive = None;
                self.len = n;
                self.created = created;
                self.modified = modified;
                self.archive = Some(Box::new(Archive::open(f)?));
            }
            // Never show an older turn from a partially decoded archive.
            if let Some(mut archive) = self.archive.take() {
                match archive.poll(thread) {
                    Ok(true) => self.stats = archive.stats,
                    Ok(false) => self.archive = Some(archive),
                    Err(_) => crate::status("invalid compressed recording"),
                }
            }
            return Ok(());
        }
        if unchanged {
            return Ok(());
        }
        // A large image or compaction can add more than CAP between two
        // polls. Drain the append in chunks without dropping the live turn.
        let reset = self.len == 0 || n <= self.len || created != self.created;
        let end = if reset { n } else { n.min(self.pos + CAP) };
        let mut span = BLOCK;
        loop {
            let start = if reset {
                n.saturating_sub(span)
            } else {
                self.pos
            };
            // Include the preceding byte on a cold read so an event starting
            // exactly at the boundary is not skipped.
            let offset = if reset {
                start.saturating_sub(1)
            } else {
                start
            };
            let mut buf = vec![0; (end - offset) as usize];
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(&mut buf)?;
            if reset {
                self.stats = Stats::default();
                self.skipping = start != 0;
            }
            let mut cursor = 0;
            while let Some(size) = buf[cursor..].iter().position(|b| *b == b'\n') {
                if !self.skipping {
                    self.stats.consume(&buf[cursor..cursor + size], thread);
                }
                self.skipping = false;
                cursor += size + 1;
            }
            if reset
                && start > 0
                && span < CAP
                && (self.stats.turn.is_none()
                    || self.stats.inferred_turn
                    || self.stats.result.ttft_ms.is_none()
                    || self.stats.result.session.is_none())
            {
                span = (span * 4).min(CAP);
                continue;
            }
            // Keep an incomplete event for the next poll. If an entire
            // chunk has no newline, skip the oversized line until it ends.
            if self.skipping || (cursor == 0 && buf.len() as u64 >= CAP) {
                self.skipping = true;
                cursor = buf.len();
            }
            self.pos = offset + cursor as u64;
            self.len = end;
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
    resolved: Option<Instant>,
    watch: Option<Watch>,
    tail: Tail,
    checked: Option<Instant>,
    changed: Option<Instant>,
    busy: bool,
}
impl Source {
    pub fn read(&mut self, home: &Path, id: &str) -> Reading {
        let active = self.changed.is_none_or(|at| at.elapsed().as_secs() < 120);
        // A writer holding the file open can defer Win32 change notifications. The
        // active UI tick (1.2s) checks the size directly; only throttle idle files.
        if !active
            && !self.busy
            && self.tail.archive.is_none()
            && self.checked.is_some_and(|at| at.elapsed().as_secs() < 5)
            && !self.watch.as_ref().is_some_and(Watch::fired)
        {
            return self.tail.stats.result.clone();
        }
        self.checked = Some(Instant::now());
        // The previous file may remain readable after the index moves to a
        // new recording. Do not keep its offset or stats across that change.
        if self.resolved.is_none_or(|at| at.elapsed().as_secs() >= 5) {
            self.resolved = Some(Instant::now());
            if let Some(path) = find(home, id, self.path.as_deref())
                && self.path.as_ref() != Some(&path)
            {
                self.watch = Watch::new(&path);
                self.path = Some(path);
                self.tail = Tail::default();
                self.changed = None;
                self.busy = false;
            }
        }
        if let Some(p) = self.path.as_deref() {
            let n = self.tail.len;
            if let Err(err) = self.tail.refresh(p, id) {
                let code = err.raw_os_error().map(|v| WIN32_ERROR(v as u32));
                if matches!(code, Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)) {
                    // Keep the offset across a writer's temporary lock. Only
                    // bridge one missed poll with the last verified reading.
                    if self.busy {
                        return Reading::default();
                    }
                    self.busy = true;
                    return self.tail.stats.result.clone();
                }
                self.path = None;
                self.watch = None;
                self.tail = Tail::default();
                self.resolved = None;
            } else if n != self.tail.len {
                self.changed = Some(Instant::now())
            }
            self.busy = false;
        }
        self.tail.stats.result.clone()
    }
}

#[test]
fn live_turn_survives_locked_file_and_large_append() -> anyhow::Result<()> {
    use serde_json::json;
    use std::{io::Write, os::windows::fs::OpenOptionsExt};

    let id = "019abc01-0123-7123-8123-000000000001";
    let home = std::env::current_dir()?.join("target");
    let path = home.join(format!("usage-{}.jsonl", std::process::id()));
    let mut file = File::create_new(&path)?;
    let start = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"a"}});
    let sample = json!({"timestamp":"2026-12-01T00:00:01Z","type":"event_msg","payload":{
        "type":"token_count","info":{"model_context_window":10000,
        "last_token_usage":{"input_tokens":1000,"cached_input_tokens":900,"output_tokens":120,"total_tokens":1120},
        "total_token_usage":{"output_tokens":220,"total_tokens":2120}}}});
    writeln!(file, "{start}\n{sample}\n{sample}")?;
    drop(file);
    let mut source = Source {
        path: Some(path.clone()),
        resolved: Some(Instant::now()),
        ..Source::default()
    };
    let first = source.read(&home, id);
    assert_eq!(first.cache, Some(90.0));
    assert_eq!(first.speed, None);
    let mut writer = fs::OpenOptions::new()
        .write(true)
        .share_mode(0)
        .open(&path)?;
    assert_eq!(source.read(&home, id), first);
    assert_eq!(source.read(&home, id), Reading::default());
    writer.seek(SeekFrom::End(CAP as i64 + 1024))?;
    let finish = json!({"type":"event_msg","payload":{"type":"task_complete",
        "turn_id":"a","duration_ms":4000,"time_to_first_token_ms":500}});
    writeln!(writer, "\n{finish}")?;
    drop(writer);
    assert_eq!(source.read(&home, id), first);
    let last = source.read(&home, id);
    fs::remove_file(path)?;
    assert_eq!(last.cache, first.cache);
    assert_eq!(last.session, first.session);
    assert_eq!(last.used, Some(1120));
    assert_eq!(last.ttft_ms, Some(500));
    assert_eq!(last.speed, Some(30.0));
    assert!(last.whole_turn);
    Ok(())
}

#[test]
fn resumed_thread_switches_files_and_recovers_long_turn() -> anyhow::Result<()> {
    use serde_json::json;
    use std::io::Write;

    let id = "019abc01-0123-7123-8123-000000000001";
    let session = "019abc01-0123-7123-8123-000000000002";
    let home = std::env::current_dir()?
        .join("target")
        .join(format!("resume-{}", std::process::id()));
    let day = DateTime::<Utc>::from_timestamp_millis(0x019abc010123).unwrap();
    let dir = home
        .join("sessions")
        .join(day.format("%Y/%m/%d").to_string());
    fs::create_dir(&home)?;
    fs::create_dir_all(&dir)?;
    let old = dir.join(format!("rollout-2026-01-01T10-00-00-{id}.jsonl"));
    let new = dir.join(format!("rollout-2026-01-01T11-00-00-{id}_{session}.jsonl"));
    assert!(!rollout_name(
        new.file_name().unwrap().to_str().unwrap(),
        session
    ));
    assert!(!rollout_name(&format!("rollout-{id}_bad.jsonl"), id));
    let start = json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"long"}});
    fs::write(&old, format!("{start}\n"))?;
    let mut source = Source::default();
    assert!(source.read(&home, id).speed.is_none());
    assert_eq!(source.path, Some(old.canonicalize()?));

    let mut file = File::create_new(&new)?;
    writeln!(file, "{start}")?;
    // Force the actual turn start out of the 8 MiB read window.
    file.seek(SeekFrom::Start(CAP + 1024))?;
    writeln!(file)?;
    let usage = json!({"type":"token_usage_record","payload":{
        "thread_id":id,"turn_id":"long","turn_token_usage":{"input_tokens":1000,"cached_input_tokens":996},
        "thread_token_usage":{"total_tokens":10000}
    }});
    writeln!(file, "{usage}")?;
    for (sec, out) in [(10, 100), (20, 130)] {
        let sample = json!({"timestamp":format!("2026-01-01T11:00:{sec}Z"),"type":"event_msg",
            "payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":1000,
            "input_tokens":950,"cached_input_tokens":100},"total_token_usage":{
            "total_tokens":950+out,"output_tokens":out}}}});
        writeln!(file, "{sample}")?;
    }
    drop(file);
    assert_eq!(find(&home, id, None), Some(new.canonicalize()?));
    let db_path = home.join("state_5.sqlite");
    let db = Connection::open(&db_path)?;
    db.execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY,rollout_path TEXT);")?;
    db.execute(
        "INSERT INTO threads VALUES(?,?)",
        [id, new.to_str().unwrap()],
    )?;
    source.resolved = Some(Instant::now() - Duration::from_secs(6));
    let reading = source.read(&home, id);
    assert_eq!(reading.speed, Some(3.0));
    assert_eq!(reading.cache, Some(99.6));
    assert!(!reading.one);
    assert_eq!(reading.session.unwrap().tokens, 10000);
    // A repeated context at the start of the last block must not hide
    // earlier samples from the same turn on a cold read.
    let mut file = fs::OpenOptions::new().append(true).open(&new)?;
    writeln!(file, "{}", " ".repeat(BLOCK as usize))?;
    writeln!(
        file,
        "{}",
        json!({"type":"turn_context","payload":{"turn_id":"long"}})
    )?;
    writeln!(file, "{usage}")?;
    writeln!(
        file,
        "{}",
        json!({"type":"event_msg","payload":{
            "type":"task_complete","turn_id":"long","time_to_first_token_ms":1234,
            "last_agent_message":"长".repeat(EVENT_LIMIT / 2)
        }})
    )?;
    drop(file);
    let cold = Source::default().read(&home, id);
    assert_eq!(cold.ttft_ms, Some(1234));
    assert_eq!(cold.speed, Some(3.0));
    // The index can lag compression, and the plain file can reappear on resume.
    let compressed = new.with_extension("jsonl.zst");
    fs::write(&compressed, zstd::encode_all(File::open(&new)?, 1)?)?;
    fs::remove_file(&new)?;
    source.resolved = None;
    let mut restored = source.read(&home, id);
    assert_eq!(source.path, Some(compressed.canonicalize()?));
    while source.tail.archive.is_some() {
        assert_eq!(restored, Reading::default());
        restored = source.read(&home, id);
    }
    assert_eq!(restored.speed, Some(3.0));
    assert_eq!(restored.cache, Some(99.6));
    assert_eq!(restored, cold);
    fs::write(&new, format!("{start}\n"))?;
    source.resolved = None;
    assert_eq!(source.read(&home, id), Reading::default());
    assert_eq!(source.path, Some(new.canonicalize()?));
    drop(source);
    drop(db);
    fs::remove_file(compressed)?;
    fs::remove_file(old)?;
    fs::remove_file(new)?;
    fs::remove_file(db_path)?;
    for folder in dir.ancestors().take_while(|d| d.starts_with(&home)) {
        fs::remove_dir(folder)?;
    }
    Ok(())
}
