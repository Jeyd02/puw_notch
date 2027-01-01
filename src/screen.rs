use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

use windows::core::{w, BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::notch;

pub const WM_SCREENEVENT: u32 = WM_APP + 11;
pub const WM_SCREENS: u32 = WM_APP + 20;
static HOOK_TARGET: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    let _ = PostMessageW(Some(HWND(HOOK_TARGET.load(Ordering::Relaxed) as _)), WM_SCREENEVENT, WPARAM(0), LPARAM(0));
    SHELL_ASK.store(true, Ordering::Relaxed);
    if let Some(thread) = SHELL_THREAD.get() {
        thread.unpark();
    }
}

const OBJID_WINDOW: i32 = 0;
unsafe extern "system" fn on_window_created(_: HWINEVENTHOOK, _: u32, hwnd: HWND, id_object: i32, _: i32, _: u32, _: u32) {
    if id_object == OBJID_WINDOW && crate::activity::is_operation_window(hwnd) {
        crate::system::log("a file operation window was shown");
        crate::activity::wake();
    }
}

static SHELL_ASK: AtomicBool = AtomicBool::new(false);
static SHELL_THREAD: std::sync::OnceLock<std::thread::Thread> = std::sync::OnceLock::new();
const SHELL_IDLE: std::time::Duration = std::time::Duration::from_secs(10);
const SHELL_QUICK: std::time::Duration = std::time::Duration::from_millis(500);
const SHELL_QUICK_ASKS: u32 = 6;

static SHELL_FULLSCREEN: AtomicBool = AtomicBool::new(false);

pub fn watch(hwnd: HWND) {
    HOOK_TARGET.store(hwnd.0 as isize, Ordering::Relaxed);
    let shell = crate::system::spawn("shell-state", || {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let mut quick: u32 = 0;
        loop {
            SHELL_FULLSCREEN.store(ask_shell_fullscreen(), Ordering::Relaxed);
            std::thread::park_timeout(if quick > 0 { SHELL_QUICK } else { SHELL_IDLE });
            quick = if SHELL_ASK.swap(false, Ordering::Relaxed) { SHELL_QUICK_ASKS } else { quick.saturating_sub(1) };
        }
    });
    let _ = SHELL_THREAD.set(shell.thread().clone());
    for event in [0x0003, 0x000B] {
        unsafe { SetWinEventHook(event, event, None, Some(on_event), 0, 0, 2) };
    }
    for event in [EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW] {
        unsafe { SetWinEventHook(event, event, None, Some(on_window_created), 0, 0, 2) };
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Check {
    Fullscreen,
    Busy(bool),
    Unknown,
    Settling,
}

const PILL_H: f32 = 30.0;

fn body_half(pill_w: f32) -> f32 {
    let corner = notch::target(notch::Mode::Collapsed, false)[2];
    (pill_w / 2.0 - corner).max(0.0)
}

fn clip_span(from: i32, to: i32, left: i32, right: i32) -> Option<(i32, i32)> {
    let (from, to) = (from.max(left + 2), to.min(right - 2));
    (to - from >= 4).then_some((from, to))
}

const HTCAPTION: isize = 2;

fn is_empty_title(answer: isize, drag_bar: Option<RECT>, x: i32) -> bool {
    answer == HTCAPTION && drag_bar.is_none_or(|r| x >= r.left && x < r.right)
}

const ALWAYS_BUSY_CLASSES: [&str; 6] = [
    "OpusApp",
    "XLMAIN",
    "PPTFrameClass",
    "Framework::CFrame",
    "ApplicationFrameWindow",
    "WinUIDesktopWin32WindowClass",
];

fn always_busy(class: &str) -> bool {
    ALWAYS_BUSY_CLASSES.contains(&class)
}

fn covers_something(hwnd: HWND, center_x: i32, half: i32, y: i32) -> Option<bool> {
    if always_busy(&class_name(hwnd)) {
        return Some(true);
    }
    let drag_bar = unsafe { FindWindowExW(Some(hwnd), None, w!("DRAG_BAR_WINDOW_CLASS"), None) }.ok().and_then(|bar| {
        let mut r = RECT::default();
        unsafe { GetWindowRect(bar, &mut r) }.ok().map(|_| r)
    });
    for k in -2..=2 {
        let x = center_x + k * half / 2;
        let point = ((y as u16 as isize) << 16) | (x as u16 as isize);
        let mut answer = 0usize;
        let sent = unsafe { SendMessageTimeoutW(hwnd, WM_NCHITTEST, WPARAM(0), LPARAM(point), SMTO_ABORTIFHUNG, 20, Some(&mut answer)) };
        let answer = if sent.0 != 0 {
            answer as i16 as isize
        } else if unsafe { GetLastError() } != ERROR_ACCESS_DENIED {
            return None;
        } else if drag_bar.is_some() {
            HTCAPTION
        } else {
            return Some(true);
        };
        if !is_empty_title(answer, drag_bar, x) {
            return Some(true);
        }
    }
    Some(false)
}

pub fn buried(own: HWND) -> bool {
    unsafe {
        let mut w = own;
        while let Ok(above) = GetWindow(w, GW_HWNDPREV) {
            if above.is_invalid() {
                break;
            }
            let topmost = GetWindowLongPtrW(above, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
            if !topmost && IsWindowVisible(above).as_bool() {
                return true;
            }
            w = above;
        }
        false
    }
}

const SHELL_CLASSES: [&str; 7] = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd", "XamlWindow", "XamlExplorerHostIslandWindow", "Windows.UI.Core.CoreWindow"];

pub fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

pub fn normalize_app_key(raw: &str) -> Option<String> {
    let name = raw.trim().rsplit(['\\', '/']).next()?.trim();
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

pub fn normalize_app_list<'a>(items: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut list = Vec::new();
    for key in items.filter_map(normalize_app_key) {
        if !list.contains(&key) {
            list.push(key);
        }
    }
    list
}

pub fn toggle_app(list: &[String], exe: &str) -> Vec<String> {
    let mut list = normalize_app_list(list.iter().map(String::as_str));
    if let Some(key) = normalize_app_key(exe) {
        match list.iter().position(|app| *app == key) {
            Some(at) => { list.remove(at); }
            None => list.push(key),
        }
    }
    list
}

pub fn app_allowed(exe: Option<&str>, allowlist: &[String]) -> bool {
    exe.and_then(normalize_app_key).is_some_and(|key| allowlist.iter().any(|app| normalize_app_key(app).as_ref() == Some(&key)))
}

struct Process(HANDLE);

impl Drop for Process {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

const UWP_HOST: &str = "applicationframehost.exe";

fn window_pid(hwnd: HWND) -> Option<u32> {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid != 0).then_some(pid)
}

fn process_exe(pid: u32) -> Option<String> {
    let process = Process(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?);
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n) }.ok()?;
    normalize_app_key(&String::from_utf16_lossy(&buf[..n as usize]))
}

struct HostedChild {
    host: u32,
    found: Option<u32>,
}

unsafe extern "system" fn on_child(hwnd: HWND, lp: LPARAM) -> BOOL {
    let search = &mut *(lp.0 as *mut HostedChild);
    search.found = window_pid(hwnd).filter(|pid| *pid != search.host);
    search.found.is_none().into()
}

fn hosted_pid(hwnd: HWND, host: u32) -> Option<u32> {
    let mut search = HostedChild { host, found: None };
    unsafe { let _ = EnumChildWindows(Some(hwnd), Some(on_child), LPARAM(&mut search as *mut HostedChild as isize)); }
    search.found
}

pub fn window_exe(hwnd: HWND) -> Option<String> {
    let pid = window_pid(hwnd)?;
    let exe = process_exe(pid)?;
    if exe != UWP_HOST {
        return Some(exe);
    }
    hosted_pid(hwnd, pid).and_then(process_exe).or(Some(exe))
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n]).trim().to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningApp {
    pub exe: String,
    pub title: String,
}

fn is_listed_window(hwnd: HWND, own: &[HWND]) -> bool {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    !hwnd.is_invalid()
        && !own.contains(&hwnd)
        && unsafe { IsWindowVisible(hwnd) }.as_bool()
        && (style & WS_EX_TOOLWINDOW.0 == 0 || style & WS_EX_APPWINDOW.0 != 0)
        && !is_overlay(hwnd)
        && !SHELL_CLASSES.contains(&class_name(hwnd).as_str())
        && !is_cloaked(hwnd)
}

pub fn running_apps(own: &[HWND]) -> Vec<RunningApp> {
    let mut apps: Vec<RunningApp> = Vec::new();
    for hwnd in windows_top_to_bottom().filter(|w| is_listed_window(*w, own)) {
        let title = window_title(hwnd);
        if title.is_empty() {
            continue;
        }
        if let Some(exe) = window_exe(hwnd).filter(|exe| apps.iter().all(|app| app.exe != *exe)) {
            apps.push(RunningApp { exe, title });
        }
    }
    apps.sort_by(|a, b| a.exe.cmp(&b.exe));
    apps
}

pub fn merge_app_items(running: &[RunningApp], saved: &[String], not_running_note: &str) -> Vec<(String, Option<String>)> {
    let open = running.iter().map(|app| (app.exe.as_str(), app.title.as_str()));
    let closed = saved.iter().map(|exe| (exe.as_str(), not_running_note));
    let mut items = std::collections::BTreeMap::new();
    for (exe, note) in open.chain(closed) {
        if let Some(key) = normalize_app_key(exe) {
            items.entry(key).or_insert_with(|| Some(note.to_string()));
        }
    }
    items.into_iter().collect()
}

pub fn focus_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd).as_bool()
    }
}

fn focus_first(own: &[HWND], wanted: impl Fn(HWND) -> bool) -> bool {
    windows_top_to_bottom().find(|w| is_listed_window(*w, own) && wanted(*w)).is_some_and(focus_window)
}

fn belongs_to(hwnd: HWND, pid: u32) -> bool {
    window_pid(hwnd).is_some_and(|host| host == pid || (process_exe(host).as_deref() == Some(UWP_HOST) && hosted_pid(hwnd, host) == Some(pid)))
}

pub fn focus_pid(pid: u32, own: &[HWND]) -> bool {
    pid != 0 && focus_first(own, |w| belongs_to(w, pid))
}

pub fn focus_exe(exe_hint: &str, own: &[HWND]) -> bool {
    let wanted = exe_candidates(exe_hint);
    !wanted.is_empty() && focus_first(own, |w| window_exe(w).is_some_and(|exe| wanted.contains(&exe)))
}

const KNOWN_PLAYERS: [(&str, &str); 6] = [
    ("chrome", "chrome.exe"),
    ("msedge", "msedge.exe"),
    ("firefox", "firefox.exe"),
    ("308046b0af4a39cb", "firefox.exe"),
    ("itunes", "itunes.exe"),
    ("spotify", "spotify.exe"),
];

pub fn exe_candidates(source_id: &str) -> Vec<String> {
    let id = source_id.trim();
    let name = id.rsplit_once('!').map_or(id, |(_, app)| app);
    if let Some((_, exe)) = KNOWN_PLAYERS.iter().find(|(known, _)| name.eq_ignore_ascii_case(known)) {
        return vec![exe.to_string()];
    }
    normalize_app_key(name).filter(|key| key.len() > 4 && key.ends_with(".exe")).into_iter().collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchPlan {
    ITunes,
    FocusOrShell { exes: Vec<String>, shell: Option<String> },
}

pub fn launch_plan(source_id: &str) -> Option<LaunchPlan> {
    let id = source_id.trim();
    if id.is_empty() {
        return None;
    }
    if [crate::itunes::SOURCE_ID, "iTunes", "iTunes.exe"].iter().any(|name| id.eq_ignore_ascii_case(name)) {
        return Some(LaunchPlan::ITunes);
    }
    let exes = exe_candidates(id);
    let bare_exe = !id.contains(['!', '\\', '/']) && id.to_ascii_lowercase().ends_with(".exe");
    let shell = if bare_exe { exes.first().cloned() } else { Some(format!("shell:AppsFolder\\{id}")) };
    Some(LaunchPlan::FocusOrShell { exes, shell })
}

fn ask_shell_fullscreen() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN || s == QUNS_PRESENTATION_MODE)
}

fn shell_says_fullscreen() -> bool {
    SHELL_FULLSCREEN.load(Ordering::Relaxed)
}

fn covers_monitor(r: RECT, monitor: RECT) -> bool {
    r.left <= monitor.left + 1 && r.top <= monitor.top + 1 && r.right >= monitor.right - 1 && r.bottom >= monitor.bottom - 1
}

fn overhangs_monitor(r: RECT, monitor: RECT) -> bool {
    r.left < monitor.left - 1 || r.top < monitor.top - 1 || r.right > monitor.right + 1 || r.bottom > monitor.bottom + 1
}

fn is_empty(r: RECT) -> bool {
    r.right <= r.left || r.bottom <= r.top
}

fn intersects_top_center(r: RECT, monitor: RECT) -> bool {
    let center_x = monitor.left + (monitor.right - monitor.left) / 2;
    r.left <= center_x && r.right > center_x && r.top <= monitor.top + PILL_H as i32 && r.bottom > monitor.top
}

#[derive(Clone, Copy, Debug)]
struct TopWindow {
    hwnd: HWND,
    rect: RECT,
    zoomed: bool,
}

fn deciding_window(monitor: RECT, windows: &[TopWindow]) -> Option<(&TopWindow, bool)> {
    windows.iter().find_map(|w| {
        let fullscreen = covers_monitor(w.rect, monitor) && !(w.zoomed && overhangs_monitor(w.rect, monitor));
        (fullscreen || (w.zoomed && intersects_top_center(w.rect, monitor))).then_some((w, fullscreen))
    })
}

fn monitor_is_fullscreen(monitor: RECT, windows: &[TopWindow], fg_rect: Option<RECT>, fg_monitor: Option<RECT>, shell_fullscreen: bool, other_monitor_fullscreen: bool) -> bool {
    if let Some((_, fullscreen)) = deciding_window(monitor, windows) {
        return fullscreen;
    }
    if !shell_fullscreen || other_monitor_fullscreen || fg_rect.is_some_and(|r| !is_empty(r)) {
        return false;
    }
    fg_monitor.is_none_or(|on| on == monitor)
}

struct Snapshot {
    fg: Option<(HWND, RECT)>,
    fg_exe: Option<String>,
    fg_monitor: Option<RECT>,
    windows: Vec<TopWindow>,
    shell_fullscreen: bool,
}

impl Snapshot {
    pub fn covering(&self, monitor: RECT) -> Option<HWND> {
        deciding_window(monitor, &self.windows).filter(|(_, fullscreen)| *fullscreen).map(|(w, _)| w.hwnd)
    }
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) }.ok().map(|_| r)
}

fn is_app_window(hwnd: HWND, own: &[HWND]) -> bool {
    !hwnd.is_invalid()
        && !own.contains(&hwnd)
        && unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
        && !SHELL_CLASSES.contains(&class_name(hwnd).as_str())
}

fn is_maximized(hwnd: HWND, rect: RECT) -> bool {
    let zoomed = |w: HWND| unsafe { IsZoomed(w) }.as_bool();
    let lies_over = |owner: &HWND| zoomed(*owner) && window_rect(*owner) == Some(rect);
    zoomed(hwnd) || unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|owner| lies_over(&owner))
}

fn is_overlay(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    style & (WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0) != 0
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe { DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, size_of::<u32>() as u32) }.is_ok() && cloaked != 0
}

const WALK_MAX: usize = 4096;

fn windows_top_to_bottom() -> impl Iterator<Item = HWND> {
    let top = unsafe { GetTopWindow(None) }.ok();
    std::iter::successors(top, |w| unsafe { GetWindow(*w, GW_HWNDNEXT) }.ok()).take_while(|w| !w.is_invalid()).take(WALK_MAX)
}

fn snapshot(own: &[HWND], resolve_fg_exe: bool) -> Snapshot {
    let front = Some(unsafe { GetForegroundWindow() }).filter(|fg| is_app_window(*fg, own));
    let windows = windows_top_to_bottom()
        .filter(|w| is_app_window(*w, own) && (front == Some(*w) || !is_overlay(*w)) && !is_cloaked(*w))
        .filter_map(|hwnd| {
            let rect = window_rect(hwnd).filter(|r| !is_empty(*r))?;
            Some(TopWindow { hwnd, rect, zoomed: is_maximized(hwnd, rect) })
        })
        .collect();
    Snapshot {
        fg: front.and_then(|fg| Some((fg, window_rect(fg)?))),
        fg_exe: front.filter(|_| resolve_fg_exe).and_then(window_exe),
        fg_monitor: front.and_then(|fg| crate::monitor::handle_rect(unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONULL) })),
        windows,
        shell_fullscreen: shell_says_fullscreen(),
    }
}

fn check(snap: &Snapshot, center_x: i32, monitor: RECT, scale: f32, pill_w: f32, sample: bool, last: &mut Option<(isize, RECT)>, other_fullscreen: bool, stay_over: &[String]) -> Check {
    if monitor_is_fullscreen(monitor, &snap.windows, snap.fg.map(|(_, r)| r), snap.fg_monitor, snap.shell_fullscreen, other_fullscreen) {
        return Check::Fullscreen;
    }
    let Some((fg, r)) = snap.fg else { return Check::Busy(false) };
    let seen = Some((fg.0 as isize, r));
    let still = *last == seen;
    *last = seen;
    if !sample {
        return Check::Busy(false);
    }
    if !still {
        return Check::Settling;
    }
    if !reaches_pill(r, center_x, monitor.top, scale, pill_w) || app_allowed(snap.fg_exe.as_deref(), stay_over) {
        return Check::Busy(false);
    }
    let half = (body_half(pill_w) * scale) as i32;
    let y = monitor.top + (PILL_H * scale / 2.0) as i32;
    let asked = std::time::Instant::now();
    let answer = covers_something(fg, center_x, half, y);
    static SAID: AtomicIsize = AtomicIsize::new(0);
    let now = crate::unix_ms() as isize;
    if asked.elapsed().as_millis() > 15 && now - SAID.load(Ordering::Relaxed) > 10_000 {
        SAID.store(now, Ordering::Relaxed);
        crate::system::log(&format!("slow hit test: {} ms, {} ({})", asked.elapsed().as_millis(), class_name(fg), if answer.is_some() { "answered" } else { "timed out" }));
    }
    answer.map_or(Check::Unknown, Check::Busy)
}

#[derive(Clone, Copy)]
pub struct Place {
    pub hwnd: isize,
    pub center_x: i32,
    pub monitor: RECT,
    pub scale: f32,
    pub pill_w: f32,
    pub sample: bool,
}

impl Place {
    fn same_spot(&self, other: &Place) -> bool {
        (self.hwnd, self.monitor, self.scale) == (other.hwnd, other.monitor, other.scale)
    }
}

pub struct Question {
    pub own: Vec<isize>,
    pub monitors: Vec<RECT>,
    pub places: Vec<Place>,
    pub stay_over: Vec<String>,
}

pub struct Answer {
    pub place: Place,
    pub check: Check,
    pub covered_by: Option<isize>,
}

type Seen = Vec<(Place, Option<(isize, RECT)>)>;

fn answer(q: &Question, seen: &mut Seen) -> Vec<Answer> {
    let own: Vec<HWND> = q.own.iter().map(|h| HWND(*h as _)).collect();
    let snap = snapshot(&own, !q.stay_over.is_empty());
    let covered: Vec<RECT> = q.monitors.iter().copied().filter(|r| snap.covering(*r).is_some()).collect();
    let before = std::mem::take(seen);
    q.places
        .iter()
        .map(|p| {
            let mut last = before.iter().find(|(b, _)| b.same_spot(p)).and_then(|(_, last)| *last);
            let elsewhere = covered.iter().any(|r| *r != p.monitor);
            let check = check(&snap, p.center_x, p.monitor, p.scale, p.pill_w, p.sample, &mut last, elsewhere, &q.stay_over);
            seen.push((*p, last));
            Answer { place: *p, check, covered_by: snap.covering(p.monitor).map(|w| w.0 as isize) }
        })
        .collect()
}

pub struct Prober {
    questions: Sender<Question>,
    answers: Arc<Mutex<Vec<Answer>>>,
}

impl Prober {
    pub fn start(host: HWND) -> Self {
        let (questions, asked) = channel::<Question>();
        let answers = Arc::new(Mutex::new(Vec::new()));
        let (found, host) = (answers.clone(), host.0 as isize);
        crate::system::spawn("screen-probe", move || {
            let mut seen = Seen::new();
            while let Ok(first) = asked.recv() {
                let newest = asked.try_iter().last().unwrap_or(first);
                let now = answer(&newest, &mut seen);
                if let Ok(mut found) = found.lock() {
                    *found = now;
                }
                unsafe { let _ = PostMessageW(Some(HWND(host as _)), WM_SCREENS, WPARAM(0), LPARAM(0)); }
            }
        });
        Prober { questions, answers }
    }

    pub fn ask(&self, question: Question) {
        let _ = self.questions.send(question);
    }

    pub fn take(&self) -> Vec<Answer> {
        self.answers.lock().map_or_else(|_| Vec::new(), |mut found| std::mem::take(&mut *found))
    }
}

fn reaches_pill(r: RECT, center_x: i32, top: i32, scale: f32, pill_w: f32) -> bool {
    let half = (body_half(pill_w) * scale) as i32;
    let sh = (PILL_H * scale) as i32;
    r.top <= top + sh && r.bottom > top + 3 && clip_span(center_x - half, center_x + half, r.left, r.right).is_some()
}

#[cfg(test)]
mod tests {
    use super::{always_busy, app_allowed, body_half, check, clip_span, covers_monitor, deciding_window, exe_candidates, focus_exe, focus_pid, focus_window, is_empty_title, launch_plan, merge_app_items, monitor_is_fullscreen, normalize_app_key, normalize_app_list, overhangs_monitor, reaches_pill, toggle_app, window_exe, Check, LaunchPlan, Place, Prober, Question, RunningApp, Snapshot, TopWindow, HTCAPTION, WM_SCREENS};
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::*;

    #[test]
    fn uwp_and_office_titlebars_always_shrink_the_notch() {
        assert!(always_busy("ApplicationFrameWindow"), "Microsoft Store and UWP apps");
        assert!(always_busy("WinUIDesktopWin32WindowClass"), "WinUI 3 apps");
        assert!(always_busy("OpusApp"), "Word");
        assert!(!always_busy("Chrome_WidgetWin_1"));
        assert!(!always_busy("Notepad"));
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn a_bare_bit_of_title_bar_answers_caption_a_tab_does_not() {
        const HTCLIENT: isize = 1;
        assert!(is_empty_title(HTCAPTION, None, 960), "bare title bar (Edge with few tabs, Notepad, Claude)");
        assert!(!is_empty_title(HTCLIENT, None, 960), "a tab or a button answers client");
        let bar = Some(rect(1100, 0, 1920, 32));
        assert!(!is_empty_title(HTCAPTION, bar, 960), "left of the drag bar: a tab");
        assert!(is_empty_title(HTCAPTION, bar, 1500), "inside the drag bar: bare");
        assert!(!is_empty_title(HTCLIENT, bar, 1500), "a button inside the bare part still answers client");
    }

    #[test]
    fn a_window_reaches_the_pill_when_it_covers_the_top_edge_under_it() {
        let on = |r: RECT| reaches_pill(r, 960, 0, 1.0, 150.0);
        assert!(on(rect(0, 0, 1920, 1040)), "maximized");
        assert!(on(rect(0, 0, 960, 1040)), "snapped to the left half, reaching the pill's left half");
        assert!(on(rect(900, 20, 1500, 900)), "a window whose top edge is inside the pill's height");
        assert!(!on(rect(100, 120, 900, 700)), "a window below the pill");
        assert!(!on(rect(0, 0, 500, 700)), "a window beside the pill");
        assert!(!on(rect(0, -800, 1920, 2)), "a window that ends at the very top edge");
    }

    #[test]
    fn a_window_reaches_the_pill_on_a_monitor_left_of_or_above_the_primary() {
        let left = |r: RECT| reaches_pill(r, -1280, 313, 1.0, 150.0);
        assert!(left(rect(-2560, 313, 0, 1753)), "maximized");
        assert!(left(rect(-1300, 330, -500, 900)), "a window whose top edge is inside the pill's height");
        assert!(!left(rect(-2560, 500, 0, 1753)), "a window below the pill");
        assert!(!left(rect(0, 0, 3840, 2160)), "a window on the primary");
        let above = |r: RECT| reaches_pill(r, 960, -1080, 1.5, 150.0);
        assert!(above(rect(0, -1080, 1920, 0)));
        assert!(!above(rect(0, 0, 1920, 1080)), "a window on the monitor below");
    }

    const MAIN: RECT = RECT { left: 0, top: 0, right: 3840, bottom: 2160 };
    const SIDE: RECT = RECT { left: -2560, top: 313, right: 0, bottom: 1753 };

    fn window(rect: RECT) -> TopWindow {
        TopWindow { hwnd: HWND::default(), rect, zoomed: false }
    }

    fn maximized(rect: RECT) -> TopWindow {
        TopWindow { zoomed: true, ..window(rect) }
    }

    fn fullscreen(monitor: RECT, windows: &[TopWindow], shell: bool) -> bool {
        let other = if monitor == MAIN { SIDE } else { MAIN };
        let front = windows.first().map(|w| w.rect);
        monitor_is_fullscreen(monitor, windows, front, None, shell, deciding_window(other, windows).is_some_and(|d| d.1))
    }

    #[test]
    fn a_fullscreen_window_hides_only_the_notch_on_its_own_monitor() {
        for shell in [false, true] {
            for (on, other) in [(MAIN, SIDE), (SIDE, MAIN)] {
                assert!(fullscreen(on, &[window(on)], shell), "on this monitor, shell {shell}");
                assert!(!fullscreen(other, &[window(on)], shell), "on the other monitor, shell {shell}");
            }
            assert!(!fullscreen(SIDE, &[window(rect(-2000, 400, -800, 1200))], shell), "a normal window, shell {shell}");
            for monitor in [MAIN, SIDE] {
                assert!(fullscreen(monitor, &[window(rect(-2560, 0, 3840, 2160))], shell), "a window over both monitors, shell {shell}");
            }
        }
    }

    #[test]
    fn a_film_on_one_monitor_stays_fullscreen_while_the_user_works_on_the_other() {
        let work = [window(rect(200, 200, 1800, 1400)), maximized(rect(-8, -8, 3848, 2120)), window(SIDE)];
        for shell in [false, true] {
            assert!(fullscreen(SIDE, &work, shell), "the film is not the foreground window, shell {shell}");
            assert!(!fullscreen(MAIN, &work, shell), "shell {shell}");
        }
    }

    #[test]
    fn a_fullscreen_window_under_a_maximized_one_no_longer_counts() {
        let over_the_film = maximized(rect(-2568, 305, 8, 1713));
        assert!(!fullscreen(SIDE, &[over_the_film, window(SIDE)], false));
        assert!(fullscreen(SIDE, &[window(SIDE), over_the_film], false), "the film in front of it does");
        assert!(fullscreen(SIDE, &[window(rect(-2000, 400, -800, 1200)), window(SIDE)], false), "a small window over the film does not end it");
        assert!(fullscreen(SIDE, &[maximized(rect(-8, -8, 3848, 2120)), window(SIDE)], false), "nor does one maximized on the other monitor");
        assert!(fullscreen(SIDE, &[maximized(SIDE)], false), "maximized but as large as the monitor: a browser in fullscreen");
        assert!(!fullscreen(SIDE, &[maximized(rect(-2568, 305, 8, 1761))], false), "maximized without a taskbar sticks out");
    }

    #[test]
    fn a_layer_an_app_lays_over_its_maximized_window_is_no_fullscreen_window() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let open = |style, r: RECT, owner| unsafe { CreateWindowExW(WINDOW_EX_STYLE::default(), super::w!("STATIC"), None, style, r.left, r.top, r.right - r.left, r.bottom - r.top, owner, None, None, None) }.unwrap();
        let app = open(WS_POPUP | WS_MAXIMIZE, MAIN, None);
        let app_rect = super::window_rect(app).unwrap();
        let (layer, dialog) = (open(WS_POPUP, app_rect, Some(app)), open(WS_POPUP, rect(200, 200, 900, 700), Some(app)));
        let maximized = |w| super::is_maximized(w, super::window_rect(w).unwrap());
        let found = (maximized(app), maximized(layer), maximized(dialog));
        unsafe { DestroyWindow(app).unwrap() };
        assert_eq!(found, (true, true, false));
    }

    #[test]
    fn the_shell_is_believed_only_for_a_monitor_no_window_explains() {
        let hidden = |monitor, fg_rect, fg_monitor, shell, other| monitor_is_fullscreen(monitor, &[], fg_rect, fg_monitor, shell, other);
        for unknown in [None, Some(RECT::default()), Some(rect(10, 10, 10, 500))] {
            assert!(hidden(SIDE, unknown, None, true, false), "nothing to judge by");
            assert!(!hidden(SIDE, unknown, None, false, false));
            assert!(hidden(SIDE, unknown, Some(SIDE), true, false), "the foreground app is on this monitor");
            assert!(!hidden(MAIN, unknown, Some(SIDE), true, false), "it is on the other one");
            assert!(!hidden(MAIN, unknown, None, true, true), "the other monitor explains the answer");
        }
        assert!(!hidden(SIDE, Some(rect(-2000, 400, -800, 1200)), Some(SIDE), true, false), "a normal window is in front");
    }

    #[test]
    fn a_maximized_window_on_a_monitor_without_a_taskbar_sticks_out_and_a_fullscreen_one_does_not() {
        let side = rect(-2560, 313, 0, 1753);
        let maximized = rect(-2568, 305, 8, 1761);
        assert!(covers_monitor(maximized, side) && overhangs_monitor(maximized, side));
        assert!(!overhangs_monitor(side, side));
        assert!(!overhangs_monitor(rect(-2561, 312, 1, 1754), side), "a pixel of rounding is no frame");
    }

    #[test]
    fn the_checked_span_is_the_pill_body_short_or_long() {
        use crate::notch::{target, Mode};
        assert_eq!(body_half(target(Mode::Collapsed, false)[0]), 61.0);
        assert_eq!(body_half(target(Mode::Collapsed, true)[0]), 94.0);
        assert_eq!(body_half(10.0), 0.0, "never negative");
    }

    #[test]
    fn the_span_is_cut_to_the_window_under_it() {
        assert_eq!(clip_span(900, 1020, 0, 1920), Some((900, 1020)), "window covers it all");
        assert_eq!(clip_span(900, 1020, 950, 1920), Some((952, 1020)), "window starts under the pill");
        assert_eq!(clip_span(900, 1020, 0, 960), Some((900, 958)), "window ends under the pill");
        assert_eq!(clip_span(900, 1020, 1000, 1100), Some((1002, 1020)), "only a sliver");
        assert_eq!(clip_span(900, 1020, 1100, 1900), None, "window entirely beside the pill");
        assert_eq!(clip_span(900, 903, 0, 1920), None, "too narrow to tell anything");
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn an_app_is_known_by_its_lowercase_file_name() {
        for raw in ["Code.exe", "  code.EXE ", r"C:\Program Files\VS Code\Code.exe", "C:/Apps/Code.exe", r"C:\Apps/ code.exe "] {
            assert_eq!(normalize_app_key(raw).as_deref(), Some("code.exe"), "{raw:?}");
        }
        for raw in ["", "  \r\n", r"C:\Apps\", "C:/Apps/ "] {
            assert_eq!(normalize_app_key(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn an_app_list_loses_blanks_and_repeats_but_keeps_its_order() {
        let raw = ["Zed.exe", " ", r"C:\Apps\Code.exe", "", "zed.EXE", "code.exe", "a.exe"];
        assert_eq!(normalize_app_list(raw.into_iter()), names(&["zed.exe", "code.exe", "a.exe"]));
        assert!(normalize_app_list([].into_iter()).is_empty());
    }

    #[test]
    fn toggling_an_app_adds_it_at_the_end_or_takes_every_spelling_of_it_out() {
        let list = names(&["Zed.exe", r"C:\Apps\Code.exe", "code.exe"]);
        assert_eq!(toggle_app(&list, "CODE.exe"), names(&["zed.exe"]));
        assert_eq!(toggle_app(&list, r"D:\A.exe"), names(&["zed.exe", "code.exe", "a.exe"]));
        assert_eq!(toggle_app(&[], "A.exe"), names(&["a.exe"]));
        assert_eq!(toggle_app(&list, " "), names(&["zed.exe", "code.exe"]), "a blank name changes nothing");
    }

    #[test]
    fn an_app_is_allowed_whatever_the_case_or_folder_it_is_listed_with() {
        let list = names(&["", r"C:\Apps\Code.EXE", "zed.exe"]);
        assert!(app_allowed(Some("code.exe"), &list));
        assert!(app_allowed(Some(r"D:\Zed.exe"), &list));
        assert!(!app_allowed(Some("code"), &list), "the whole file name counts");
        assert!(!app_allowed(Some(""), &list), "a blank name never matches a blank entry");
        assert!(!app_allowed(None, &list));
        assert!(!app_allowed(Some("code.exe"), &[]));
    }

    #[test]
    fn a_player_is_known_by_the_file_its_media_id_points_at() {
        for (id, exe) in [
            ("Spotify.exe", "spotify.exe"),
            ("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", "spotify.exe"),
            ("Chrome", "chrome.exe"),
            ("chrome.exe", "chrome.exe"),
            ("MSEdge", "msedge.exe"),
            ("Firefox", "firefox.exe"),
            ("308046B0AF4A39CB", "firefox.exe"),
            ("iTunes", "itunes.exe"),
            (r"C:\Program Files\foobar2000\Foobar2000.exe", "foobar2000.exe"),
            (r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe", "powershell.exe"),
        ] {
            assert_eq!(exe_candidates(id), [exe], "{id}");
        }
        for id in ["", "  ", ".exe", "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic", "MSTeams_8wekyb3d8bbwe!App", "Microsoft.Windows.Explorer"] {
            assert!(exe_candidates(id).is_empty(), "{id:?} names no file for certain");
        }
    }

    #[test]
    fn a_source_is_focused_by_its_file_first_and_started_through_the_shell_otherwise() {
        let plan = |exes: &[&str], shell: &str| Some(LaunchPlan::FocusOrShell { exes: names(exes), shell: Some(shell.into()) });
        let spotify = "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify";
        assert_eq!(launch_plan(spotify), plan(&["spotify.exe"], &format!(r"shell:AppsFolder\{spotify}")));
        assert_eq!(launch_plan("Spotify.exe"), plan(&["spotify.exe"], "spotify.exe"));
        assert_eq!(launch_plan("chrome.exe"), plan(&["chrome.exe"], "chrome.exe"));
        assert_eq!(launch_plan("Chrome"), plan(&["chrome.exe"], r"shell:AppsFolder\Chrome"));
        assert_eq!(launch_plan("MSEdge"), plan(&["msedge.exe"], r"shell:AppsFolder\MSEdge"));
        assert_eq!(launch_plan(" foobar2000.exe "), plan(&["foobar2000.exe"], "foobar2000.exe"));
        assert_eq!(launch_plan("MSTeams_8wekyb3d8bbwe!MSTeams"), plan(&[], r"shell:AppsFolder\MSTeams_8wekyb3d8bbwe!MSTeams"));
        assert_eq!(launch_plan(r"C:\Tools\player.exe"), plan(&["player.exe"], r"shell:AppsFolder\C:\Tools\player.exe"), "a path is never run directly");
        for itunes in ["iTunes", "itunes.exe", crate::itunes::SOURCE_ID] {
            assert_eq!(launch_plan(itunes), Some(LaunchPlan::ITunes), "{itunes}");
        }
        for blank in ["", "  "] {
            assert_eq!(launch_plan(blank), None);
        }
    }

    #[test]
    fn nothing_is_focused_for_a_window_a_process_or_an_app_that_is_not_there() {
        assert!(!focus_window(HWND::default()));
        assert!(!focus_window(HWND(0x7FFF_FFF1 as _)), "a handle of a closed window");
        assert!(!focus_pid(0, &[]) && !focus_pid(u32::MAX, &[]));
        assert!(!focus_exe("", &[]) && !focus_exe("puw-notch-no-such-app.exe", &[]));
    }

    #[test]
    fn the_app_picker_keeps_one_order_whether_an_app_is_ticked_or_not() {
        let app = |exe: &str, title: &str| RunningApp { exe: exe.into(), title: title.into() };
        let running = [app("zed.exe", "main.rs"), app("code.exe", "notes"), app("Code.exe", "second window")];
        let row = |exe: &str, note: &str| (exe.to_string(), Some(note.to_string()));
        let open = [row("code.exe", "notes"), row("zed.exe", "main.rs")];
        assert_eq!(merge_app_items(&running, &[], "Closed"), open);
        for ticked in [&["zed.exe"][..], &["ZED.exe", "code.exe"]] {
            assert_eq!(merge_app_items(&running, &names(ticked), "Closed"), open, "{ticked:?}");
        }
        let saved = names(&["Word.exe", "zed.exe", "a.exe", "word.exe", " "]);
        assert_eq!(merge_app_items(&running, &saved, "Closed"), [row("a.exe", "Closed"), open[0].clone(), row("word.exe", "Closed"), open[1].clone()]);
        assert_eq!(merge_app_items(&[], &[], "Closed"), []);
    }

    #[test]
    fn a_listed_app_keeps_the_full_notch_over_its_window_but_not_over_its_fullscreen_one() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let hwnd = unsafe { CreateWindowExW(WINDOW_EX_STYLE::default(), super::w!("STATIC"), None, WS_POPUP, 0, 0, 100, 100, None, None, None, None) }.unwrap();
        let snap = |r: RECT, exe: Option<&str>| Snapshot { fg: Some((hwnd, r)), fg_exe: exe.map(str::to_string), fg_monitor: Some(MAIN), windows: vec![TopWindow { hwnd, ..window(r) }], shell_fullscreen: false };
        let seen = |snap: &Snapshot, sample: bool, list: &[&str]| {
            let mut last = None;
            let mut ask = || check(snap, 1920, MAIN, 1.0, 150.0, sample, &mut last, false, &names(list));
            (ask(), ask())
        };
        let touching = rect(1000, 0, 3000, 1500);
        let listed = snap(touching, Some("code.exe"));
        let kept = seen(&listed, true, &["zed.exe", "Code.exe"]);
        let others = [seen(&listed, true, &[]), seen(&listed, true, &["zed.exe"]), seen(&snap(touching, None), true, &["code.exe"])];
        let fullscreen = seen(&snap(MAIN, Some("code.exe")), true, &["code.exe"]);
        let exe = window_exe(hwnd);
        unsafe { DestroyWindow(hwnd).unwrap() };
        assert!(matches!(kept, (Check::Settling, Check::Busy(false))));
        for other in others {
            assert!(matches!(other, (Check::Settling, Check::Busy(true))), "an app that is not listed still shrinks the notch");
        }
        assert!(matches!(fullscreen, (Check::Fullscreen, Check::Fullscreen)));
        assert_eq!(exe, normalize_app_key(&std::env::current_exe().unwrap().to_string_lossy()));
        assert_eq!(window_exe(HWND::default()), None);
    }

    fn place(center_x: i32, pill_w: f32) -> Place {
        Place { hwnd: 7, center_x, monitor: rect(-30_000, -30_000, -28_000, -29_000), scale: 1.0, pill_w, sample: false }
    }

    #[test]
    fn a_question_is_answered_from_another_thread_and_only_the_newest_one_counts() {
        unsafe {
            let host = CreateWindowExW(Default::default(), w!("STATIC"), None, WS_POPUP, 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None).unwrap();
            let prober = Prober::start(host);
            assert!(prober.take().is_empty(), "nothing was asked yet");
            for center_x in 1..=20 {
                prober.ask(Question { own: Vec::new(), monitors: Vec::new(), places: vec![place(center_x, 150.0)], stay_over: Vec::new() });
            }
            let asked = std::time::Instant::now();
            let mut newest = None;
            while newest != Some(20) && asked.elapsed().as_secs() < 10 {
                let mut told = MSG::default();
                if PeekMessageW(&mut told, Some(host), WM_SCREENS, WM_SCREENS, PM_REMOVE).as_bool() {
                    for answer in prober.take() {
                        assert_eq!((answer.place.hwnd, answer.check, answer.covered_by), (7, Check::Busy(false), None));
                        assert!(newest < Some(answer.place.center_x), "an older answer never replaces a newer one");
                        newest = Some(answer.place.center_x);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(newest, Some(20));
            assert!(prober.take().is_empty(), "an answer is used once");
            DestroyWindow(host).unwrap();
        }
    }

    #[test]
    fn a_window_keeps_its_history_until_it_moves_to_another_screen() {
        let before = place(0, 150.0);
        assert!(before.same_spot(&place(40, 260.0)), "a pill that grew for music is still the same pill");
        assert!(!before.same_spot(&Place { hwnd: 8, ..before }));
        assert!(!before.same_spot(&Place { scale: 1.5, ..before }));
        assert!(!before.same_spot(&Place { monitor: rect(0, 0, 1920, 1080), ..before }));
    }

    #[test]
    #[ignore]
    fn every_connected_monitor_is_checked_for_fullscreen_windows() {
        unsafe { let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2); }
        let asked = std::time::Instant::now();
        let snap = super::snapshot(&[], true);
        println!("{} windows in {:?}, foreground {:?} of {:?} on {:?}", snap.windows.len(), asked.elapsed(), snap.fg.map(|(fg, _)| super::class_name(fg)), snap.fg_exe, snap.fg_monitor);
        for w in &snap.windows {
            println!("  {} {:?} zoomed {}", super::class_name(w.hwnd), w.rect, w.zoomed);
        }
        for m in crate::monitor::enumerate() {
            println!("{}: covered by {:?}", m.label(), snap.covering(m.rect).map(super::class_name));
        }
        let asked = std::time::Instant::now();
        let apps = super::running_apps(&[]);
        println!("{} apps in {:?}", apps.len(), asked.elapsed());
        for app in apps {
            println!("  {}", app.exe);
        }
    }
}
