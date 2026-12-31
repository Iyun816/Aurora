use std::cell::Cell;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON, VK_MBUTTON};
use windows::Win32::{
    Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM},
    System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
    UI::{Accessibility::{CUIAutomation, IUIAutomation, TreeScope_Descendants}, WindowsAndMessaging::*},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind { Quick, Clock }
#[derive(Clone, Copy)]
struct Target { rect: RECT, kind: Kind }
#[derive(Clone, Copy)]
struct Bar { rect: RECT, pid: u32 }
static TARGETS: OnceLock<Mutex<Vec<Target>>> = OnceLock::new();
static BARS: OnceLock<Mutex<Vec<Bar>>> = OnceLock::new();
fn targets() -> &'static Mutex<Vec<Target>> { TARGETS.get_or_init(Default::default) }
fn bars() -> &'static Mutex<Vec<Bar>> { BARS.get_or_init(Default::default) }
thread_local! {
    static CAPTURED: Cell<Option<Kind>> = const { Cell::new(None) };
    static CLICKED: Cell<Option<(Kind, i32, i32)>> = const { Cell::new(None) };
    static DOWN: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
}
/// The taskbar entry is part of the corresponding panel's hover area.
pub fn over_entry(x: i32, y: i32, quick: bool) -> bool {
    let kind = if quick { Kind::Quick } else { Kind::Clock };
    targets().try_lock().is_ok_and(|v| v.iter().any(|t| t.kind == kind && contains(t.rect, POINT { x, y })))
}

/// Physical coordinates of the taskbar and the beginning of its quick settings area.
pub fn capsule_anchor(x: i32, y: i32, w: i32, h: i32) -> Option<(i32, i32, i32, i32)> {
    let b = bars().try_lock().ok()?.iter().copied().find(|b| {
        b.rect.right > x && b.rect.left < x + w && b.rect.bottom > y && b.rect.top < y + h
    })?;
    let height = b.rect.bottom - b.rect.top;
    let quick = targets().try_lock().ok().and_then(|v| v.iter()
        .filter(|t| t.kind == Kind::Quick && t.rect.top < b.rect.bottom && t.rect.bottom > b.rect.top && t.rect.left >= b.rect.left && t.rect.right <= b.rect.right)
        .map(|t| t.rect.left).min()).unwrap_or(b.rect.right - height * 4);
    Some((b.rect.left, quick, b.rect.top, b.rect.bottom))
}

fn contains(r: RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}
unsafe fn on_taskbar(p: POINT) -> bool {
    let Ok(b) = bars().try_lock() else { return false };
    if !b.iter().any(|b| contains(b.rect, p)) { return false; }
    let root = GetAncestor(WindowFromPoint(p), GA_ROOT);
    let mut pid = 0;
    GetWindowThreadProcessId(root, Some(&mut pid));
    let mut class = [0u16; 128];
    let len = GetClassNameW(root, &mut class);
    let xaml_taskbar = String::from_utf16_lossy(&class[..len.max(0) as usize]) == "XamlExplorerHostIslandWindow";
    b.iter().any(|b| contains(b.rect, p) && (b.pid == pid || xaml_taskbar))
}
unsafe extern "system" fn mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code >= 0 && l.0 != 0 {
        let p = (*(l.0 as *const MSLLHOOKSTRUCT)).pt;
        if w.0 == WM_LBUTTONDOWN as usize {
            let hit = targets().try_lock().ok().and_then(|v| v.iter().find(|t| contains(t.rect, p)).map(|t| t.kind));
            if hit.is_some() && on_taskbar(p) {
                CAPTURED.with(|c| c.set(hit));
                return LRESULT(1);
            }
            DOWN.with(|d| d.set(Some((p.x, p.y))));
        }
        if w.0 == WM_RBUTTONDOWN as usize || w.0 == WM_MBUTTONDOWN as usize {
            DOWN.with(|d| d.set(Some((p.x, p.y))));
        }
        if w.0 == WM_LBUTTONUP as usize {
            if let Some(kind) = CAPTURED.with(|c| c.take()) {
                CLICKED.with(|c| c.set(Some((kind, p.x, p.y))));
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, w, l)
}
fn kind(name: &str, id: &str) -> Option<Kind> {
    let s = format!("{name} {id}").to_lowercase();
    let time_name = name.as_bytes().windows(4).any(|w| w[0].is_ascii_digit() && w[1] == b':' && w[2].is_ascii_digit() && w[3].is_ascii_digit());
    if time_name || ["datetime", "date and time", "clock", "日期", "时间", "時間", "日付"].iter().any(|n| s.contains(n)) {
        Some(Kind::Clock)
    } else if ["quicksettings", "quick settings", "quickactions", "wi-fi", "wifi", "network", "ethernet", "volume", "sound", "网络", "音量", "声音", "網路", "音效", "lautstärke", "réseau", "sonido", "ネットワーク"].iter().any(|n| s.contains(n)) {
        Some(Kind::Quick)
    } else { None }
}
fn valid(r: RECT, b: Bar) -> bool {
    let (w,h) = (r.right-r.left, r.bottom-r.top);
    w > 0 && w <= 600 && h > 0 && h <= 160 && r.left >= b.rect.left && r.right <= b.rect.right && r.top >= b.rect.top && r.bottom <= b.rect.bottom
}
unsafe fn scan() -> Vec<(Bar, windows::Win32::Foundation::HWND)> {
    smooth_platform::taskbar::explorer_bars().into_iter().filter_map(|h| {
        let mut rect = RECT::default();
        GetWindowRect(h, &mut rect).ok()?;
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        (pid != 0 && rect.right > rect.left && rect.bottom > rect.top).then_some((Bar { rect, pid }, h))
    }).collect()
}
/// A temporary clock area while Windows is still constructing its accessibility tree.
fn clock_fallback(b: Bar) -> Option<Target> {
    let height = b.rect.bottom - b.rect.top;
    if height <= 0 || height > 160 { return None; }
    let margin = (height / 6).max(4);
    let width = height * 2;
    Some(Target { rect: RECT { left: (b.rect.right-margin-width).max(b.rect.left), right:b.rect.right-margin, top:b.rect.top, bottom:b.rect.bottom }, kind:Kind::Clock })
}
unsafe fn discover(a: &IUIAutomation, b: Bar, root: windows::Win32::Foundation::HWND) -> Vec<Target> {
    let mut found = Vec::new();
    let Ok(element) = a.ElementFromHandle(root) else { return found };
    let Ok(condition) = a.CreateTrueCondition() else { return found };
    let Ok(all) = element.FindAll(TreeScope_Descendants, &condition) else { return found };
    for i in 0..all.Length().unwrap_or(0).min(1500) {
        let Ok(e) = all.GetElement(i) else { continue };
        let Ok(r) = e.CurrentBoundingRectangle() else { continue };
        if !valid(r,b) || r.right < b.rect.right - (b.rect.bottom-b.rect.top)*12 { continue; }
        let id = e.CurrentAutomationId().map(|s| s.to_string()).unwrap_or_default();
        let name = e.CurrentName().map(|s| s.to_string()).unwrap_or_default();
        if let Some(kind) = kind(&name,&id) { found.push(Target { rect:r, kind }); }
    }
    found
}
unsafe fn probe(a: &IUIAutomation, b: Bar) -> Vec<Target> {
    let mut found = Vec::new();
    let Ok(walker) = a.RawViewWalker() else { return found };
    let height = b.rect.bottom - b.rect.top;
    for dx in (4..(height * 12).min(b.rect.right - b.rect.left)).step_by(12) {
        let p = POINT { x: b.rect.right - dx, y: b.rect.top + height / 2 };
        let Ok(mut e) = a.ElementFromPoint(p) else { continue };
        for _ in 0..7 {
            let name = e.CurrentName().map(|s| s.to_string()).unwrap_or_default();
            let id = e.CurrentAutomationId().map(|s| s.to_string()).unwrap_or_default();
            if let (Some(kind), Ok(rect)) = (kind(&name, &id), e.CurrentBoundingRectangle()) {
                if valid(rect, b) && contains(rect, p) {
                    found.push(Target { rect, kind });
                    break;
                }
            }
            let Ok(parent) = walker.GetParentElement(&e) else { break };
            e = parent;
        }
    }
    found
}

pub fn start(link: crate::jobs::Link) -> Arc<AtomicBool> {
    let running = Arc::new(AtomicBool::new(true));
    let scan_flag = running.clone();
    std::thread::spawn(move || unsafe {
        let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let automation: Option<IUIAutomation> = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok();
        while scan_flag.load(Ordering::Relaxed) {
            let scanned = scan();
            let current: Vec<Bar> = scanned.iter().map(|(b,_)| *b).collect();
            // Publish the bar bounds and a temporary clock target before the slower discovery.
            if let Ok(mut b) = bars().lock() { *b = current.clone(); }
            let initial: Vec<Target> = current.iter().filter_map(|b| clock_fallback(*b)).collect();
            if let Ok(mut t) = targets().lock() { if t.is_empty() { *t = initial; } }
            let mut found = Vec::new();
            for (b,h) in scanned {
                let mut discovered = automation.as_ref().map_or_else(Vec::new, |a| discover(a,b,h));
                if !discovered.iter().any(|t| t.kind == Kind::Quick) || !discovered.iter().any(|t| t.kind == Kind::Clock) {
                    if let Some(a) = &automation { discovered.extend(probe(a,b)); }
                }
                let has_clock = discovered.iter().any(|t| t.kind == Kind::Clock);
                found.extend(discovered);
                if !has_clock {
                    if let Some(t) = clock_fallback(b) { found.push(t); }
                }
            }
            // Prefer real accessibility bounds over the temporary estimate.
            if let Ok(mut t) = targets().lock() { *t = found; }
            for _ in 0..100 {
                if !scan_flag.load(Ordering::Relaxed) { break; }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        drop(automation);
        if initialized { CoUninitialize(); }
    });
    // Observe button transitions independently of the hook. Only coordinates are
    // forwarded for dismissing a panel; taskbar targets retain their toggle behavior.
    let pointer_flag = running.clone();
    let pointer_link = link.clone();
    std::thread::spawn(move || unsafe {
        let buttons = [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON];
        let mut previous = [false; 3];
        while pointer_flag.load(Ordering::Relaxed) {
            for (i, button) in buttons.iter().enumerate() {
                let down = GetAsyncKeyState(button.0 as i32) < 0;
                if down && !previous[i] {
                    let mut p = POINT::default();
                    if GetCursorPos(&mut p).is_ok() {
                        let target = targets().try_lock().ok().is_some_and(|v| v.iter().any(|t| contains(t.rect, p)));
                        if !(target && on_taskbar(p)) {
                            pointer_link.send(crate::jobs::Msg::PointerDown(p.x, p.y));
                        }
                    }
                }
                previous[i] = down;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    });
    let flag = running.clone();
    std::thread::spawn(move || unsafe {
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), None, 0).ok();
        while flag.load(Ordering::Relaxed) {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg,None,0,0,PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if let Some((kind,x,y)) = CLICKED.with(|c| c.take()) {
                match kind {
                    Kind::Quick => link.send(crate::jobs::Msg::Key(smooth_platform::keys::Key::Quick)),
                    Kind::Clock => link.send(crate::jobs::Msg::ClockClick(x,y)),
                }
            }
            if let Some((x,y)) = DOWN.with(|d| d.take()) { link.send(crate::jobs::Msg::PointerDown(x,y)); }
            std::thread::sleep(Duration::from_millis(5));
        }
        if let Some(hook) = hook { let _ = UnhookWindowsHookEx(hook); }
    });
    running
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clock_and_quick_settings_are_distinct() {
        assert_eq!(kind("10:24 AM", ""), Some(Kind::Clock));
        assert_eq!(kind("日期和时间", "SystemTray.DateTime"), Some(Kind::Clock));
        assert_eq!(kind("网络、音量、电池", "SystemTray.QuickActions"), Some(Kind::Quick));
        assert_eq!(kind("File Explorer", ""), None);
    }
}
