//! Port of AgentActivityMonitor.cs, made incremental. An open app is not an active agent;
//! a started turn without its matching completion is. Activity older than 10 minutes
//! (by the journal's own "timestamp" fields) is stale.
//!
//! Per root, the 24 most recently touched `*.jsonl` files (by max(modified, created)) are
//! considered, exactly like the C# original. What changed is the cost:
//! - the directory walk keeps only a bounded top-24 heap instead of sorting every file;
//! - files whose last write is older than the stale window are never opened (their events
//!   cannot be newer than the write);
//! - each file is replayed once, then only the bytes appended since the last poll are read.
//!
//! NTFS directory entries (what `DirEntry::metadata` returns on Windows) can lag behind
//! the file while a writer keeps its handle open (Codex does). So the cheap directory data
//! only nominates candidates; the final top-24, length and staleness use `fs::metadata`,
//! like the C# `FileInfo`. Files from the previous top-24 stay candidates, so a session
//! file held open for hours is not lost because its directory entry stopped updating.

use std::collections::{BinaryHeap, HashMap};
use std::cmp::Reverse;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::marker::PhantomData;
use std::os::windows::fs::FileTypeExt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const TOP_FILES: usize = 24;
const STALE_AFTER: Duration = Duration::from_secs(10 * 60);
const STALE_AFTER_NANOS: i128 = STALE_AFTER.as_nanos() as i128;
/// Read size bounds. Few, large reads matter for the first replay (per-call filesystem
/// filter overhead is high on Windows); polls usually read a few KB, so the buffer is
/// sized to the expected delta and a large one is released after the poll.
const CHUNK_MIN: usize = 8 * 1024;
const CHUNK_MAX: usize = 256 * 1024;
/// A line buffer that grew past this (one huge journal line) is released after the poll.
const LINE_KEEP: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Provider {
    Codex,
    Claude,
}

/// Result of replaying lines: the C# `active` flag and max parsed "timestamp" (Unix ns).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Replay {
    active: bool,
    last_event: Option<i128>,
}

#[derive(Debug)]
struct FileState {
    created: Option<SystemTime>,
    /// Bytes seen at the last read (EOF position). Same length next poll: nothing to read.
    len: u64,
    /// End of the last terminated line. Bytes after it (an unterminated tail) are re-read
    /// when the file grows, so a partially written line is never marked consumed.
    offset: u64,
    /// State after every terminated line before `offset`.
    committed: Replay,
    /// `committed` plus the unterminated tail line if it already parses (C# `ReadLine`
    /// returns a final line without a newline too).
    current: Replay,
}

struct Root {
    dir: PathBuf,
    provider: Provider,
    /// Accurate top-24 of the previous poll (kept as candidates, see module docs).
    tracked: Vec<PathBuf>,
    /// Only ever holds files in `tracked`, so it is bounded by TOP_FILES.
    cache: HashMap<PathBuf, FileState>,
}

struct Candidate {
    key: SystemTime,
    len: u64,
    created: Option<SystemTime>,
    path: PathBuf,
}

/// Buffers reused across polls.
#[derive(Default)]
struct Scratch {
    stack: Vec<PathBuf>,
    heap: BinaryHeap<Reverse<(SystemTime, PathBuf)>>,
    paths: Vec<PathBuf>,
    candidates: Vec<Candidate>,
    chunk: Vec<u8>,
    line: Vec<u8>,
}

pub struct AgentMonitor {
    codex: Root,
    claude: Root,
    scratch: Scratch,
}

impl Default for AgentMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentMonitor {
    /// Roots: %USERPROFILE%\.codex\sessions and %USERPROFILE%\.claude\projects.
    pub fn new() -> Self {
        let home = crate::win::home_dir();
        Self::with_roots(home.join(".codex").join("sessions"), home.join(".claude").join("projects"))
    }

    pub fn with_roots(codex_root: PathBuf, claude_root: PathBuf) -> Self {
        Self {
            codex: Root::new(codex_root, Provider::Codex),
            claude: Root::new(claude_root, Provider::Claude),
            scratch: Scratch::default(),
        }
    }

    /// "Codex + Claude", "Codex", "Claude" or None.
    pub fn detect(&mut self) -> Option<&'static str> {
        self.detect_at(SystemTime::now())
    }

    pub(crate) fn detect_at(&mut self, now: SystemTime) -> Option<&'static str> {
        let codex = self.codex.poll(&mut self.scratch, now);
        let claude = self.claude.poll(&mut self.scratch, now);
        if self.scratch.line.capacity() > LINE_KEEP {
            self.scratch.line = Vec::new();
        }
        if self.scratch.chunk.capacity() > CHUNK_MIN {
            self.scratch.chunk = Vec::new();
        }
        match (codex, claude) {
            (true, true) => Some("Codex + Claude"),
            (true, false) => Some("Codex"),
            (false, true) => Some("Claude"),
            (false, false) => None,
        }
    }
}

impl Root {
    fn new(dir: PathBuf, provider: Provider) -> Self {
        Self { dir, provider, tracked: Vec::new(), cache: HashMap::new() }
    }

    fn poll(&mut self, s: &mut Scratch, now: SystemTime) -> bool {
        self.select(s);
        let Scratch { candidates, chunk, line, .. } = s;
        let mut any = false;
        for c in candidates.iter() {
            // No short-circuit: keeping every fresh file's offset current keeps reads small.
            any |= self.file_active(c, chunk, line, now);
        }
        let tracked = &self.tracked;
        self.cache.retain(|path, _| tracked.contains(path));
        any
    }

    /// Fills `s.candidates` (and `self.tracked`) with this root's accurate top-24.
    fn select(&mut self, s: &mut Scratch) {
        s.heap.clear();
        s.stack.clear();
        s.stack.push(self.dir.clone());
        while let Some(dir) = s.stack.pop() {
            // Unreadable or vanished directories are skipped (C# gave up on the whole root).
            let Ok(entries) = fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_dir() {
                    s.stack.push(entry.path());
                    continue;
                }
                // Directory symlinks/junctions are not followed (no cycles); file links count.
                if kind.is_symlink_dir() || !is_jsonl(entry.file_name().as_encoded_bytes()) {
                    continue;
                }
                // Free on Windows: comes from the directory listing, no extra syscall.
                let Ok(meta) = entry.metadata() else { continue };
                let key = file_key(&meta);
                if s.heap.len() < TOP_FILES {
                    s.heap.push(Reverse((key, entry.path())));
                } else if s.heap.peek().is_some_and(|Reverse((min, _))| key > *min) {
                    s.heap.pop();
                    s.heap.push(Reverse((key, entry.path())));
                }
            }
        }

        s.paths.clear();
        s.paths.extend(s.heap.drain().map(|Reverse((_, path))| path));
        for path in self.tracked.drain(..) {
            if !s.paths.contains(&path) {
                s.paths.push(path);
            }
        }
        s.candidates.clear();
        for path in s.paths.drain(..) {
            // Accurate even while a writer holds the file open (unlike the directory entry).
            let Ok(meta) = fs::metadata(&path) else { continue };
            if !meta.is_file() {
                continue;
            }
            s.candidates.push(Candidate {
                key: file_key(&meta),
                len: meta.len(),
                created: meta.created().ok(),
                path,
            });
        }
        s.candidates.sort_unstable_by(|a, b| b.key.cmp(&a.key).then_with(|| a.path.cmp(&b.path)));
        s.candidates.truncate(TOP_FILES);
        self.tracked.extend(s.candidates.iter().map(|c| c.path.clone()));
    }

    fn file_active(&mut self, c: &Candidate, chunk: &mut Vec<u8>, line: &mut Vec<u8>, now: SystemTime) -> bool {
        // Events are written before the file's last write, so a file last touched more
        // than 10 minutes ago cannot hold a fresh event: skip it without opening it.
        if now.duration_since(c.key).is_ok_and(|age| age >= STALE_AFTER) {
            return false;
        }
        let cached = self.cache.get(&c.path).filter(|st| st.created == c.created);
        if !cached.is_some_and(|st| st.len == c.len) {
            // Grew: continue from the last complete line. Shrank or replaced: start over.
            let resume = cached.filter(|st| c.len > st.len).map(|st| (st.offset, st.committed));
            let (offset, committed) = resume.unwrap_or_default();
            let mut read = read_lines(self.provider, c, offset, committed, chunk, line);
            if matches!(read, Ok(None)) {
                // The byte before the saved offset is no longer a line end: rewritten file.
                read = read_lines(self.provider, c, 0, Replay::default(), chunk, line);
            }
            match read {
                Ok(Some(state)) => {
                    self.cache.insert(c.path.clone(), state);
                }
                // Like C#: an unreadable file counts as inactive and keeps its old snapshot.
                Ok(None) | Err(_) => return false,
            }
        }
        let Some(state) = self.cache.get(&c.path) else { return false };
        let now = unix_nanos(now);
        state.current.active && state.current.last_event.is_some_and(|t| now - t < STALE_AFTER_NANOS)
    }
}

/// Replays the lines of `meta.path` from `offset` (which must follow a line end), starting from
/// `committed`. Returns `Ok(None)` if `offset` no longer sits on a line boundary.
fn read_lines(
    provider: Provider,
    meta: &Candidate,
    offset: u64,
    committed: Replay,
    chunk: &mut Vec<u8>,
    line: &mut Vec<u8>,
) -> io::Result<Option<FileState>> {
    let want = usize::try_from(meta.len.saturating_sub(offset) + 1).unwrap_or(CHUNK_MAX);
    let want = want.clamp(CHUNK_MIN, CHUNK_MAX);
    if chunk.len() < want {
        chunk.resize(want, 0);
    }
    // FILE_SHARE_READ | WRITE | DELETE, so the agent keeps writing undisturbed.
    let mut file = File::open(&meta.path)?;
    // Re-read the byte before `offset` to confirm it is still a line end.
    let mut pos = offset.saturating_sub(1);
    file.seek(SeekFrom::Start(pos))?;
    let mut check_boundary = offset > 0;
    let mut state = committed;
    let mut done = offset;
    line.clear();
    loop {
        let n = match file.read(chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let base = pos;
        pos += n as u64;
        let buf = &chunk[..n];
        let mut i = 0;
        if check_boundary {
            check_boundary = false;
            if !is_eol(buf[0]) {
                return Ok(None);
            }
            i = 1;
        }
        while let Some(j) = buf[i..].iter().position(|&b| is_eol(b)) {
            let end = i + j;
            if line.is_empty() {
                apply_line(provider, &buf[i..end], done == 0, &mut state);
            } else {
                line.extend_from_slice(&buf[i..end]);
                apply_line(provider, line, done == 0, &mut state);
                line.clear();
            }
            i = end + 1;
            done = base + i as u64;
        }
        line.extend_from_slice(&buf[i..]);
    }
    if check_boundary {
        return Ok(None); // Shorter than `offset` now.
    }
    let mut current = state;
    if !line.is_empty() {
        apply_line(provider, line, done == 0, &mut current);
        line.clear();
    }
    Ok(Some(FileState { created: meta.created, len: pos, offset: done, committed: state, current }))
}

/// One journal line, with the C# rules. Unparseable lines (e.g. half-written) are skipped.
fn apply_line(provider: Provider, mut bytes: &[u8], at_file_start: bool, state: &mut Replay) {
    if at_file_start {
        bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes); // StreamReader drops the BOM
    }
    if bytes.is_empty() {
        return;
    }
    let Ok(Lenient(record)) = serde_json::from_slice::<Lenient<Record>>(bytes) else { return };
    if let Some(t) = record.timestamp
        && state.last_event.is_none_or(|last| t > last)
    {
        state.last_event = Some(t);
    }
    match provider {
        Provider::Codex => {
            if record.kind == Kind::EventMsg {
                match record.payload {
                    PayloadKind::TaskStarted => state.active = true,
                    PayloadKind::TaskEnded => state.active = false,
                    PayloadKind::Other => {}
                }
            }
        }
        Provider::Claude => match record.kind {
            Kind::User if record.message.prompt => state.active = true,
            Kind::Assistant => match record.message.end_turn {
                Some(true) => state.active = false,
                // Any other stop_reason, JSON null included (C# null != "end_turn").
                Some(false) => state.active = true,
                None => {}
            },
            _ => {}
        },
    }
}

fn is_eol(b: u8) -> bool {
    b == b'\n' || b == b'\r' // StreamReader.ReadLine splits on \n, \r and \r\n
}

fn is_jsonl(name: &[u8]) -> bool {
    name.len() >= 6 && name[name.len() - 6..].eq_ignore_ascii_case(b".jsonl")
}

fn file_key(meta: &Metadata) -> SystemTime {
    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
    meta.created().map_or(modified, |created| created.max(modified))
}

fn unix_nanos(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

// ---- Borrowing, allocation-free JSON extraction -------------------------------------
//
// Each line is walked once by serde_json; only the fields the rules read are captured and
// everything else is skipped with `IgnoredAny`. Any JSON value is accepted where C# would
// throw on a wrong kind (e.g. a numeric "type"), which simply counts as "no match".

/// Lenient view of a JSON value: strings, objects and arrays go to the hooks, anything
/// else (and an absent hook) yields `Default`.
trait FromJson: Default {
    fn from_json_str(_: &str) -> Self {
        Self::default()
    }
    fn from_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Self::default())
    }
    fn from_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Self::default())
    }
}

struct Lenient<T>(T);

impl<'de, T: FromJson> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(LenientVisitor(PhantomData)).map(Lenient)
    }
}

struct LenientVisitor<T>(PhantomData<T>);

impl<'de, T: FromJson> Visitor<'de> for LenientVisitor<T> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_str<E>(self, v: &str) -> Result<T, E> {
        Ok(T::from_json_str(v))
    }
    fn visit_bool<E>(self, _: bool) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_i64<E>(self, _: i64) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_u64<E>(self, _: u64) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_f64<E>(self, _: f64) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_unit<E>(self) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_none<E>(self) -> Result<T, E> {
        Ok(T::default())
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
        T::from_map(map)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<T, A::Error> {
        T::from_seq(seq)
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Key {
    Timestamp,
    Type,
    Payload,
    Message,
    StopReason,
    Content,
    #[default]
    Other,
}

impl FromJson for Key {
    fn from_json_str(s: &str) -> Self {
        match s {
            "timestamp" => Key::Timestamp,
            "type" => Key::Type,
            "payload" => Key::Payload,
            "message" => Key::Message,
            "stop_reason" => Key::StopReason,
            "content" => Key::Content,
            _ => Key::Other,
        }
    }
}

/// Walks an object; `on` handles keys it wants (and must consume their value), the rest
/// are skipped. Duplicate keys: the last one wins, as with JsonElement.TryGetProperty.
fn walk_map<'de, A, F>(mut map: A, mut on: F) -> Result<(), A::Error>
where
    A: MapAccess<'de>,
    F: FnMut(Key, &mut A) -> Result<bool, A::Error>,
{
    while let Some(Lenient(key)) = map.next_key::<Lenient<Key>>()? {
        if !on(key, &mut map)? {
            map.next_value::<IgnoredAny>()?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Record {
    timestamp: Option<i128>,
    kind: Kind,
    payload: PayloadKind,
    message: Message,
}

impl FromJson for Record {
    fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Self, A::Error> {
        let mut r = Record::default();
        walk_map(map, |key, map| {
            match key {
                Key::Timestamp => r.timestamp = map.next_value::<Lenient<Timestamp>>()?.0.0,
                Key::Type => r.kind = map.next_value::<Lenient<Kind>>()?.0,
                Key::Payload => r.payload = map.next_value::<Lenient<Payload>>()?.0.0,
                Key::Message => r.message = map.next_value::<Lenient<Message>>()?.0,
                _ => return Ok(false),
            }
            Ok(true)
        })?;
        Ok(r)
    }
}

#[derive(Default)]
struct Timestamp(Option<i128>);

impl FromJson for Timestamp {
    fn from_json_str(s: &str) -> Self {
        Timestamp(OffsetDateTime::parse(s, &Rfc3339).ok().map(|t| t.unix_timestamp_nanos()))
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    EventMsg,
    User,
    Assistant,
    #[default]
    Other,
}

impl FromJson for Kind {
    fn from_json_str(s: &str) -> Self {
        match s {
            "event_msg" => Kind::EventMsg,
            "user" => Kind::User,
            "assistant" => Kind::Assistant,
            _ => Kind::Other,
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum PayloadKind {
    TaskStarted,
    TaskEnded,
    #[default]
    Other,
}

impl FromJson for PayloadKind {
    fn from_json_str(s: &str) -> Self {
        match s {
            "task_started" => PayloadKind::TaskStarted,
            "task_complete" | "turn_aborted" => PayloadKind::TaskEnded,
            _ => PayloadKind::Other,
        }
    }
}

/// `payload.type`.
#[derive(Default)]
struct Payload(PayloadKind);

impl FromJson for Payload {
    fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Self, A::Error> {
        let mut kind = PayloadKind::Other;
        walk_map(map, |key, map| {
            if key != Key::Type {
                return Ok(false);
            }
            kind = map.next_value::<Lenient<PayloadKind>>()?.0;
            Ok(true)
        })?;
        Ok(Payload(kind))
    }
}

#[derive(Default)]
struct Message {
    /// `Some(is "end_turn")` when `stop_reason` is present (any value, null included).
    end_turn: Option<bool>,
    /// C# IsPrompt: content is a string, or an array with an object whose "type" isn't
    /// "tool_result".
    prompt: bool,
}

impl FromJson for Message {
    fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Self, A::Error> {
        let mut m = Message::default();
        walk_map(map, |key, map| {
            match key {
                Key::StopReason => m.end_turn = Some(map.next_value::<Lenient<EndTurn>>()?.0.0),
                Key::Content => m.prompt = map.next_value::<Lenient<Content>>()?.0.0,
                _ => return Ok(false),
            }
            Ok(true)
        })?;
        Ok(m)
    }
}

#[derive(Default)]
struct EndTurn(bool);

impl FromJson for EndTurn {
    fn from_json_str(s: &str) -> Self {
        EndTurn(s == "end_turn")
    }
}

#[derive(Default)]
struct Content(bool);

impl FromJson for Content {
    fn from_json_str(_: &str) -> Self {
        Content(true)
    }
    fn from_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<Self, A::Error> {
        let mut any = false;
        while let Some(Lenient(ContentItem(prompt))) = seq.next_element::<Lenient<ContentItem>>()? {
            any |= prompt;
        }
        Ok(Content(any))
    }
}

/// An array item counts when it is an object with a "type" that isn't "tool_result".
#[derive(Default)]
struct ContentItem(bool);

impl FromJson for ContentItem {
    fn from_map<'de, A: MapAccess<'de>>(map: A) -> Result<Self, A::Error> {
        let mut prompt = false;
        walk_map(map, |key, map| {
            if key != Key::Type {
                return Ok(false);
            }
            prompt = map.next_value::<Lenient<NotToolResult>>()?.0.0;
            Ok(true)
        })?;
        Ok(ContentItem(prompt))
    }
}

/// A present "type" value: null (C# GetString() == null) or another string counts.
struct NotToolResult(bool);

impl Default for NotToolResult {
    fn default() -> Self {
        NotToolResult(true)
    }
}

impl FromJson for NotToolResult {
    fn from_json_str(s: &str) -> Self {
        NotToolResult(s != "tool_result")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{FileTimes, OpenOptions};
    use std::io::Write;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempRoots(PathBuf);

    impl TempRoots {
        fn new(tag: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "lidless-agents-{}-{}-{}",
                std::process::id(),
                tag,
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("codex")).unwrap();
            fs::create_dir_all(dir.join("claude")).unwrap();
            Self(dir)
        }
        fn codex(&self, name: &str) -> PathBuf {
            self.0.join("codex").join(name)
        }
        fn claude(&self, name: &str) -> PathBuf {
            self.0.join("claude").join(name)
        }
        fn monitor(&self) -> AgentMonitor {
            AgentMonitor::with_roots(self.0.join("codex"), self.0.join("claude"))
        }
    }

    impl Drop for TempRoots {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// RFC 3339 UTC timestamp `minutes_ago` before the real clock.
    fn ts(minutes_ago: i64) -> String {
        let t = OffsetDateTime::now_utc() - time::Duration::minutes(minutes_ago);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            t.year(),
            t.month() as u8,
            t.day(),
            t.hour(),
            t.minute(),
            t.second(),
            t.millisecond()
        )
    }

    fn codex_event(kind: &str, ts: &str) -> String {
        format!("{{\"timestamp\":\"{ts}\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"{kind}\",\"turn_id\":\"t1\"}}}}\n")
    }

    fn claude_prompt(ts: &str) -> String {
        format!("{{\"parentUuid\":null,\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}},\"uuid\":\"u1\",\"timestamp\":\"{ts}\"}}\n")
    }

    fn claude_tool_result(ts: &str) -> String {
        format!(
            "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":[{{\"tool_use_id\":\"toolu_1\",\"type\":\"tool_result\",\"content\":\"ok\"}}]}},\"timestamp\":\"{ts}\"}}\n"
        )
    }

    /// `stop` is a JSON literal, e.g. `"\"end_turn\""` or `"null"`.
    fn claude_assistant(stop: &str, ts: &str) -> String {
        format!(
            "{{\"type\":\"assistant\",\"message\":{{\"id\":\"msg_1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"done {{\\\"type\\\":\\\"user\\\"}}\"}}],\"stop_reason\":{stop},\"usage\":{{\"input_tokens\":3}}}},\"timestamp\":\"{ts}\"}}\n"
        )
    }

    fn write(path: &Path, text: &str) {
        fs::write(path, text).unwrap();
    }

    fn append(path: &Path, text: &str) {
        OpenOptions::new().append(true).open(path).unwrap().write_all(text.as_bytes()).unwrap();
    }

    /// Sets both created and modified, so ranking does not depend on clock granularity.
    fn set_age(path: &Path, secs_ago: u64) {
        use std::os::windows::fs::FileTimesExt;
        let t = SystemTime::now() - Duration::from_secs(secs_ago);
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(FileTimes::new().set_modified(t).set_created(t)).unwrap();
    }

    fn detect(m: &mut AgentMonitor) -> Option<&'static str> {
        m.detect_at(SystemTime::now())
    }

    #[test]
    fn codex_turn_lifecycle() {
        let roots = TempRoots::new("codex");
        let file = roots.codex("rollout.jsonl");
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), None, "no files");

        write(&file, &format!("{{\"timestamp\":\"{}\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"s\"}}}}\n", ts(0)));
        assert_eq!(detect(&mut m), None, "an open session is not a turn");
        append(&file, &codex_event("task_started", &ts(0)));
        assert_eq!(detect(&mut m), Some("Codex"));
        append(&file, &codex_event("agent_message", &ts(0)));
        assert_eq!(detect(&mut m), Some("Codex"));
        append(&file, &codex_event("task_complete", &ts(0)));
        assert_eq!(detect(&mut m), None);
        append(&file, &codex_event("task_started", &ts(0)));
        assert_eq!(detect(&mut m), Some("Codex"));
        append(&file, &codex_event("turn_aborted", &ts(0)));
        assert_eq!(detect(&mut m), None);
        // Claude-shaped lines don't count in the Codex root.
        append(&file, &claude_prompt(&ts(0)));
        assert_eq!(detect(&mut m), None);
    }

    #[test]
    fn codex_aborted_from_fresh_monitor() {
        let roots = TempRoots::new("abort");
        let file = roots.codex("rollout.jsonl");
        write(&file, &(codex_event("task_started", &ts(1)) + &codex_event("turn_aborted", &ts(0))));
        assert_eq!(detect(&mut roots.monitor()), None);
    }

    #[test]
    fn claude_rules() {
        let roots = TempRoots::new("claude");
        let file = roots.claude("session.jsonl");
        let mut m = roots.monitor();

        write(&file, &claude_prompt(&ts(0)));
        assert_eq!(detect(&mut m), Some("Claude"), "user prompt starts a turn");
        append(&file, &claude_assistant("\"tool_use\"", &ts(0)));
        assert_eq!(detect(&mut m), Some("Claude"), "tool_use keeps it active");
        append(&file, &claude_tool_result(&ts(0)));
        assert_eq!(detect(&mut m), Some("Claude"));
        append(&file, &claude_assistant("\"end_turn\"", &ts(0)));
        assert_eq!(detect(&mut m), None, "end_turn ends it");
        append(&file, &claude_tool_result(&ts(0)));
        assert_eq!(detect(&mut m), None, "a tool_result alone is not a prompt");
        // Streaming assistant chunks without stop_reason change nothing.
        append(&file, &format!("{{\"type\":\"assistant\",\"message\":{{\"content\":[]}},\"timestamp\":\"{}\"}}\n", ts(0)));
        assert_eq!(detect(&mut m), None);
        append(&file, &claude_assistant("null", &ts(0)));
        assert_eq!(detect(&mut m), Some("Claude"), "null stop_reason != end_turn, as in C#");
        append(&file, &claude_assistant("\"end_turn\"", &ts(0)));
        assert_eq!(detect(&mut m), None);
        let mixed = format!(
            "{{\"type\":\"user\",\"message\":{{\"content\":[{{\"type\":\"tool_result\"}},{{\"type\":\"text\",\"text\":\"more\"}}]}},\"timestamp\":\"{}\"}}\n",
            ts(0)
        );
        append(&file, &mixed);
        assert_eq!(detect(&mut m), Some("Claude"), "array with a non-tool_result item is a prompt");
        // Codex-shaped lines don't count in the Claude root.
        append(&file, &claude_assistant("\"end_turn\"", &ts(0)));
        append(&file, &codex_event("task_started", &ts(0)));
        assert_eq!(detect(&mut m), None);
    }

    #[test]
    fn both_providers() {
        let roots = TempRoots::new("both");
        write(&roots.codex("a.jsonl"), &codex_event("task_started", &ts(0)));
        write(&roots.claude("b.jsonl"), &claude_prompt(&ts(0)));
        assert_eq!(detect(&mut roots.monitor()), Some("Codex + Claude"));
    }

    #[test]
    fn stale_events_are_inactive() {
        let roots = TempRoots::new("stale");
        let file = roots.claude("old.jsonl");
        write(&file, &claude_prompt(&ts(11)));
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), None, "last event 11 minutes old");
        assert!(m.claude.cache.contains_key(&file), "file is fresh, so it was read");

        append(&file, &claude_tool_result(&ts(0)));
        assert_eq!(detect(&mut m), Some("Claude"), "any newer timestamp refreshes it");
        assert_eq!(m.detect_at(SystemTime::now() + Duration::from_secs(11 * 60)), None);
    }

    #[test]
    fn old_files_are_not_opened() {
        let roots = TempRoots::new("skip");
        let file = roots.codex("rollout.jsonl");
        write(&file, &codex_event("task_started", &ts(0)));
        let mut m = roots.monitor();
        assert_eq!(m.detect_at(SystemTime::now() + Duration::from_secs(11 * 60)), None);
        assert!(m.codex.cache.is_empty(), "written 11+ minutes before `now`: skipped unread");
        assert_eq!(m.codex.tracked, vec![file]);
        assert_eq!(detect(&mut m), Some("Codex"));
    }

    #[test]
    fn partial_last_line_is_retried() {
        let roots = TempRoots::new("partial");
        let file = roots.claude("s.jsonl");
        let prompt = claude_prompt(&ts(0));
        let end = claude_assistant("\"end_turn\"", &ts(0));
        let (head, tail) = end.split_at(end.len() / 2);
        write(&file, &(prompt.clone() + head));
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), Some("Claude"));
        let st = &m.claude.cache[&file];
        assert_eq!(st.offset, prompt.len() as u64, "half line not consumed");
        assert_eq!(st.len, (prompt.len() + head.len()) as u64);

        append(&file, tail);
        assert_eq!(detect(&mut m), None, "completed line applies on the next poll");
        assert_eq!(m.claude.cache[&file].offset, (prompt.len() + end.len()) as u64);
    }

    #[test]
    fn unterminated_final_line_counts_like_readline() {
        let roots = TempRoots::new("noeol");
        let file = roots.codex("r.jsonl");
        let started = codex_event("task_started", &ts(0));
        write(&file, started.trim_end());
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), Some("Codex"));
        assert_eq!(m.codex.cache[&file].offset, 0, "still re-read until terminated");

        append(&file, &format!("\r\n{}", codex_event("task_complete", &ts(0))));
        assert_eq!(detect(&mut m), None);
    }

    #[test]
    fn growth_reads_only_new_bytes() {
        let roots = TempRoots::new("grow");
        let file = roots.codex("r.jsonl");
        let started = codex_event("task_started", &ts(0));
        write(&file, &started);
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), Some("Codex"));
        assert_eq!(m.codex.cache[&file].offset, started.len() as u64);

        // Blank the consumed line in place. A full re-parse would now see no task_started.
        let mut f = OpenOptions::new().write(true).open(&file).unwrap();
        f.write_all(" ".repeat(started.len() - 1).as_bytes()).unwrap();
        drop(f);
        let token = codex_event("token_count", &ts(0));
        append(&file, &token);
        assert_eq!(detect(&mut m), Some("Codex"), "state came from the cache plus the new line");
        let st = &m.codex.cache[&file];
        assert_eq!(st.offset, (started.len() + token.len()) as u64);
        assert_eq!(st.len, st.offset);

        append(&file, &codex_event("task_complete", &ts(0)));
        assert_eq!(detect(&mut m), None);
    }

    #[test]
    fn unchanged_file_reuses_state() {
        let roots = TempRoots::new("same");
        let file = roots.codex("r.jsonl");
        write(&file, &codex_event("task_started", &ts(0)));
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), Some("Codex"));
        // Same length, different bytes: like C#, the cached snapshot stands.
        let started = fs::read_to_string(&file).unwrap();
        write(&file, &started.replace("task_started", "turn_aborted"));
        assert_eq!(detect(&mut m), Some("Codex"));
    }

    #[test]
    fn truncation_reparses() {
        let roots = TempRoots::new("trunc");
        let file = roots.codex("r.jsonl");
        write(&file, &(codex_event("task_started", &ts(0)) + &codex_event("task_complete", &ts(0))));
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), None);

        let started = codex_event("task_started", &ts(0));
        write(&file, &started); // shorter than before
        assert_eq!(detect(&mut m), Some("Codex"));
        assert_eq!(m.codex.cache[&file].offset, started.len() as u64);
    }

    #[test]
    fn rewritten_longer_file_reparses() {
        let roots = TempRoots::new("rewrite");
        let file = roots.claude("s.jsonl");
        write(&file, &claude_prompt(&ts(0)));
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), Some("Claude"));
        // One long line straddling the old offset: no line end where the old one was.
        let padded = format!(
            "{{\"pad\":\"{}\",\"type\":\"assistant\",\"message\":{{\"stop_reason\":\"end_turn\"}},\"timestamp\":\"{}\"}}\n",
            "x".repeat(400),
            ts(0)
        );
        write(&file, &padded);
        assert_eq!(detect(&mut m), None);
    }

    #[test]
    fn only_newest_24_files_count() {
        let roots = TempRoots::new("top24");
        let old = roots.claude("old.jsonl");
        write(&old, &claude_prompt(&ts(0)));
        set_age(&old, 60);
        let done = claude_prompt(&ts(0)) + &claude_assistant("\"end_turn\"", &ts(0));
        let mut newer = Vec::new();
        for i in 0..TOP_FILES {
            let dir = roots.0.join("claude").join(format!("p{}", i % 3)).join("subagents");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!("agent-{i}.JSONL"));
            write(&path, &done);
            set_age(&path, 30 - i as u64 % 20);
            newer.push(path);
        }
        write(&roots.claude("notes.json"), &claude_prompt(&ts(0))); // not *.jsonl
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), None, "the active file is 25th");
        assert_eq!(m.claude.tracked.len(), TOP_FILES);
        assert!(!m.claude.tracked.contains(&old));

        fs::remove_file(&newer[5]).unwrap();
        assert_eq!(detect(&mut m), Some("Claude"), "now it is 24th");
        assert!(m.claude.tracked.contains(&old));
    }

    #[test]
    fn cache_is_bounded() {
        let roots = TempRoots::new("evict");
        let mut first = Vec::new();
        for i in 0..30 {
            let path = roots.claude(&format!("a{i}.jsonl"));
            write(&path, &claude_prompt(&ts(0)));
            set_age(&path, 200 - i);
            first.push(path);
        }
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), Some("Claude"));
        assert_eq!(m.claude.cache.len(), TOP_FILES);
        assert!(!m.claude.cache.contains_key(&first[0]), "oldest 6 never cached");

        for i in 0..TOP_FILES as u64 {
            let path = roots.claude(&format!("b{i}.jsonl"));
            write(&path, &(claude_prompt(&ts(0)) + &claude_assistant("\"end_turn\"", &ts(0))));
            set_age(&path, 100 - i);
        }
        assert_eq!(detect(&mut m), None);
        assert_eq!(m.claude.cache.len(), TOP_FILES);
        assert!(first.iter().all(|p| !m.claude.cache.contains_key(p)), "older entries evicted");
        assert!(m.claude.tracked.iter().all(|p| m.claude.cache.contains_key(p)));
    }

    #[test]
    fn lines_longer_than_a_read_chunk() {
        let roots = TempRoots::new("long");
        let file = roots.claude("s.jsonl");
        let big = |kb: usize, line: String| line.replacen("{", &format!("{{\"pad\":\"{}\",", "y".repeat(kb * 1024)), 1);
        let first = big(600, claude_prompt(&ts(0))) + &big(300, claude_assistant("\"end_turn\"", &ts(0)));
        write(&file, &first);
        let mut m = roots.monitor();
        assert_eq!(detect(&mut m), None);
        assert_eq!(m.claude.cache[&file].offset, first.len() as u64);
        let next = big(400, claude_prompt(&ts(0)));
        append(&file, &next[..next.len() - 10]);
        assert_eq!(detect(&mut m), None, "unfinished long line");
        append(&file, &next[next.len() - 10..]);
        assert_eq!(detect(&mut m), Some("Claude"));
        assert_eq!(m.claude.cache[&file].offset, (first.len() + next.len()) as u64);
        assert!(m.scratch.chunk.capacity() <= CHUNK_MIN && m.scratch.line.capacity() <= LINE_KEEP);
    }

    #[test]
    fn junk_lines_are_skipped() {
        let roots = TempRoots::new("junk");
        let file = roots.codex("r.jsonl");
        let text = format!(
            "\u{feff}{}\nnot json\n[1,2]\n{{\"type\":5,\"timestamp\":7}}\n\n{{\"type\":\"event_msg\",\"payload\":\"x\"}}\n{}",
            codex_event("task_started", &ts(0)).trim_end(),
            "{\"timestamp\":\"bad\",\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\""
        );
        write(&file, &text);
        assert_eq!(detect(&mut roots.monitor()), Some("Codex"), "BOM stripped, junk ignored");
    }

    /// `cargo test agents::tests::real_machine -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn real_machine() {
        let mut m = AgentMonitor::new();
        for i in 1..=3 {
            let t = std::time::Instant::now();
            let result = m.detect();
            let elapsed = t.elapsed();
            let bytes: u64 = m.claude.cache.values().chain(m.codex.cache.values()).map(|s| s.offset).sum();
            println!(
                "detect #{i}: {result:?} in {elapsed:?} (codex tracked {}, claude tracked {}, cached files {}, replayed bytes {bytes})",
                m.codex.tracked.len(),
                m.claude.tracked.len(),
                m.claude.cache.len() + m.codex.cache.len()
            );
        }
    }
}

