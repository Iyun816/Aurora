//! The native side of the Edge extension.
//!
//! Edge starts this program when the extension opens its port and writes length-prefixed JSON
//! into its input; the program passes every frame on to the shell's named pipe, unchanged, and
//! ends when Edge closes the port. Nothing is kept, nothing is answered.
//!
//! It is deliberately tiny and dependency-free: a few kilobytes of code that must never make the
//! browser wait. When the pipe is not there - the shell is closed, or being updated - the frames
//! are dropped and the program exits, so Edge only sees its host end and reopens it next time.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::OnceLock;

/// Where the shell listens. One name, one pipe, every frame the same.
const PIPE: &str = r"\\.\pipe\aurora-downloads";
/// A frame larger than this is not something the extension sends; refuse it rather than grow.
const MAX: usize = 1024 * 1024;

/// Whether to write a line for each step into `%TEMP%\aurora-host.log`. Set `AURORA_DL_DEBUG=1`,
/// or drop a file named `downloads-debug.on` into `%LOCALAPPDATA%\Aurora`, to turn it on. Off by
/// default; the switch is the same one the shell's own download log uses, so one file turns both on.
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

fn log(line: &str) {
    if !debug_on() {
        return;
    }
    let Some(dir) = std::env::var_os("TEMP").or_else(|| std::env::var_os("TMP")) else {
        return;
    };
    let path = PathBuf::from(dir).join("aurora-host.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1024 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = writeln!(file, "{stamp} [{}] {line}", std::process::id());
}

fn main() {
    log("start");
    let mut pipe = match std::fs::OpenOptions::new().write(true).open(PIPE) {
        Ok(pipe) => {
            log("pipe open");
            pipe
        }
        Err(e) => {
            // The shell is not listening. Drop what came and leave; the next event starts us again.
            log(&format!("pipe not open: {e}"));
            return;
        }
    };
    let mut input = io::stdin().lock();
    let mut head = [0u8; 4];
    let mut sent = 0usize;
    loop {
        if input.read_exact(&mut head).is_err() {
            log(&format!("end of input after {sent} frame(s)"));
            break;
        }
        let len = u32::from_le_bytes(head) as usize;
        if len == 0 || len > MAX {
            log(&format!("frame of {len} bytes refused after {sent} frame(s)"));
            break;
        }
        let mut body = vec![0u8; len];
        if input.read_exact(&mut body).is_err() {
            log(&format!("cut-off frame after {sent} frame(s)"));
            break;
        }
        if pipe.write_all(&head).is_err() || pipe.write_all(&body).is_err() {
            log(&format!("pipe write failed after {sent} frame(s)"));
            break;
        }
        let _ = pipe.flush();
        sent += 1;
        log(&format!("frame {len} bytes passed on: {}", snippet(&body)));
    }
    log("exit");
}

/// The head of a frame, for the log: enough to see the field names and their values.
fn snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(body).chars().take(500).collect()
}
