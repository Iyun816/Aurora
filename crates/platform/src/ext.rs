//! Downloads as the browser extension reports them.
//!
//! The extension runs a small native host (see `host/`). That host writes what the extension said
//! into the pipe below, framed as a four-byte little-endian length followed by that many bytes of
//! UTF-8 JSON. It ends as soon as Edge closes its port, so a connection is short and may arrive
//! at any moment; this module keeps the server open for as long as the shell runs and turns every
//! frame into the newest known state of a download.
//!
//! Nothing here trusts the frame: the pipe is local, but a frame may still be cut short, be of
//! another version, or come from an older host. A frame that does not parse is dropped whole.

use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::util;

/// The pipe the native host writes to.
const PIPE: &str = r"\\.\pipe\aurora-downloads";
const BUFFER: u32 = 64 * 1024;
const MAX_FRAME: usize = 1024 * 1024;

const PIPE_ACCESS_INBOUND: u32 = 0x0000_0001;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
const ERROR_PIPE_CONNECTED: u32 = 535;
const INVALID_HANDLE_VALUE: isize = -1;

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        name: *const u16,
        open: u32,
        mode: u32,
        max: u32,
        out_buffer: u32,
        in_buffer: u32,
        timeout: u32,
        security: *const c_void,
    ) -> isize;
    fn ConnectNamedPipe(pipe: isize, overlapped: *mut c_void) -> i32;
    fn DisconnectNamedPipe(pipe: isize) -> i32;
    fn ReadFile(pipe: isize, buffer: *mut u8, to_read: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn GetLastError() -> u32;
}

/// Whether frames should be written to the diagnostics log. Set `AURORA_DL_DEBUG=1`, or drop a
/// file named `downloads-debug.on` into `%LOCALAPPDATA%\Aurora`, to turn it on; delete the file
/// to turn it off again. Off by default, because a frame arrives every time a download moves.
fn debug_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var_os("AURORA_DL_DEBUG").is_some_and(|v| !v.is_empty()) {
            return true;
        }
        std::env::var_os("LOCALAPPDATA")
            .map(|dir| PathBuf::from(dir).join("Aurora").join("downloads-debug.on"))
            .is_some_and(|marker| marker.exists())
    })
}

/// One line of the diagnostics log, kept next to the other temporary files of the shell. The log
/// is started again from nothing once it passes four megabytes, so it can be left on.
fn log(line: &str) {
    if !debug_on() {
        return;
    }
    let Some(dir) = std::env::var_os("TEMP").or_else(|| std::env::var_os("TMP")) else {
        return;
    };
    let path = PathBuf::from(dir).join("aurora-downloads.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 4 * 1024 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(file, "{stamp} {line}");
}

/// What the browser says about one download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    InProgress,
    Complete,
    Interrupted,
    Erased,
}

/// One download, as the extension last described it.
#[derive(Clone, Debug)]
pub struct Item {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub received: u64,
    pub total: u64,
    pub paused: bool,
    pub can_resume: bool,
    pub state: State,
    /// Not one of the harmless kinds of `danger`.
    pub dangerous: bool,
    pub error: String,
    /// The browser it belongs to, for its icon.
    pub app: String,
    /// When this was last said of it.
    pub at: Instant,
    /// When it was first seen, which an unknown-size ring counts from.
    pub first: Instant,
    /// When the bytes last moved. What has arrived once and then stopped is a download nothing is
    /// doing anything about, however often the browser keeps naming it.
    pub moved: Instant,
    /// The browser says the file itself is gone while it still lists the download. A question about
    /// a file that is no longer there cannot be answered, so there is nothing left to show.
    pub missing: bool,
    /// What makes it the same download when the browser makes it again under a new id.
    pub key: String,
    /// An erase was said of it and no full list has confirmed it yet. The download is not gone for
    /// certain: the browser erases a file it is about to ask about, then makes it again.
    pub gone: bool,
    /// How many full lists in a row have left a gone download out. One is not enough: the list the
    /// browser sends while it is deciding what to do with the file has nothing in it.
    pub strikes: u8,
}

/// Every download the extension has told us about, shared with the watcher.
pub type Seen = Arc<Mutex<HashMap<i64, Item>>>;

/// The browser the extension reports for.
const APP: &str = "MSEdge";

/// Start listening, and hand back the place the newest state is kept.
pub fn start() -> Seen {
    let seen: Seen = Arc::new(Mutex::new(HashMap::new()));
    let shared = seen.clone();
    util::thread("downloads-pipe", move || serve(shared));
    seen
}

/// One pipe instance at a time, for as long as the shell runs.
fn serve(seen: Seen) {
    let name: Vec<u16> = PIPE.encode_utf16().chain(std::iter::once(0)).collect();
    loop {
        let pipe = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_INBOUND,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER,
                BUFFER,
                0,
                std::ptr::null(),
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            // Another program may hold the name, or the system is busy; try again in a moment.
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let connected = unsafe { ConnectNamedPipe(pipe, std::ptr::null_mut()) } != 0
            || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
        if !connected {
            unsafe { CloseHandle(pipe) };
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        read_frames(pipe, &seen);
        unsafe {
            DisconnectNamedPipe(pipe);
            CloseHandle(pipe);
        }
    }
}

/// Read whole frames from one connection until the host closes it.
fn read_frames(pipe: isize, seen: &Seen) {
    let mut pending: Vec<u8> = Vec::new();
    let mut buffer = vec![0u8; BUFFER as usize];
    loop {
        let mut read = 0u32;
        let ok = unsafe { ReadFile(pipe, buffer.as_mut_ptr(), buffer.len() as u32, &mut read, std::ptr::null_mut()) };
        if ok == 0 || read == 0 {
            return;
        }
        pending.extend_from_slice(&buffer[..read as usize]);
        loop {
            if pending.len() < 4 {
                break;
            }
            let len = u32::from_le_bytes([pending[0], pending[1], pending[2], pending[3]]) as usize;
            if len == 0 || len > MAX_FRAME {
                // Not a frame we can follow; the rest of this connection would only repeat it.
                return;
            }
            if pending.len() < len + 4 {
                break;
            }
            let body: Vec<u8> = pending[4..4 + len].to_vec();
            pending.drain(..4 + len);
            let read = parse(&body);
            if debug_on() {
                log(&format!("frame {len} bytes: {}", snippet(&body)));
                match &read {
                    Some((items, full)) => {
                        log(&format!("  read {} item(s), full={full}: {}", items.len(), summary(items)))
                    }
                    None => log("  unreadable, dropped whole"),
                }
            }
            if let Some((items, full)) = read {
                apply(seen, items, full);
            }
        }
    }
}

fn apply(seen: &Seen, items: Vec<New>, full: bool) {
    let now = Instant::now();
    let mut map = seen.lock().unwrap_or_else(|e| e.into_inner());
    let mut sent: Vec<i64> = Vec::with_capacity(items.len());
    // Downloads that are really here now, by what they are rather than by their id.
    let mut here: Vec<String> = Vec::new();
    for item in items {
        sent.push(item.id);
        if item.state == State::Erased {
            // An erase says nothing about the bytes or the name of a download, so nothing is taken
            // from it; and it does not end it either. The browser erases a file it is about to ask
            // somebody about, then makes the download again under a new id - so the erase waits
            // here until a full list either leaves the download out or names it again.
            if let Some(known) = map.get_mut(&item.id) {
                known.gone = true;
                known.at = now;
            }
            continue;
        }
        here.push(item.key.clone());
        match map.get_mut(&item.id) {
            Some(known) => {
                // The browser naming a download again is not the download doing anything: only the
                // bytes moving says that, so that is what a stuck download is measured by.
                if known.received != item.received {
                    known.moved = now;
                }
                known.name = item.name;
                known.path = item.path;
                known.received = item.received;
                known.total = item.total;
                known.paused = item.paused;
                known.can_resume = item.can_resume;
                known.state = item.state;
                known.dangerous = item.dangerous;
                known.error = item.error;
                known.missing = item.missing;
                known.key = item.key;
                known.gone = false;
                known.strikes = 0;
                known.at = now;
            }
            None => {
                map.insert(
                    item.id,
                    Item {
                        id: item.id,
                        name: item.name,
                        path: item.path,
                        received: item.received,
                        total: item.total,
                        paused: item.paused,
                        can_resume: item.can_resume,
                        state: item.state,
                        dangerous: item.dangerous,
                        error: item.error,
                        app: APP.to_string(),
                        at: now,
                        first: now,
                        moved: now,
                        missing: item.missing,
                        key: item.key,
                        gone: false,
                        strikes: 0,
                    },
                );
            }
        }
    }
    // A download the browser made again under a new id is the same download: the erased copy goes
    // now, so it cannot stand next to its own replacement as a second row.
    if !here.is_empty() {
        map.retain(|_, known| !known.gone || !here.contains(&known.key));
    }
    if full {
        // A full list is the last word on what exists - but one of them is not enough. While the
        // browser is asking whether a file may be kept it has erased the download and not yet made
        // it again, and the list it sends then is empty. Only a second list that still leaves a
        // download out proves it is gone; a running one left out once has stopped without saying so.
        let mut spent: Vec<i64> = Vec::new();
        for (id, known) in map.iter_mut() {
            if sent.contains(id) {
                known.strikes = 0;
            } else if known.gone {
                known.strikes = known.strikes.saturating_add(1);
                if known.strikes >= 2 {
                    spent.push(*id);
                }
            } else if known.state == State::InProgress {
                spent.push(*id);
            }
        }
        for id in spent {
            map.remove(&id);
        }
    }
}

/// One download out of a frame, before it is merged with what is already known.
struct New {
    id: i64,
    name: String,
    path: String,
    /// Where it is going, or what it is called: the same download keeps it across a new id.
    key: String,
    received: u64,
    total: u64,
    paused: bool,
    can_resume: bool,
    state: State,
    dangerous: bool,
    error: String,
    /// Said only when the browser reports the file as gone; a frame that leaves it out knows
    /// nothing either way.
    missing: bool,
}

/// The id of a download: a number, or the same number written as text. A frame of another version
/// may carry either, and a download that cannot be named cannot be followed.
fn ident(value: &Json) -> Option<i64> {
    match value {
        Json::Number(n) if n.is_finite() => Some(*n as i64),
        Json::Text(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// The last part of a path or address: what the file is called, without the folder.
fn tail(text: &str) -> String {
    let bare = text.split(['?', '#']).next().unwrap_or(text);
    bare.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

/// A name to show for a download. The browser leaves the file name empty until it has settled on
/// one, and the address it came from usually still says what is being fetched; the download id is
/// never used as a name, because it is not one.
fn display_name(path: &str, url: &str) -> String {
    let from_path = tail(path);
    if !from_path.is_empty() {
        return from_path;
    }
    tail(url).chars().take(120).collect()
}

/// What makes two entries the same download: where its file is going, or failing that what it is
/// called. The id cannot be what is compared, because the browser gives a download a new one when
/// it makes the download again after somebody has confirmed it.
fn identity(path: &str, name: &str) -> String {
    let key = if !path.is_empty() { path } else { name };
    key.replace('/', "\\").to_lowercase()
}

/// A frame: `{"v":1,"full":bool,"dl":[ ... ]}`. `full` marks a list of everything running.
fn parse(body: &[u8]) -> Option<(Vec<New>, bool)> {
    let text = std::str::from_utf8(body).ok()?;
    let root = Json::parse(text)?;
    let full = root.get("full").map(Json::flag).unwrap_or(false);
    let list = root.get("dl")?.list()?;
    let mut out = Vec::with_capacity(list.len());
    for entry in list {
        let Some(id) = entry.get("id").and_then(ident) else { continue };
        // The state comes as the words Chromium uses; its numbers mean the same thing, and an older
        // host may still send those, so both are read.
        let word = entry.get("state").and_then(Json::text).map(|t| t.trim().to_ascii_lowercase()).unwrap_or_default();
        let state = match word.as_str() {
            "complete" => State::Complete,
            "interrupted" => State::Interrupted,
            "erased" => State::Erased,
            "in_progress" | "inprogress" => State::InProgress,
            _ => match entry.get("state").and_then(Json::number).map(|n| n as i64) {
                Some(1) => State::Complete,
                Some(2) => State::Interrupted,
                Some(3) => State::Erased,
                _ => State::InProgress,
            },
        };
        let path = entry.get("filename").and_then(Json::text).unwrap_or("").to_string();
        let name = display_name(&path, entry.get("url").and_then(Json::text).unwrap_or(""));
        let key = identity(&path, &name);
        // -1 is what the browser writes for a size it does not know yet; unknown is not zero, and
        // nothing may be shown as a percentage of a total nobody has.
        let count = |key: &str| match entry.get(key).and_then(Json::number) {
            Some(n) if n.is_finite() && n > 0.0 => n as u64,
            _ => 0,
        };
        // The verdict is a word too, and "uncommon" is the one that stands for a file Edge will not
        // finish without being asked: it is the difference between a running download and a waiting
        // one, so the words are compared in one case and only the harmless ones are listed.
        let danger = entry.get("danger").and_then(Json::text).unwrap_or("").trim().to_ascii_lowercase();
        out.push(New {
            id,
            name,
            path,
            key,
            received: count("bytesReceived"),
            total: count("totalBytes"),
            paused: entry.get("paused").map(Json::flag).unwrap_or(false),
            can_resume: entry.get("canResume").map(Json::flag).unwrap_or(false),
            state,
            // "asyncScanning" and the like are not a verdict yet, so they wait with the safe ones.
            dangerous: !matches!(
                danger.as_str(),
                "" | "safe" | "accepted" | "deepscannedsafe" | "allowlistedbypolicy" | "asyncscanning"
            ),
            error: entry.get("error").and_then(Json::text).unwrap_or("").to_string(),
            // `exists: false` is the browser saying the file is not there. Its absence from a frame
            // means only that this frame did not mention it.
            missing: entry.get("exists").is_some_and(|v| !v.flag()),
        });
    }
    Some((out, full))
}

/// The head of a frame, for the diagnostics log: enough to see the fields and their values.
fn snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(body).chars().take(500).collect()
}

/// What was read of a frame, for the diagnostics log.
fn summary(items: &[New]) -> String {
    if items.is_empty() {
        return "nothing".to_string();
    }
    items
        .iter()
        .take(3)
        .map(|i| {
            format!(
                "id={} state={:?} gone={} name={:?} received={} total={} paused={} dangerous={} error={:?}",
                i.id, i.state, i.state == State::Erased, i.name, i.received, i.total, i.paused, i.dangerous, i.error
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Just enough JSON for a frame: objects, arrays, strings, numbers, booleans, null.
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Json>),
    Map(Vec<(String, Json)>),
}

impl Json {
    fn parse(text: &str) -> Option<Json> {
        let mut p = Parser { b: text.as_bytes(), i: 0 };
        let value = p.value()?;
        p.space();
        (p.i >= p.b.len()).then_some(value)
    }
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Map(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn text(&self) -> Option<&str> {
        match self {
            Json::Text(s) => Some(s),
            _ => None,
        }
    }
    fn number(&self) -> Option<f64> {
        match self {
            Json::Number(n) => Some(*n),
            _ => None,
        }
    }
    fn flag(&self) -> bool {
        match self {
            Json::Bool(b) => *b,
            Json::Number(n) => *n != 0.0,
            _ => false,
        }
    }
    fn list(&self) -> Option<&Vec<Json>> {
        match self {
            Json::List(l) => Some(l),
            _ => None,
        }
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn space(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn value(&mut self) -> Option<Json> {
        self.space();
        match *self.b.get(self.i)? {
            b'{' => self.map(),
            b'[' => self.list(),
            b'"' => self.string().map(Json::Text),
            b't' => self.word("true").map(|_| Json::Bool(true)),
            b'f' => self.word("false").map(|_| Json::Bool(false)),
            b'n' => self.word("null").map(|_| Json::Null),
            _ => self.number(),
        }
    }
    fn word(&mut self, w: &str) -> Option<()> {
        self.b[self.i..].starts_with(w.as_bytes()).then(|| self.i += w.len())
    }
    fn map(&mut self) -> Option<Json> {
        self.i += 1;
        let mut fields = Vec::new();
        self.space();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Some(Json::Map(fields));
        }
        loop {
            self.space();
            let key = self.string()?;
            self.space();
            if self.b.get(self.i) != Some(&b':') {
                return None;
            }
            self.i += 1;
            let value = self.value()?;
            fields.push((key, value));
            self.space();
            match self.b.get(self.i) {
                Some(&b',') => self.i += 1,
                Some(&b'}') => {
                    self.i += 1;
                    return Some(Json::Map(fields));
                }
                _ => return None,
            }
        }
    }
    fn list(&mut self) -> Option<Json> {
        self.i += 1;
        let mut items = Vec::new();
        self.space();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            return Some(Json::List(items));
        }
        loop {
            items.push(self.value()?);
            self.space();
            match self.b.get(self.i) {
                Some(&b',') => self.i += 1,
                Some(&b']') => {
                    self.i += 1;
                    return Some(Json::List(items));
                }
                _ => return None,
            }
        }
    }
    fn string(&mut self) -> Option<String> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return Some(out),
                b'\\' => {
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let high = self.hex()?;
                            let code = if (0xD800..0xDC00).contains(&high) && self.b.get(self.i) == Some(&b'\\') && self.b.get(self.i + 1) == Some(&b'u') {
                                self.i += 2;
                                let low = self.hex()?;
                                0x10000 + ((high - 0xD800) << 10) + low.wrapping_sub(0xDC00)
                            } else {
                                high
                            };
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                        other => out.push(other as char),
                    }
                }
                other => {
                    // Text arrives as UTF-8 bytes; take the whole character they begin.
                    let start = self.i - 1;
                    let end = (start + width(other)).min(self.b.len());
                    match std::str::from_utf8(&self.b[start..end]) {
                        Ok(s) if !s.is_empty() => {
                            out.push_str(s);
                            self.i = end;
                        }
                        _ => out.push(other as char),
                    }
                }
            }
        }
    }
    fn hex(&mut self) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..4 {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            value = value * 16 + (c as char).to_digit(16)?;
        }
        Some(value)
    }
    fn number(&mut self) -> Option<Json> {
        let start = self.i;
        while self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
            self.i += 1;
        }
        let text = std::str::from_utf8(&self.b[start..self.i]).ok()?;
        text.parse().ok().map(Json::Number)
    }
}

fn width(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >= 0xF0 {
        4
    } else if b >= 0xE0 {
        3
    } else if b >= 0xC0 {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: &str) -> (Vec<New>, bool) {
        parse(body.as_bytes()).expect("frame parses")
    }

    #[test]
    fn every_field_of_a_download_is_read() {
        let body = r#"{"v":1,"full":false,"dl":[{"id":133512,"filename":"D:\\EDGE下载\\Nons_1.17.0_x64-setup.exe","url":"https://example.com/a/Nons_1.17.0_x64-setup.exe?x=1","bytesReceived":1048576,"totalBytes":15876483,"paused":true,"canResume":true,"state":"in_progress","danger":"safe","error":""}]}"#;
        let (items, full) = read(body);
        assert!(!full);
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.id, 133512);
        assert_eq!(item.name, "Nons_1.17.0_x64-setup.exe");
        assert!(item.path.ends_with("Nons_1.17.0_x64-setup.exe"));
        assert_eq!(item.received, 1048576);
        assert_eq!(item.total, 15876483);
        assert!(item.paused);
        assert!(item.can_resume);
        assert_eq!(item.state, State::InProgress);
        assert!(!item.dangerous);
    }

    #[test]
    fn a_name_that_is_not_known_yet_comes_from_the_address() {
        // What Edge sends while a download is still "Unconfirmed": no file name, and a size of -1.
        let body = r#"{"v":1,"full":false,"dl":[{"id":7,"filename":"","url":"https://example.com/files/Setup.exe?token=abc","bytesReceived":4096,"totalBytes":-1}]}"#;
        let (items, _) = read(body);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "Setup.exe");
        assert_eq!(items[0].received, 4096);
        assert_eq!(items[0].total, 0, "an unknown total must not read as zero bytes");
    }

    #[test]
    fn a_name_may_be_missing_altogether() {
        let body = r#"{"v":1,"full":false,"dl":[{"id":7,"bytesReceived":1,"totalBytes":2}]}"#;
        let (items, _) = read(body);
        assert_eq!(items[0].name, "");
        assert_eq!(items[0].state, State::InProgress);
    }

    #[test]
    fn an_id_may_be_written_as_text() {
        let (items, _) = read(r#"{"v":1,"full":true,"dl":[{"id":"42","filename":"C:\\a\\b.zip"}]}"#);
        assert_eq!(items[0].id, 42);
        assert!(read(r#"{"v":1,"full":true,"dl":[]}"#).1);
    }

    #[test]
    fn a_bad_frame_is_dropped_whole() {
        assert!(parse(b"not json").is_none());
        assert!(parse(br#"{"v":1,"dl":{}}"#).is_none());
        assert!(parse(br#"{"v":1}"#).is_none());
    }

    #[test]
    fn an_uncommon_file_is_a_dangerous_one() {
        // "uncommon" is the verdict Edge gives a file it will not finish without being asked, so it
        // has to arrive here as dangerous rather than be read as one of the harmless words.
        let body = r#"{"v":1,"full":false,"dl":[{"id":374,"filename":"C:\\d\\Nons_1.17.0_x64-setup (1).exe","bytesReceived":15876483,"totalBytes":15876483,"state":"in_progress","danger":"uncommon"}]}"#;
        let (items, _) = read(body);
        assert!(items[0].dangerous);
        assert_eq!(items[0].total, 15876483, "a known total stays known");
        assert_eq!(items[0].received, 15876483);
        // The words are matched in one case, whatever case the browser writes them in.
        assert!(!read(r#"{"v":1,"dl":[{"id":1,"danger":"safe"}]}"#).0[0].dangerous);
        assert!(!read(r#"{"v":1,"dl":[{"id":1,"danger":"SAFE"}]}"#).0[0].dangerous);
        assert!(read(r#"{"v":1,"dl":[{"id":1,"danger":"dangerous"}]}"#).0[0].dangerous);
    }

    #[test]
    fn a_state_may_be_a_word_or_a_number() {
        let word = r#"{"v":1,"dl":[{"id":1,"state":"complete"}]}"#;
        assert_eq!(read(word).0[0].state, State::Complete);
        let number = r#"{"v":1,"dl":[{"id":1,"state":1}]}"#;
        assert_eq!(read(number).0[0].state, State::Complete);
        assert_eq!(read(r#"{"v":1,"dl":[{"id":1,"state":2}]}"#).0[0].state, State::Interrupted);
        assert_eq!(read(r#"{"v":1,"dl":[{"id":1,"state":0}]}"#).0[0].state, State::InProgress);
    }

    /// A frame of the shape Edge sends for the file the user was asked about.
    const BLOCKED: &str = r#"{"v":1,"full":true,"dl":[{"id":372,"filename":"D:\\EDGE下载\\Nons_1.17.0_x64-setup (1).exe","url":"https://nons-api.miaoyww.top/v1/download/windows","bytesReceived":15876483,"totalBytes":15876483,"state":"in_progress","danger":"uncommon"}]}"#;

    fn send(seen: &Seen, body: &str) {
        let (items, full) = read(body);
        apply(seen, items, full);
    }

    fn only(seen: &Seen) -> Vec<Item> {
        seen.lock().unwrap().values().cloned().collect()
    }

    #[test]
    fn an_erase_waits_for_a_second_full_list_before_it_is_believed() {
        // What Edge does with a file it wants a decision on: it erases the download, sends an empty
        // list of what is running while it waits, and only then makes the download again under a new
        // id. Taking the erase at its word would blink the download out of the pill and back.
        let seen: Seen = Arc::new(Mutex::new(HashMap::new()));
        send(&seen, BLOCKED);
        assert_eq!(only(&seen).len(), 1);

        send(&seen, r#"{"v":1,"full":false,"dl":[{"id":372,"state":"erased"}]}"#);
        let held = only(&seen);
        assert_eq!(held.len(), 1, "an erase is not proof: the download is still here");
        assert!(held[0].gone, "it is marked as waiting to be confirmed");
        assert_eq!(held[0].name, "Nons_1.17.0_x64-setup (1).exe", "an erase says nothing about the name");
        assert_eq!(held[0].total, 15_876_483, "nor about the size");
        assert!(held[0].dangerous);

        send(&seen, r#"{"v":1,"full":true,"dl":[]}"#);
        assert_eq!(only(&seen).len(), 1, "one empty list is the browser deciding, not an ending");

        send(&seen, r#"{"v":1,"full":true,"dl":[]}"#);
        assert!(only(&seen).is_empty(), "a second empty list is an ending");
    }

    #[test]
    fn a_download_made_again_under_a_new_id_does_not_stand_next_to_itself() {
        let seen: Seen = Arc::new(Mutex::new(HashMap::new()));
        send(&seen, BLOCKED);
        send(&seen, r#"{"v":1,"full":false,"dl":[{"id":372,"state":"erased"}]}"#);
        // The same file, allowed, and reported again as a new download: one row, not two.
        let again = BLOCKED.replace("372", "373").replace("uncommon", "safe");
        send(&seen, &again);
        let rows = only(&seen);
        assert_eq!(rows.len(), 1, "the erased copy goes when the download comes back");
        assert_eq!(rows[0].id, 373);
        assert!(!rows[0].gone);
        assert!(!rows[0].dangerous, "an allowed file is not dangerous any more");
    }

    #[test]
    fn a_running_download_the_list_no_longer_names_is_gone() {
        let seen: Seen = Arc::new(Mutex::new(HashMap::new()));
        send(&seen, BLOCKED.replace("uncommon", "safe").as_str());
        send(&seen, r#"{"v":1,"full":true,"dl":[]}"#);
        assert!(only(&seen).is_empty(), "a running one that is not in the list has stopped");
    }
}
