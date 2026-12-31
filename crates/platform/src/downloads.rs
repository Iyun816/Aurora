//! Downloads in the Chromium browsers on this computer, Edge first.
//!
//! One source only: the browser extension (`ext`), which knows what a download is doing right now -
//! how far it has come, how large it will be, whether it is paused, whether the browser is holding
//! it back as dangerous, and why it failed. It reports over the pipe the native host writes to, and
//! what it says is the whole of what the pill shows. The download folders and the browser histories
//! are not read: a file nothing reports is not a download here, and a `.crdownload` left behind by a
//! browser that crashed is not one either.
use crate::ext::{self, Item as ExtItem};
use crate::util;
use crate::Post;
use smooth_core::i18n::tr;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often what the extension last said is turned into the list the pill shows.
const POLL: Duration = Duration::from_millis(150);
/// How long a finished download stays in its final state.
const DONE_FOR: Duration = Duration::from_secs(5);
/// A download that failed says why for a little longer than one that was merely cancelled.
const FAILED_FOR: Duration = Duration::from_secs(8);
/// A download the extension said was running, but has said nothing about for this long, is gone:
/// the browser was probably ended.
const EXT_ALIVE: Duration = Duration::from_secs(120);
/// A paused or held-back download says nothing for as long as it is paused, so it is given a much
/// longer silence before being written off. Only a browser that has gone away is quiet that long,
/// because a full list of what is running arrives every half minute while it lives.
const EXT_QUIET: Duration = Duration::from_secs(600);
/// A held-back download whose bytes have not moved for this long is not waiting for an answer any
/// more: the question was about a file that has since been thrown away, or the browser has left it
/// listed for good. The half-minute full list keeps saying it is there, so silence cannot end it,
/// and only the bytes standing still can.
const EXT_STUCK: Duration = Duration::from_secs(180);
/// Whether a download is one the browser will not finish until somebody is asked about the file.
fn held_back(item: &ExtItem) -> bool {
    item.dangerous && matches!(item.state, ext::State::InProgress | ext::State::Interrupted)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Active,
    Paused,
    Blocked,
    Failed,
    Done,
    Cancelled,
    Interrupted,
}

/// One download, as the pill shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Download {
    pub id: String,
    pub name: String,
    pub received: u64,
    pub total: u64,
    /// 0 to 1. When the total is unknown this is the phase of an indeterminate ring.
    pub progress: f32,
    pub state: State,
    /// The browser's app id, for its icon.
    pub app: String,
    pub path: String,
    pub target: String,
    /// A paused download can be continued where it stopped.
    pub can_resume: bool,
    /// Why it stopped, when it did.
    pub reason: String,
}

impl Download {
    pub fn percent(&self) -> u32 {
        if self.state == State::Done {
            100
        } else if self.total > 0 {
            ((self.received as f64 / self.total as f64) * 100.0).clamp(0.0, 100.0).round() as u32
        } else {
            0
        }
    }

    /// What Explorer should show for this download: the file itself once it is on disk, so that it
    /// comes up selected, and the folder it is in or is going to be in while it is not there yet.
    /// Never the browser: a download belongs to a folder, not to the page it came from.
    pub fn reveal(&self) -> String {
        if let Some(file) = self.on_disk() {
            return file;
        }
        let folder = self.folder();
        if !folder.is_empty() {
            return folder;
        }
        // This download says nothing about where its file is; the browser's own folder will do.
        default_folder().unwrap_or_default()
    }

    /// The file as it is on disk right now: the finished one, or the `.crdownload` it is still
    /// being written to, which is all a download waiting to be allowed has.
    fn on_disk(&self) -> Option<String> {
        for base in [self.target.as_str(), self.path.as_str()] {
            if base.is_empty() {
                continue;
            }
            if Path::new(base).is_file() {
                return Some(base.to_string());
            }
            let partial = format!("{base}.crdownload");
            if Path::new(&partial).is_file() {
                return Some(partial);
            }
        }
        None
    }

    /// The folder the file is in, or is going to be in.
    fn folder(&self) -> String {
        for base in [self.target.as_str(), self.path.as_str()] {
            if let Some(dir) = Path::new(base).parent().filter(|d| !d.as_os_str().is_empty()) {
                return dir.to_string_lossy().into_owned();
            }
        }
        String::new()
    }
}

/// The folder the browser downloads to, for a download that does not say where its file is. This is
/// the system's own Downloads folder, and it is only a destination for a click: nothing is read out
/// of it to make a row.
fn default_folder() -> Option<String> {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())?;
    let dir = home.join("Downloads");
    dir.is_dir().then(|| dir.to_string_lossy().into_owned())
}

/// Show the browser's own list of downloads. That page is where a file the browser will not finish
/// without being asked can be allowed or thrown away, so it is where a click on such a download
/// goes. Nothing is opened when the browser cannot be found: its home page would answer nothing, and
/// a click that lands somewhere unrelated is worse than one that does nothing.
pub fn open_list(app: &str) -> bool {
    let Some(exe) = browser_exe(app) else { return false };
    let page = if app.eq_ignore_ascii_case("Chrome") || app.eq_ignore_ascii_case("Brave") {
        "chrome://downloads/"
    } else {
        "edge://downloads/"
    };
    // A browser that is already open answers in its own window: wake it, and ask it for its list
    // with its own shortcut. Starting it as well would put a second window next to the first.
    if util::raise(&exe) {
        crate::keys::downloads();
        return true;
    }
    util::run(&exe, page, false)
}

/// Where the browser of this app is installed, if it is.
fn browser_exe(app: &str) -> Option<String> {
    let rel = if app.eq_ignore_ascii_case("Chrome") {
        r"Google\Chrome\Application\chrome.exe"
    } else if app.eq_ignore_ascii_case("Brave") {
        r"BraveSoftware\Brave-Browser\Application\brave.exe"
    } else {
        r"Microsoft\Edge\Application\msedge.exe"
    };
    for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
        if let Some(base) = env_path(var) {
            let exe = base.join(rel);
            if exe.is_file() {
                return Some(exe.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())
}

/// The arc of a download whose size is not known yet: it goes round while the download really
/// goes on. Only a download the extension calls running, with no total, may use this.
fn spin(since: Instant, now: Instant) -> f32 {
    let elapsed = now.saturating_duration_since(since).as_secs_f32();
    0.12 + 0.76 * ((elapsed * 0.55) % 1.0)
}

/// A download the extension knows about, as the pill shows it.
fn from_ext(item: &ExtItem, now: Instant) -> Download {
    // The browser's verdict on the file outranks its own state field. A file it holds back because
    // it is uncommon, unwanted or dangerous is not downloading and has not failed: it is waiting
    // for somebody to allow it, and it waits however many bytes have arrived. Every byte already
    // here with the state still `in_progress` is exactly what such a download looks like.
    let waiting = held_back(item);
    let state = if waiting {
        State::Blocked
    } else {
        match item.state {
            ext::State::Complete => State::Done,
            ext::State::Interrupted => State::Failed,
            ext::State::Erased => State::Cancelled,
            ext::State::InProgress if item.paused => State::Paused,
            ext::State::InProgress => State::Active,
        }
    };
    // An arc filled by what has arrived out of what is coming. Only a running download of unknown
    // size turns; a held-back one never does, because it goes nowhere until it is allowed to.
    let progress = match state {
        State::Done => 1.0,
        _ if item.total > 0 => (item.received as f32 / item.total as f32).clamp(0.0, 1.0),
        State::Active => spin(item.first, now),
        // Paused, held back or failed with no size known: the arc stays where it was, still.
        _ => 0.0,
    };
    Download {
        id: format!("x:{}", item.id),
        // A download without a name yet is a download, not a file called after its id.
        name: if item.name.is_empty() { tr("Downloading").to_string() } else { item.name.clone() },
        received: item.received,
        total: item.total,
        progress,
        state,
        app: item.app.clone(),
        path: item.path.clone(),
        target: if state == State::Done { item.path.clone() } else { String::new() },
        can_resume: item.can_resume,
        reason: if state == State::Failed { item.error.clone() } else { String::new() },
    }
}

/// A download that just ended, kept on screen for a moment.
struct ExtHold {
    download: Download,
    until: Instant,
}

/// What the extension says, as the pill shows it: the downloads it is still reporting, and the ones
/// that ended a moment ago, held for the length of their last state. A download it has gone quiet
/// about is written off - nothing else is read to replace it.
fn ext_snapshot(seen: &mut HashMap<i64, ExtItem>, held: &mut HashMap<i64, ExtHold>, now: Instant) -> Vec<Download> {
    let mut live: Vec<ExtItem> = vec![];
    let ids: Vec<i64> = seen.keys().copied().collect();
    for id in ids {
        let Some(item) = seen.get(&id).cloned() else { continue };
        // A file thrown away from under a question about it leaves the download listed with nothing
        // left to decide. There is nothing to show and nothing a click could do, so it goes now
        // rather than waiting out a silence the full list will never let it reach.
        if item.missing && matches!(item.state, ext::State::InProgress | ext::State::Interrupted) {
            seen.remove(&id);
            continue;
        }
        // A download the browser stopped because it will not finish until somebody allows it is not
        // over: it waits, and stays where it can be clicked, until it is allowed or thrown away in
        // the browser. Everything else that has ended is shown only shortly.
        let waiting = held_back(&item);
        if item.state == ext::State::InProgress || waiting {
            let span = if item.paused || item.dangerous { EXT_QUIET } else { EXT_ALIVE };
            // The list keeps arriving while a held-back download sits there, so its silence never
            // runs out. What ends it instead is the bytes standing still: nothing is being asked
            // about anything that has not moved in that long.
            let stuck = waiting && now.saturating_duration_since(item.moved) > EXT_STUCK;
            if stuck || now.saturating_duration_since(item.at) > span {
                // Nothing has been said of it for a long time: the browser is gone.
                seen.remove(&id);
            } else {
                live.push(item);
            }
        } else {
            // Ended: shown for a moment in its last state, then forgotten.
            seen.remove(&id);
            let span = if item.state == ext::State::Complete { DONE_FOR } else { FAILED_FOR };
            held.insert(id, ExtHold { download: from_ext(&item, now), until: now + span });
        }
    }
    held.retain(|_, hold| hold.until > now);
    let mut rows: Vec<Download> = live.iter().map(|item| from_ext(item, now)).collect();
    rows.extend(held.values().map(|hold| hold.download.clone()));
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    rows
}

fn watch(post: Post<Vec<Download>>, seen: ext::Seen) {
    // Downloads the extension knew about that have just ended, kept on screen for a moment.
    let mut held: HashMap<i64, ExtHold> = HashMap::new();
    let mut last_sent: Option<Vec<Download>> = None;
    // A download that ends is taken out of the extension's list before the next look, so the last
    // list is kept for a moment rather than letting the pill blink away and come back.
    let mut hold: Option<(Vec<Download>, Instant)> = None;

    loop {
        let now = Instant::now();
        let mut snapshot = {
            let mut map = seen.lock().unwrap_or_else(|e| e.into_inner());
            ext_snapshot(&mut map, &mut held, now)
        };
        if snapshot.is_empty() {
            if hold.is_none() {
                if let Some(prev) = last_sent.as_ref().filter(|p| !p.is_empty()) {
                    hold = Some((prev.clone(), now + Duration::from_millis(700)));
                }
            }
            match &hold {
                Some((prev, until)) if now < *until => snapshot = prev.clone(),
                Some(_) => hold = None,
                None => {}
            }
        } else {
            hold = None;
        }
        if last_sent.as_ref() != Some(&snapshot) {
            post(snapshot.clone());
            last_sent = Some(snapshot);
        }

        std::thread::sleep(POLL);
    }
}

/// Watch downloads in the background and send the current list whenever it changes.
pub fn start(post: Post<Vec<Download>>) {
    // The pipe the extension's native host writes to; its word is the only one there is.
    let seen = ext::start();
    crate::util::thread("downloads", move || watch(post, seen));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_download_without_a_name_is_not_named_after_its_id() {
        let now = Instant::now();
        let item = crate::ext::Item {
            id: 133512,
            name: String::new(),
            path: String::new(),
            received: 15_876_483,
            total: 0,
            paused: false,
            can_resume: false,
            state: crate::ext::State::InProgress,
            dangerous: false,
            error: String::new(),
            app: "MSEdge".into(),
            at: now,
            first: now,
            key: String::new(),
            gone: false,
            strikes: 0,
        };
        let download = from_ext(&item, now);
        assert_eq!(download.name, tr("Downloading"));
        assert_eq!(download.total, 0, "an unknown total stays unknown");
        assert_eq!(download.percent(), 0);
        // The id is a key for following the download, and never its title.
        assert_eq!(download.id, "x:133512");
        assert!(!download.name.contains("133512"));
    }

    #[test]
    fn percents_are_bounded() {
        let mut d = Download {
            id: "x".into(),
            name: "a".into(),
            received: 25,
            total: 100,
            progress: 0.25,
            state: State::Active,
            app: "MSEdge".into(),
            path: String::new(),
            target: String::new(),
            can_resume: false,
            reason: String::new(),
        };
        assert_eq!(d.percent(), 25);
        d.total = 0;
        assert_eq!(d.percent(), 0);
        d.state = State::Done;
        assert_eq!(d.percent(), 100);
    }

    fn ext_item(received: u64, total: u64, dangerous: bool) -> crate::ext::Item {
        let now = Instant::now();
        crate::ext::Item {
            id: 374,
            name: "Nons_1.17.0_x64-setup (1).exe".into(),
            path: r"D:\EDGE下载\Nons_1.17.0_x64-setup (1).exe".into(),
            received,
            total,
            paused: false,
            can_resume: false,
            state: crate::ext::State::InProgress,
            dangerous,
            error: String::new(),
            app: "MSEdge".into(),
            at: now,
            first: now,
            key: r"d:\edge下载\nons_1.17.0_x64-setup (1).exe".into(),
            gone: false,
            strikes: 0,
        }
    }

    #[test]
    fn a_file_that_will_not_finish_without_being_allowed_waits() {
        // Every byte is here and the state is still "in_progress": that is a file waiting to be
        // confirmed, not a download that is going on and not one that failed.
        let now = Instant::now();
        let download = from_ext(&ext_item(15_876_483, 15_876_483, true), now);
        assert_eq!(download.state, State::Blocked);
        assert_eq!(download.name, "Nons_1.17.0_x64-setup (1).exe");
        assert_eq!(download.total, 15_876_483, "a known total is not unknown");
        assert_eq!(download.percent(), 100);
        assert_eq!(download.progress, 1.0, "the arc is filled by what arrived");
        // Held back is not running: the arc may not turn, or it would look like a download going on.
        assert_eq!(download.progress, from_ext(&ext_item(15_876_483, 15_876_483, true), now + Duration::from_secs(5)).progress);
    }

    #[test]
    fn a_known_total_fills_the_arc_and_an_unknown_one_does_not() {
        let now = Instant::now();
        let half = from_ext(&ext_item(5_000_000, 10_000_000, false), now);
        assert_eq!(half.state, State::Active);
        assert_eq!(half.percent(), 50);
        assert!((half.progress - 0.5).abs() < 0.001);
        let unknown = from_ext(&ext_item(4_000_000, 0, false), now);
        assert_eq!(unknown.state, State::Active);
        assert_eq!(unknown.percent(), 0, "no total, no percentage");
        // Unknown size while running: the arc turns, and it is the only case that does.
        let later = from_ext(&ext_item(4_000_000, 0, false), now + Duration::from_millis(700));
        assert_ne!(unknown.progress, later.progress);
    }

    #[test]
    fn the_pill_shows_what_the_extension_says_and_nothing_else() {
        // No folder and no history database is read any more: the extension is the one source, so
        // what it does not name is not shown, and what it names is shown once.
        let now = Instant::now();
        let mut seen: HashMap<i64, ExtItem> = HashMap::new();
        let mut item = ext_item(5_000_000, 10_000_000, false);
        item.id = 7;
        seen.insert(7, item);
        let mut held: HashMap<i64, ExtHold> = HashMap::new();
        let rows = ext_snapshot(&mut seen, &mut held, now);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "x:7");
        assert_eq!(rows[0].state, State::Active);
        assert_eq!(rows[0].percent(), 50);

        // Nothing said, nothing shown: an empty pill, not a file found by looking in a folder.
        assert!(ext_snapshot(&mut HashMap::new(), &mut held, now).is_empty());
    }

    #[test]
    fn a_download_the_extension_goes_quiet_about_is_written_off() {
        let now = Instant::now();
        let mut seen: HashMap<i64, ExtItem> = HashMap::new();
        let mut item = ext_item(1, 10, false);
        item.id = 8;
        seen.insert(8, item);
        let mut held: HashMap<i64, ExtHold> = HashMap::new();
        assert_eq!(ext_snapshot(&mut seen, &mut held, now).len(), 1);
        // Nothing has been said of it since: after the silence it is gone, and nothing takes its
        // place, because there is nothing left to look at.
        let later = now + EXT_ALIVE + Duration::from_secs(1);
        assert!(ext_snapshot(&mut seen, &mut held, later).is_empty());
        assert!(seen.is_empty(), "written off, not kept for ever");
    }

    #[test]
    fn a_download_that_ends_stays_a_moment_and_then_leaves() {
        let now = Instant::now();
        let mut seen: HashMap<i64, ExtItem> = HashMap::new();
        let mut item = ext_item(10, 10, false);
        item.id = 9;
        item.state = crate::ext::State::Complete;
        seen.insert(9, item);
        let mut held: HashMap<i64, ExtHold> = HashMap::new();
        let rows = ext_snapshot(&mut seen, &mut held, now);
        assert_eq!(rows.len(), 1, "a finished download is shown as finished for a moment");
        assert_eq!(rows[0].state, State::Done);
        assert_eq!(rows[0].percent(), 100);
        assert!(seen.is_empty());
        assert!(ext_snapshot(&mut HashMap::new(), &mut held, now + DONE_FOR + Duration::from_secs(1)).is_empty());
    }

    fn download_at(path: &str, target: &str) -> Download {
        Download {
            id: "x:1".into(),
            name: "a".into(),
            received: 1,
            total: 0,
            progress: 0.0,
            state: State::Blocked,
            app: "MSEdge".into(),
            path: path.into(),
            target: target.into(),
            can_resume: false,
            reason: String::new(),
        }
    }

    #[test]
    fn a_download_shows_its_file_when_it_is_there_and_its_folder_when_it_is_not() {
        let base = std::env::temp_dir().join(format!("aurora-dl-reveal-{}", std::process::id()));
        let dir = base.join("EDGE下载");
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("Nons_1.17.0_x64-setup (1).exe");
        fs::write(&file, b"x").unwrap();
        let partial = dir.join("pending.exe.crdownload");
        fs::write(&partial, b"x").unwrap();

        // Done: the file itself, so Explorer selects it.
        let done = download_at(&file.to_string_lossy(), &file.to_string_lossy());
        assert_eq!(done.reveal(), file.to_string_lossy().into_owned());

        // Waiting to be allowed: the file has not been renamed yet, so the file being written is
        // the file there is.
        let waiting = download_at(&dir.join("pending.exe").to_string_lossy(), "");
        assert_eq!(waiting.reveal(), partial.to_string_lossy().into_owned());

        // A download that says where it is going but has nothing on disk: its folder.
        let empty = download_at(&dir.join("gone.exe").to_string_lossy(), "");
        assert_eq!(empty.reveal(), dir.to_string_lossy().into_owned());

        let _ = fs::remove_dir_all(&base);
    }
}
