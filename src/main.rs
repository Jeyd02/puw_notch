#![windows_subsystem = "windows"]

mod anim;
mod antigravity;
mod approve;
mod audio;
mod calendar;
mod connectivity;
mod music;
mod foobar;
mod focus;
mod health;
mod i18n;
mod icons;
mod itunes;
mod localsend;
mod lyrics;
mod monitor;
mod notch;
mod notch_win;
mod notify;
mod render;
mod robot;
mod screen;
mod hooks;
mod jsonedit;
mod settings_win;
mod status;
mod system;
mod task;
mod task_alert;
mod todo;
mod usage;
mod usb;
mod weather;
mod wireferry;
mod activity;

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{RegisterPowerSettingNotification, POWERBROADCAST_SETTING};
use windows::Win32::System::Threading::{CreateMutexW, CreateWaitableTimerExW, GetCurrentProcess, SetWaitableTimer, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS, ProcessPowerThrottling, SetProcessInformation, INFINITE, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use connectivity::{Event, Net, RadioType, WM_CONN};
use notch::{Mode, ALERT_MS, DWELL_MS, STATUS_MS};
use notch_win::{Look, NotchWin, Want};
use music::WM_MUSIC;
use i18n::{fill, tr};
use audio::{WM_MIC, WM_MIC_FOUND, WM_VOLUME};
use status::{WM_LOCKKEY, WM_VOLUMEKEY};
use screen::{WM_SCREENEVENT, WM_SCREENS};
use notify::{Row, RowState, Toast};
use weather::WM_WEATHER;
use focus::Focus;
use render::{Bubble, BubbleKind, Button, Card, HealthView, ListView, Page, View, LIST_ROWS, NOTE_ROWS, PAGES};

const WM_TRAY: u32 = WM_APP + 1;
const WM_AUTOSTART_DONE: u32 = WM_APP + 16;
const WM_RELAYOUT: u32 = WM_APP + 19;
const WM_MOUSELEAVE: u32 = 0x02A3;
const HOST_CLASS: PCWSTR = w!("PuwNotchHost");
const T_CHECK: usize = 2;
const T_DWELL: usize = 3;
const T_ALERT: usize = 4;
const T_CARET: usize = 6;
const T_SETTLE: usize = 7;
const T_CONN: usize = 8;
const CONN_MS: u32 = 1500;
const NOTE_MS: u32 = 3500;
const SETTLE_MS: u32 = 120;
const NOTES_MAX: usize = 30;
const CARET_MS: u32 = 530;
const CHECK_MS: u32 = 500;
const CHECK_IDLE_MS: u32 = 2000;
static ACTIVITY_SHOWN: AtomicBool = AtomicBool::new(true);
static RELAYOUT_DUE: AtomicBool = AtomicBool::new(false);
const TRIM_TICKS: u32 = 10;
const RETRIM_TICKS: u32 = 120;
const PAGE_TRIM_TICKS: u32 = 4;

fn trim_due(still: u32, after: u32) -> bool {
    still == after || (still > after && still % RETRIM_TICKS == 0)
}
const SLOW_TICK_US: u32 = 8_000;
const FRAME_STALL_MS: u32 = 50;
const TIMED_FRAME_MS: u32 = 16;
const MAX_WAITABLES: usize = 62;
const PRECISE_WAIT_MS: u32 = 32;
const LIQUID_FAST_MS: u32 = 8;
const LIQUID_IDLE_MS: u32 = 250;
const LIQUID_BURST: Duration = Duration::from_millis(300);

fn liquid_poll_ms(now: Instant, fast_until: Instant) -> u32 {
    if now < fast_until { LIQUID_FAST_MS } else { LIQUID_IDLE_MS }
}
static BEAT: AtomicU64 = AtomicU64::new(0);
static WHERE: AtomicU8 = AtomicU8::new(0);
const STALL_MS: u64 = 6000;

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn watchdog() {
    crate::system::spawn("watchdog", || {
        let mut said = false;
        loop {
            std::thread::sleep(Duration::from_secs(4));
            let (beat, here) = (BEAT.load(Ordering::Relaxed), WHERE.load(Ordering::Relaxed));
            if beat == 0 {
                continue;
            }
            let late = unix_ms().saturating_sub(beat);
            if late > STALL_MS && !said {
                said = true;
                system::log(&format!("window not answering for {} s (mode {}, page {})", late / 1000, here / 16, PAGES.get((here % 16) as usize).map_or("?", |p| p.name())));
            } else if late <= STALL_MS && said {
                said = false;
                system::log("window answers again");
            }
        }
    });
}
const MENU_SETTINGS: usize = 10;
const MENU_QUIT: usize = 12;
const MENU_ABOUT: usize = 16;
const REPO_URL: &str = "https://github.com/erikpuw/puw_notch";
const DONATE_URL: &str = "https://paypal.me/erikpuw";

struct SeekDrag {
    track: music::Track,
}

impl SeekDrag {
    fn new(track: &music::Track) -> Option<Self> {
        (track.can_seek && track.duration_ms > 0).then(|| Self { track: track.clone() })
    }

    fn update(&mut self, cx: f32, scale: f32, x: f32, wide: bool) {
        self.track.position_ms = render::seek_at(cx, scale, x, self.track.duration_ms, wide);
        self.track.at = None;
    }

    fn current(&self, track: Option<&music::Track>) -> bool {
        track.is_some_and(|t| t.can_seek && t.duration_ms > 0 && t.art_key == self.track.art_key && t.same_media(&self.track))
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct RowEdit {
    owner: HWND,
    row: usize,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct OpenWork {
    pill: bool,
    music: bool,
    usage: bool,
    localsend: bool,
}

fn open_work(windows: impl Iterator<Item = (Mode, bool, Page)>) -> OpenWork {
    let mut work = OpenWork::default();
    for (mode, hidden, page) in windows {
        let open = render::visible_page(mode, hidden, page);
        work.pill |= !hidden && matches!(mode, Mode::Collapsed | Mode::Peek);
        work.music |= open == Some(Page::Music);
        work.usage |= open == Some(Page::Usage);
        work.localsend |= open == Some(Page::LocalSend) && render::page_shown(Page::LocalSend);
    }
    work
}

struct App {
    host: HWND,
    windows: Vec<NotchWin>,
    look: Look,
    minimal: bool,
    hud_size: notch::HudSize,
    nav_always: bool,
    nav_labels: bool,
    stay_over: Vec<String>,
    open_apps: bool,
    share_localsend: bool,
    share_wireferry: bool,
    listed_apps: Vec<settings_win::AppItem>,
    live: bool,
    work: OpenWork,
    monitor_choice: monitor::Choice,
    monitors: Vec<monitor::Monitor>,
    monitors_missing: usize,
    monitor_fallback: bool,
    taskbar_created: u32,
    time: String,
    date: String,
    battery: Option<system::Battery>,
    notifications: notify::Watcher,
    banner: Option<Toast>,
    banner_at: Instant,
    banner_paused: bool,
    usb_last: Option<(String, usb::Change, Instant)>,
    last_brightness: Option<u8>,
    audio: audio::Mixer,
    prober: screen::Prober,
    display_lit: bool,
    mic_muted: Option<bool>,
    ticks: u8,
    check_ms: u32,
    music: music::Music,
    usage: usage::Monitor,
    approve: approve::Server,
    approval: Option<approve::Pending>,
    hook_error: Option<String>,
    usage_watch: usage::Watch,
    usage_alerts: Vec<usage::Alert>,
    conn_queue: Vec<Toast>,
    conn_busy: bool,
    conn_list: Option<ConnList>,
    vpn_was_up: bool,
    vpn_lost: Option<Instant>,
    track: Option<music::Track>,
    robot_on: bool,
    paused_since: Option<Instant>,
    started: Instant,
    last_slow_tick: Option<Instant>,
    todo: todo::Todo,
    tasks: task::Tasks,
    task_alert: Option<task_alert::Alert>,
    settings_win: Option<settings_win::SettingsWin>,
    task_pending: Vec<usize>,
    task_minute: u64,
    today: u32,
    draft: String,
    editing_hwnd: Option<HWND>,
    edit_item: Option<RowEdit>,
    caret: bool,
    notes: Vec<notify::Note>,
    health: health::Health,
    activity: activity::Watch,
    reminder: Option<BubbleKind>,
    task_bubble: Option<(Option<f32>, &'static str)>,
    task_target: Option<activity::ActivityTarget>,
    focus: Focus,
    prev_foreground: HWND,
    high_surrogate: Option<u16>,
    weather: weather::Weather,
    wx: weather::State,
    city_draft: String,
    awaiting_city: bool,
    unit: weather::Unit,
    sun_view: bool,
    unit_chosen: bool,
    localsend: localsend::LocalSend,
    picker_from: Option<HWND>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

impl App {
    fn window_at(&self, hwnd: HWND) -> Option<usize> {
        self.windows.iter().position(|w| w.hwnd == hwnd)
    }

    fn all_hidden(&self) -> bool {
        self.windows.iter().all(|w| w.hidden)
    }

    fn in_alert(&self) -> bool {
        self.windows.iter().any(NotchWin::in_alert)
    }

    fn has_room(&self) -> bool {
        self.windows.iter().any(NotchWin::has_room)
    }

    fn apply_look(&mut self) {
        for w in &mut self.windows {
            self.look.apply(&mut w.renderer);
            w.renderer.open_apps = self.open_apps;
            w.renderer.nav_labels = self.nav_labels;
        }
    }

    fn list_monitors(&mut self) -> Vec<monitor::Monitor> {
        let listed = monitor::enumerate();
        if !listed.is_empty() {
            self.monitors = listed;
        }
        let set = monitor::resolve_many(&self.monitors, &self.monitor_choice);
        (self.monitors_missing, self.monitor_fallback) = (set.missing, set.fallback);
        if set.monitors.is_empty() { vec![monitor::primary_fallback()] } else { set.monitors.into_iter().cloned().collect() }
    }

    fn reconcile_monitors(&mut self, reset_liquid: bool) {
        let missing_before = self.monitors_missing;
        let wanted = self.list_monitors();
        if self.monitors_missing != missing_before {
            system::log(&format!("saved monitors disconnected: {}{}", self.monitors_missing, if self.monitor_fallback { ", using the primary" } else { "" }));
        }
        let open: Vec<&str> = self.windows.iter().map(|w| w.monitor_id.as_str()).collect();
        let plan = monitor::reuse_plan(&open, &wanted.iter().map(|m| m.id.as_str()).collect::<Vec<_>>());
        let leaving: Vec<HWND> = (0..self.windows.len()).filter(|i| !plan.contains(&Some(*i))).map(|i| self.windows[i].hwnd).collect();
        self.leave_editing(&leaving);
        let alerting = self.approval.is_some() || self.in_alert();
        let mut before: Vec<Option<NotchWin>> = std::mem::take(&mut self.windows).into_iter().map(Some).collect();
        let kept: Vec<Option<NotchWin>> = plan.into_iter().map(|at| at.and_then(|i| before[i].take())).collect();
        drop(before);
        let mut fresh = Vec::new();
        for (on, kept) in wanted.iter().zip(kept) {
            let (w, changed) = match kept {
                Some(mut w) => {
                    let moved = w.place(on, self.hud_size, reset_liquid);
                    (w, moved)
                }
                None => match self.open_window(on, alerting) {
                    Ok(w) => (w, true),
                    Err(e) => {
                        system::log(&format!("no notch on {} {}: {e}", on.device, on.label()));
                        continue;
                    }
                },
            };
            fresh.push(changed);
            self.windows.push(w);
        }
        self.check_screens();
        for (at, changed) in fresh.into_iter().enumerate() {
            self.redraw(at);
            if changed {
                self.kick(at);
            }
            let w = &self.windows[at];
            if !w.hidden {
                unsafe { let _ = ShowWindow(w.hwnd, SW_SHOWNOACTIVATE); }
            }
        }
        self.refresh_settings_win();
    }

    fn open_window(&self, on: &monitor::Monitor, alerting: bool) -> windows::core::Result<NotchWin> {
        let mut w = NotchWin::open(on, &self.look, self.minimal, self.hud_size)?;
        w.notch.set_live(self.live);
        w.display_lit = self.display_lit;
        w.renderer.open_apps = self.open_apps;
        w.renderer.nav_labels = self.nav_labels;
        w.renderer.localsend = self.localsend.snapshot();
        show_usage(&mut w, &self.usage.snapshot());
        if let Some(t) = self.banner.as_ref().filter(|_| alerting) {
            w.raise(t, None);
        }
        Ok(w)
    }

    fn refresh_settings_win(&mut self) {
        if self.settings_win.is_some() {
            let model = self.settings_model();
            if let Some(win) = &mut self.settings_win {
                win.model = model;
                win.draw();
            }
        }
    }

    fn choose_monitor(&mut self, choice: monitor::Choice) {
        if self.monitor_choice.same(&choice) {
            return;
        }
        self.monitor_choice = choice;
        system::save_settings(self.settings());
        self.reconcile_monitors(false);
    }

    fn sync_page_work(&mut self) {
        let work = open_work(self.windows.iter().map(|w| (w.notch.mode, w.hidden, w.page)));
        self.music.set_pill_visible(work.pill);
        if work != self.work {
            self.work = work;
            self.music.set_page_open(work.music);
            self.usage.set_page_open(work.usage);
            self.localsend.set_page_open(work.localsend);
        }
        let mut wants_notes = false;
        for w in &mut self.windows {
            let page = render::visible_page(w.notch.mode, w.hidden, w.page);
            if w.active_page != page {
                w.active_page = page;
                let notes = page.is_some() && render::page_shown(Page::Notify);
                w.renderer.set_page_open(notes);
                wants_notes |= notes;
                if page == Some(Page::LocalSend) {
                    w.renderer.localsend = self.localsend.snapshot();
                }
            }
        }
        if wants_notes {
            self.refresh_notes();
        }
    }

    fn redraw_all(&mut self) {
        for at in 0..self.windows.len() {
            self.redraw(at);
        }
    }

    fn redraw_resting(&mut self) {
        for at in 0..self.windows.len() {
            if !self.windows[at].animating {
                self.redraw(at);
            }
        }
    }

    fn show_bubble_change(&mut self) {
        let want = self.bubble_wanted();
        for at in 0..self.windows.len() {
            if self.windows[at].animating {
                continue;
            }
            if self.windows[at].sync_bubble(want) {
                self.kick(at);
            } else {
                self.redraw(at);
            }
        }
    }

    fn mark_dirty(&mut self, at: usize) {
        let w = &mut self.windows[at];
        w.dirty |= !w.in_motion();
    }

    fn flush_dirty(&mut self) {
        for at in 0..self.windows.len() {
            if self.windows[at].dirty && !self.windows[at].in_motion() {
                self.redraw(at);
            }
        }
        if let Some(alert) = self.task_alert.as_mut().filter(|a| a.dirty && !a.animating()) {
            alert.draw(&self.tasks, system::now_stamp());
        }
        if let Some(win) = self.settings_win.as_mut().filter(|win| win.dirty && !win.animating) {
            win.draw();
        }
    }

    fn redraw(&mut self, at: usize) {
        self.windows[at].dirty = false;
        self.sync_page_work();
        if self.windows[at].is_gone() { return; }
        let want = self.bubble_wanted();
        if self.windows[at].sync_bubble(want) {
            self.kick(at);
        }
        let (row, scroll) = (self.row_edit(at), self.scroll(at));
        let editing = self.edits(at);
        let foreign_row = self.edit_item.is_some() && row.is_none();
        let w = &mut self.windows[at];
        if w.notch.mode != Mode::Expanded {
            w.page_since = Instant::now();
        }
        let eyes = w.robot_eyes(self.battery);
        let (x, y, width, height) = w.win;
        let now = system::now_stamp();
        let cal = w.cal_view(now);
        let view = View {
            mode: w.notch.mode,
            size: w.notch.size(),
            goal: w.notch.goal(),
            time: &self.time,
            date: &self.date,
            battery: self.battery,
            banner: self.banner.as_ref(),
            music: w.seek_drag.as_ref().map(|drag| &drag.track).or(self.track.as_ref()),
            live: w.notch.live,
            robot: eyes,
            phase: self.started.elapsed().as_secs_f32(),
            banner_age: self.banner_at.elapsed().as_secs_f32(),
            lyrics: w.lyrics_wide(),
            hovered: w.hovered_button,
            page: w.page,
            morph: w.page_morph(),
            list: ListView {
                counts: self.todo.counts(self.today),
                remind_before: self.todo.remind_before,
                now,
                draft: if w.page == Page::Weather { &self.city_draft } else if foreign_row { "" } else { &self.draft },
                editing,
                edit_item: row,
                caret: self.caret,
                scroll,
                note_pos: w.note_pos,
            },
            todos: &self.todo.items,
            notes: &self.notes,
            focus: &self.focus, health: HealthView { h: &self.health, now: todo::minutes(now), minute_of_day: minute_of_day(now), settings: w.settings_open },
            weather: &self.wx,
            page_age: w.page_since.elapsed().as_secs_f32(),
            chart_age: w.page_since.max(w.chart_since).elapsed().as_secs_f32(),
            unit: self.unit, sun_view: self.sun_view, cal,
            task: render::TaskView { tasks: Some(&self.tasks), now, sel: w.task_sel, pick: (w.settings_open == Some(Card::TaskDate)).then_some(w.task_pick) },
            bubble: w.bubble_kind.filter(|_| !w.notch.bubble_gone()).map(|kind| Bubble { kind, t: w.notch.bubble(), size: w.notch.bubble_size(), age: w.bubble_since.elapsed().as_secs_f32() }),
        };
        w.renderer.banner_queued = self.conn_queue.iter().filter(|t| t.kind() == notify::BannerKind::Notification).count();
        w.renderer.banner_swap = if w.renderer.banner_prev.is_some() { banner_swap(self.banner_at) } else { 1.0 };
        w.icons_morphing = w.renderer.present(w.hwnd, x, y, width, height, w.scale, &view).unwrap_or(false);
        if w.icons_morphing && !w.in_motion() {
            self.kick(at);
        }
    }

    fn focus_ring_only(&mut self, at: usize) -> bool {
        let now = Instant::now();
        let mins = self.focus.remaining(now).as_secs().div_ceil(60);
        let fill = self.focus.fill(self.focus.seg, now);
        let w = &mut self.windows[at];
        let same_figure = std::mem::replace(&mut w.focus_mins, mins) == mins;
        let bubble_only = w.notch.mode != Mode::Expanded && !w.animating && w.bubble_kind == Some(BubbleKind::Focus);
        same_figure && bubble_only && w.renderer.ring_frame(fill).unwrap_or(false)
    }

    fn wait_mode(&self) -> WaitMode {
        let now = Instant::now();
        let alert = self.task_alert.as_ref().map(|a| a.want(now));
        let settings = self.settings_win.as_ref().map(|win| win.want());
        wait_for(self.windows.iter().map(|w| w.want(now)).chain(alert).chain(settings))
    }

    fn on_wait_ready(&mut self, signaled: Option<HANDLE>) {
        let now = Instant::now();
        for at in 0..self.windows.len() {
            if self.windows[at].is_due(now, signaled) {
                self.step_window(at, now);
            }
        }
        if let Some(alert) = self.task_alert.as_mut().filter(|a| a.is_due(now, signaled)) {
            alert.draw(&self.tasks, system::now_stamp());
        }
        if let Some(win) = self.settings_win.as_mut().filter(|win| win.is_due(now, signaled)) {
            win.step(monitor::under_window(&self.monitors, win.hwnd).and_then(|m| m.refresh_period_s()));
        }
    }

    fn step_window(&mut self, at: usize, now: Instant) {
        let w = &mut self.windows[at];
        if w.animating {
            self.frame(at);
            return;
        }
        w.last_frame = now;
        if w.liquid_due(now) {
            w.liquid_polled = now;
            if w.renderer.poll_liquid_backdrop() {
                w.bump_liquid_poll();
                if !w.renderer.glass_frame().unwrap_or(false) {
                    self.redraw(at);
                    return;
                }
            }
        }
        if w.halo_live() && w.halo_due() && !w.renderer.halo_frame().unwrap_or(false) {
            self.redraw(at);
        }
    }

    fn bubble_wanted(&self) -> Option<BubbleKind> {
        self.localsend
            .bubble_progress()
            .map(BubbleKind::LocalSend)
            .or(self.reminder)
            .or(self.task_bubble.map(|(p, glyph)| BubbleKind::Task(p, glyph)))
            .or(self.focus.running().then_some(BubbleKind::Focus))
    }

    fn bubble_click(&mut self, at: usize, x: f32, y: f32) -> bool {
        let Some(kind) = self.windows[at].bubble_kind.filter(|_| self.windows[at].renderer.bubble_hit(x, y)) else { return false };
        let page = match kind {
            BubbleKind::Focus => Page::Focus,
            BubbleKind::Drink | BubbleKind::Stand => {
                self.reminder = None;
                Page::Health
            }
            BubbleKind::Task(..) => {
                if let Some(target) = self.task_target.as_ref().filter(|_| self.open_apps) {
                    self.open_activity(target);
                }
                return true;
            }
            BubbleKind::LocalSend(_) => Page::LocalSend,
        };
        if render::page_shown(page) {
            self.leave_editing(&[self.windows[at].hwnd]);
            self.open_page(at, page);
        }
        self.kick(at);
        self.redraw_resting();
        true
    }

    fn kick(&mut self, at: usize) {
        self.sync_page_work();
        self.windows[at].start_motion();
        self.sync_check_timer();
    }

    fn kick_all(&mut self) {
        self.sync_page_work();
        for w in &mut self.windows {
            w.start_motion();
        }
        self.sync_check_timer();
    }

    fn sync_check_timer(&mut self) {
        let playing = self.track.as_ref().is_some_and(|t| t.playing);
        let idle = !self.focus.running()
            && self.task_bubble.is_none()
            && self.conn_queue.is_empty()
            && self.approval.is_none()
            && self.windows.iter().all(|w| w.notch.is_settled_rest() && !w.animating && !w.bars_active(playing));
        let want = if idle { CHECK_IDLE_MS } else { CHECK_MS };
        if want != self.check_ms {
            self.check_ms = want;
            unsafe { SetTimer(Some(self.host), T_CHECK, want, None) };
        }
    }

    fn settings(&self) -> system::Settings {
        system::Settings { pages: render::pages_on(), nav_always: self.nav_always, nav_labels: self.nav_labels, minimal: self.minimal, lang: i18n::lang(), robot: self.robot_on, volume_keys: status::taking_volume_keys(), style: self.look.style, hud_size: self.hud_size, approve: self.approve.is_enabled(), place: self.wx.place.clone(), unit: self.unit_chosen.then_some(self.unit), sun_view: self.sun_view, notes_cleared: self.notifications.cleared(), activity: self.activity.enabled, open_apps: self.open_apps, share_localsend: self.share_localsend, share_wireferry: self.share_wireferry, glass: self.look.glass, glass_style: self.look.glass_style, theme: self.look.theme, glass_tint: self.look.glass_tint, glass_blur: self.look.glass_blur, monitor: self.monitor_choice.clone(), stay_over: self.stay_over.clone() }
    }

    fn refresh_robot(&mut self) {
        let idle = idle_seconds();
        for at in 0..self.windows.len() {
            let w = &mut self.windows[at];
            let allowed = self.robot_on && !w.hidden && w.notch.mode == Mode::Collapsed && !w.notch.live;
            if w.robot.update(idle, allowed) || (w.bars_active(false) && !w.animating) {
                self.kick(at);
            }
        }
    }

    fn frame(&mut self, at: usize) {
        let now = Instant::now();
        let want = self.bubble_wanted();
        let playing = self.track.as_ref().is_some_and(|t| t.playing);
        let w = &mut self.windows[at];
        let period = w.refresh_period;
        let gap = if std::mem::take(&mut w.fresh_motion) { first_gap(period) } else { (now - w.last_frame).as_secs_f32() };
        let dt = pace_dt(gap, period);
        w.last_frame = now;
        let limit = 0.08;
        if gap > limit && w.last_gap_log.is_none_or(|t| t.elapsed().as_secs() >= 10) {
            w.last_gap_log = Some(now);
            system::log(&format!("late frame: {:.0} ms (mode {:?}, page {})", gap * 1000.0, w.notch.mode, w.page.name()));
        }
        if w.notch.mode != Mode::Expanded {
            w.lyrics_open = false;
            w.renderer.nav_open = false;
        } else if self.nav_always {
            w.renderer.nav_open = true;
        }
        w.notch.set_wide(w.lyrics_wide());
        let [pw, ph] = render::panel_size(w.page);
        w.notch.set_panel([pw, ph + if w.renderer.nav_open { render::nav_extra(w.renderer.nav_labels) } else { 0.0 }]);
        w.sync_bubble(want);
        let mut moving = w.notch.step(dt);
        if w.is_gone() {
            w.motion.reset();
            unsafe { let _ = ShowWindow(w.hwnd, SW_HIDE); }
            w.renderer.set_moving(false);
            (w.animating, w.ambient) = (false, false);
            self.settle_banner(at);
            return;
        }
        if let Some(line) = w.motion.sample(moving, gap, period, w.notch.mode) {
            system::log(&line);
        }
        let goal = w.note_scroll as f32;
        if w.note_pos != goal {
            w.note_pos = anim::follow(w.note_pos, goal, dt, anim::LIST_GLIDE_RATE);
            if (goal - w.note_pos).abs() < 0.01 {
                w.note_pos = goal;
            }
            moving = true;
        }
        let morphing = w.page_morph().is_some_and(|m| !m.done());
        if !morphing {
            w.page_anim = None;
        }
        let banner_swapping = w.renderer.banner_prev.is_some() && banner_swap(self.banner_at) < 1.0;
        if !banner_swapping {
            w.end_banner_swap();
        }
        w.renderer.set_moving(moving);
        self.redraw(at);
        if !moving && !self.windows[at].in_alert() && self.banner.is_some() {
            self.settle_banner(at);
        }
        let w = &mut self.windows[at];
        let in_motion = moving || morphing || banner_swapping || w.icons_morphing;
        w.ambient = !in_motion && (w.bars_active(playing) || (w.renderer.slow_frames && w.display_lit));
        if in_motion || w.ambient {
            return;
        }
        w.animating = false;
        w.rested = 0;
        w.renderer.release_unseen(render::visible_page(w.notch.mode, w.hidden, w.page));
    }

    fn settle_banner(&mut self, at: usize) {
        let w = &mut self.windows[at];
        if w.in_alert() || self.banner.is_none() {
            return;
        }
        w.end_banner_swap();
        w.renderer.forget_morph("banner");
        if self.approval.is_none() && !self.windows.iter().any(|w| w.in_alert() || !w.notch.is_settled()) {
            self.banner = None;
            self.banner_paused = false;
            self.activity.forget();
        }
    }

    fn trim_memory(&mut self, at: usize) {
        let w = &mut self.windows[at];
        w.renderer.release_unseen(render::visible_page(w.notch.mode, w.hidden, w.page));
        w.renderer.trim_gpu();
        if !self.windows.iter().any(|w| w.animating) {
            unsafe { let _ = windows::Win32::System::Threading::SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX); }
        }
    }

    fn refresh_music(&mut self) {
        self.track = self.music.snapshot().filter(|_| render::page_shown(Page::Music));
        let playing = self.track.as_ref().is_some_and(|t| t.playing);
        self.paused_since = if self.track.is_some() && !playing { Some(self.paused_since.unwrap_or_else(Instant::now)) } else { None };
        self.live = music::shows_pill(playing, self.paused_since.map(|t| t.elapsed()));
        for at in 0..self.windows.len() {
            let w = &mut self.windows[at];
            if w.seek_drag.as_ref().is_some_and(|drag| !drag.current(self.track.as_ref())) {
                w.cancel_seek();
            }
            if w.notch.set_live(self.live) || (w.bars_active(playing) && !w.animating) {
                self.kick(at);
            }
        }
    }

    fn pin_nav(&mut self, at: usize) {
        let w = &mut self.windows[at];
        if self.nav_always && w.notch.mode == Mode::Expanded {
            w.renderer.nav_open = true;
        }
    }

    fn open_page(&mut self, at: usize, page: Page) {
        self.windows[at].open_page(page);
        self.pin_nav(at);
    }

    fn set_nav(&mut self, at: usize, open: bool) {
        if std::mem::replace(&mut self.windows[at].renderer.nav_open, open) != open {
            system::log(if open { "page icons shown" } else { "page icons hidden" });
            self.kick(at);
        }
    }

    fn display_changed(&mut self, lit: bool) {
        self.display_lit = lit;
        for w in &mut self.windows {
            w.display_lit = lit;
        }
        self.refresh_music();
        self.refresh_robot();
        self.sync_check_timer();
    }

    fn mic_changed(&mut self, muted: bool) {
        if self.mic_muted.replace(muted) == Some(muted) {
            return;
        }
        let (title, icon) = if muted { (tr("Đã tắt mic", "Mic off"), render::ICON_MIC_OFF) } else { (tr("Đã bật mic", "Mic on"), render::ICON_MIC) };
        self.show_banner(status_toast("Mic", title.to_string(), "", None, icon), STATUS_MS);
    }

    fn usb_changed(&mut self, change: usb::Change, path: &str) {
        let Some(id) = usb::instance_id(path) else { return };
        let now = Instant::now();
        if usb::is_root_hub(path) || usb::is_repeat(self.usb_last.as_ref(), &id, change, now) {
            return;
        }
        self.usb_last = Some((id, change, now));
        let (state, icon) = match change {
            usb::Change::Arrived => (tr("Đã kết nối", "Connected"), render::ICON_USB),
            usb::Change::Removed => (tr("Đã ngắt kết nối", "Disconnected"), render::ICON_USB_OUT),
        };
        self.show_banner(status_toast("USB", usb::device_name(path), state, None, icon), ALERT_MS);
    }

    fn release_stale_hover(&mut self, at: usize) {
        let lbtn_down = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0;
        let typing = self.edits(at) && matches!(self.windows[at].page, Page::Todo | Page::Weather);
        let files_welcome = lbtn_down && render::page_shown(Page::LocalSend) && self.banner_target(at).is_none() && self.approval.is_none();
        let w = &mut self.windows[at];
        if w.seek_drag.is_some() && !lbtn_down {
            w.cancel_seek();
        }
        if files_welcome && w.seek_drag.is_none() && w.has_room() && w.cursor_inside() {
            self.open_page(at, Page::LocalSend);
            self.kick(at);
            return;
        }
        if w.seek_drag.is_some() || !notch::hover_stale(w.notch.mode, w.hover_in, typing, w.cursor_inside()) {
            return;
        }
        w.hover_in = false;
        w.tracking = false;
        w.hovered_button = None;
        w.stop_dwell();
        w.notch.on_leave();
        self.kick(at);
    }

    fn beat(&mut self) {
        BEAT.store(unix_ms(), Ordering::Relaxed);
        if let Some(w) = self.windows.iter().find(|w| w.notch.mode == Mode::Expanded).or(self.windows.first()) {
            WHERE.store(w.notch.mode as u8 * 16 + PAGES.iter().position(|p| *p == w.page).unwrap_or(0) as u8, Ordering::Relaxed);
        }
        self.windows.iter_mut().for_each(NotchWin::log_panel);
    }

    fn own_windows(&self) -> Vec<HWND> {
        let settings = self.settings_win.as_ref().map(|win| win.hwnd);
        let alert = self.task_alert.as_ref().map(|alert| alert.hwnd);
        self.windows.iter().map(|w| w.hwnd).chain([self.host]).chain(settings).chain(alert).collect()
    }

    fn refresh_app_list(&mut self) {
        let running = screen::running_apps(&self.own_windows());
        let items = screen::merge_app_items(&running, &self.stay_over, tr("Không chạy", "Not running"));
        self.listed_apps = items.into_iter().map(|(exe, note)| settings_win::AppItem { exe, note }).collect();
    }

    fn check_screens(&self) {
        let places = self.windows.iter().map(|w| screen::Place {
            hwnd: w.hwnd.0 as isize,
            center_x: w.win.0 + w.win.2 / 2,
            monitor: w.monitor,
            scale: w.scale,
            pill_w: notch::target(Mode::Collapsed, w.notch.live)[0],
            sample: w.notch.is_settled_rest(),
        });
        self.prober.ask(screen::Question {
            own: self.own_windows().into_iter().map(|w| w.0 as isize).collect(),
            monitors: self.monitors.iter().map(|m| m.rect).collect(),
            places: places.collect(),
            stay_over: self.stay_over.clone(),
        });
    }

    fn take_screens(&mut self) {
        for screen::Answer { place, check, covered_by } in self.prober.take() {
            let Some(at) = self.window_at(HWND(place.hwnd as _)) else { continue };
            match check {
                screen::Check::Fullscreen => self.set_hidden(at, true, covered_by.map(|by| HWND(by as _))),
                screen::Check::Settling => {
                    self.set_hidden(at, false, None);
                    self.check_soon();
                }
                screen::Check::Unknown => self.set_hidden(at, false, None),
                screen::Check::Busy(busy) => {
                    self.set_hidden(at, false, None);
                    if place.sample && self.windows[at].notch.is_settled_rest() {
                        self.report_busy(at, busy);
                    }
                }
            }
        }
    }

    fn check_soon(&self) {
        unsafe { SetTimer(Some(self.host), T_SETTLE, SETTLE_MS, None) };
    }

    fn report_busy(&mut self, at: usize, busy: bool) {
        let w = &mut self.windows[at];
        let before = w.notch.mode;
        w.notch.report_busy(busy);
        let (changed, unsure) = (w.notch.mode != before, !busy && w.notch.obstructed());
        if changed {
            let fg = screen::class_name(unsafe { GetForegroundWindow() });
            system::log(&if busy { format!("thin line: content under the pill, foreground {fg}") } else { "back to the pill".to_string() });
            self.kick(at);
        }
        if unsure {
            self.check_soon();
        }
    }

    fn check_tasks(&mut self) {
        let now = system::now_stamp();
        let minute_changed = now != self.task_minute;
        if minute_changed {
            let starting = self.task_minute == 0;
            self.task_minute = now;
            for i in self.tasks.due_now(now, starting) {
                if !self.task_pending.contains(&i) {
                    self.task_pending.push(i);
                }
            }
        }
        if self.task_pending.is_empty() || self.all_hidden() {
            if minute_changed {
                if let Some(alert) = &mut self.task_alert {
                    alert.draw(&self.tasks, now);
                }
            }
            return;
        }
        let pending = std::mem::take(&mut self.task_pending);
        match &mut self.task_alert {
            Some(alert) => {
                for i in pending {
                    if !alert.shown.contains(&i) {
                        alert.shown.push(i);
                    }
                }
            }
            None => {
                if let Some(w) = self.windows.iter().find(|w| !w.hidden) {
                    self.task_alert = task_alert::Alert::open(w.monitor, w.dpi_scale, pending);
                }
            }
        }
        if let Some(alert) = &mut self.task_alert {
            alert.draw(&self.tasks, now);
        }
    }

    fn choose_task(&mut self, choice: task_alert::Choice) {
        let Some(alert) = &mut self.task_alert else { return };
        let now = system::now_stamp();
        let picked = alert.take(choice);
        for i in picked {
            match choice {
                task_alert::Choice::Done(_) => self.tasks.mark_done(i, now),
                _ => self.tasks.not_yet(i, now),
            }
        }
        if alert.shown.is_empty() {
            self.task_alert = None;
        } else {
            alert.hovered = None;
            alert.draw(&self.tasks, now);
        }
        self.redraw_all();
    }

    fn handle_alert(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let alert = self.task_alert.as_mut()?;
        match msg {
            WM_MOUSEMOVE => {
                let hit = alert.hit((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
                if hit != alert.hovered {
                    alert.hovered = hit;
                    alert.dirty = true;
                }
            }
            WM_LBUTTONUP => {
                let hit = alert.hit((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
                if let Some(choice) = hit.filter(|_| !alert.locked()) {
                    self.choose_task(choice);
                }
            }
            WM_KEYDOWN => {
                if let Some(choice) = task_alert::key_choice(wp.0 as u16, &alert.shown).filter(|_| !alert.locked()) {
                    self.choose_task(choice);
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn tick(&mut self) {
        if RELAYOUT_DUE.swap(false, Ordering::Relaxed) {
            self.reconcile_monitors(true);
        }
        if self.editing_hwnd.is_some_and(|hwnd| unsafe { GetForegroundWindow() } != hwnd) {
            self.end_edit();
        }
        self.check_tasks();
        self.beat();
        let mut lap = Instant::now();
        let mut laps = [0u32; 5];
        let mut mark = |i: usize, lap: &mut Instant| {
            laps[i] = lap.elapsed().as_micros() as u32;
            *lap = Instant::now();
        };
        for at in 0..self.windows.len() {
            self.windows[at].keep_on_top();
            self.release_stale_hover(at);
        }
        self.resume_banner();
        let (time, date) = system::clock();
        let battery = system::battery_cached();
        mark(0, &mut lap);
        let mut changed = (&time, &date, battery) != (&self.time, &self.date, self.battery);
        if let (Some(old), Some(new)) = (self.battery, battery) {
            for e in system::power_events(old, new) {
                let full = match e {
                    system::PowerEvent::Full => Some(true),
                    system::PowerEvent::Unplugged => Some(false),
                    _ => None,
                };
                if let Some(full) = full {
                    self.windows.iter_mut().for_each(|w| w.robot.full_battery(full));
                }
                self.show_banner(power_toast(e, new), STATUS_MS * 2);
            }
        }
        (self.time, self.date, self.battery) = (time, date, battery);
        let today = system::today();
        if today != self.today {
            self.today = today;
            changed |= self.todo.new_day(today);
            self.health.new_day(today);
            self.clamp_scrolls();
        }
        self.ticks = self.ticks.wrapping_add(1);
        self.refresh_music();
        self.refresh_robot();
        mark(1, &mut lap);
        let playing = self.track.as_ref().is_some_and(|t| t.playing);
        let ring_due = self.focus.running() && self.ticks % 2 == 0;
        let step = (self.check_ms / CHECK_MS).max(1);
        let mut stale = Vec::with_capacity(self.windows.len());
        for at in 0..self.windows.len() {
            let ring_moved = ring_due && !self.focus_ring_only(at);
            let w = &mut self.windows[at];
            let open = w.notch.mode == Mode::Expanded;
            stale.push(changed || ring_moved || (open && playing && w.page == Page::Music) || (w.in_alert() && self.approval.is_some()));
            let resting = w.notch.is_settled_rest();
            let open_still = matches!(w.notch.mode, Mode::Expanded | Mode::Alert) && !w.animating && w.notch.is_settled();
            if resting || open_still {
                let target = if resting { TRIM_TICKS } else { PAGE_TRIM_TICKS };
                let mut trim = false;
                for _ in 0..step {
                    w.rested = w.rested.saturating_add(1);
                    trim |= trim_due(w.rested, target);
                }
                if trim {
                    self.trim_memory(at);
                }
            } else {
                w.rested = 0;
            }
        }
        self.check_screens();

        mark(2, &mut lap);
        self.remind();
        self.focus_tick();
        self.usage_banner();
        mark(3, &mut lap);

        let now = Instant::now();
        if self.conn_list.as_mut().is_some_and(|l| l.expire(now)) {
            let t = self.conn_list.as_ref().map(|l| (list_toast(l), l.life_ms(now)));
            if let Some((t, ms)) = t {
                self.show_connection_list(t, ms, false);
            }
        }
        let current = self.activity.poll(Instant::now(), self.host.0 as isize);
        self.activity_banner(current);
        if !self.conn_busy && !self.conn_queue.is_empty() && self.has_room() && self.approval.is_none() {
            self.next_connection_banner();
        }

        mark(4, &mut lap);
        let total: u32 = laps.iter().sum();
        if total > SLOW_TICK_US && self.last_slow_tick.is_none_or(|t| t.elapsed().as_secs() >= 10) {
            self.last_slow_tick = Some(Instant::now());
            system::log(&format!("slow tick: {} ms (clock+battery {}, music+robot {}, windows {}, reminders {}, notifications {} us)", total / 1000, laps[0], laps[1], laps[2], laps[3], laps[4]));
        }
        for (at, stale) in stale.into_iter().enumerate() {
            if stale && !self.windows[at].animating {
                self.redraw(at);
            }
        }
        self.sync_check_timer();
    }

    fn pause_banner(&mut self, at: usize) {
        if self.windows[at].in_alert()
            && self.banner.as_ref().is_some_and(|b| b.kind() == notify::BannerKind::Notification)
            && !self.banner_paused
        {
            self.banner_paused = true;
            self.stop_banner_timers();
        }
    }

    fn stop_banner_timers(&self) {
        unsafe {
            let _ = KillTimer(Some(self.host), T_ALERT);
            let _ = KillTimer(Some(self.host), T_CONN);
        }
    }

    fn resume_banner(&mut self) {
        if !self.banner_paused || self.windows.iter().any(|w| !w.hidden && w.cursor_inside()) {
            return;
        }
        self.banner_paused = false;
        if self.in_alert() {
            unsafe { SetTimer(Some(self.host), T_ALERT, 3000, None); }
            if !self.conn_queue.is_empty() {
                self.conn_busy = true;
                unsafe { SetTimer(Some(self.host), T_CONN, 2500, None); }
            }
        } else {
            self.conn_busy = false;
        }
    }

    fn banner_target(&self, at: usize) -> Option<&str> {
        self.banner.as_ref().filter(|_| self.windows[at].in_alert()).and_then(|b| b.link(self.open_apps))
    }

    fn open_banner_target(&self, at: usize) {
        let (Some(banner), Some(target)) = (self.banner.as_ref(), self.banner_target(at)) else { return };
        if let Some(pid) = banner.pid() {
            screen::focus_pid(pid, &self.own_windows());
        } else if banner.image.is_none() && banner.open.is_none() {
            self.open_source(target);
        } else {
            open_target(target);
        }
    }

    fn open_source(&self, source_id: &str) {
        let own = self.own_windows();
        match screen::launch_plan(source_id) {
            Some(screen::LaunchPlan::ITunes) => {
                if !screen::focus_exe("itunes.exe", &own) {
                    open_target("itunes.exe");
                }
            }
            Some(screen::LaunchPlan::FocusOrShell { exes, shell }) => {
                if !exes.iter().any(|exe| screen::focus_exe(exe, &own)) {
                    if let Some(shell) = shell {
                        open_target(&shell);
                    }
                }
            }
            None => {}
        }
    }

    fn open_activity(&self, target: &activity::ActivityTarget) {
        match target {
            activity::ActivityTarget::Window(raw) => {
                screen::focus_window(HWND(*raw as _));
            }
            activity::ActivityTarget::Pid(pid) => {
                screen::focus_pid(*pid, &self.own_windows());
            }
            activity::ActivityTarget::Path(path) => {
                if let Some(link) = path_link(path) {
                    open_target(&link);
                }
            }
        }
    }

    fn show_banner(&mut self, t: Toast, ms: u32) -> bool {
        if self.approval.is_some() && t.choices.is_empty() {
            return false;
        }
        let mut shown = false;
        for w in &mut self.windows {
            shown |= w.raise(&t, self.banner.as_ref());
        }
        if !shown {
            return false;
        }
        self.banner = Some(t);
        self.banner_at = Instant::now();
        if self.banner_paused {
            unsafe { let _ = KillTimer(Some(self.host), T_ALERT); }
        } else {
            unsafe { SetTimer(Some(self.host), T_ALERT, ms, None) };
        }
        self.kick_all();
        true
    }

    fn restate_banner(&mut self, t: Toast, ms: u32, restate: fn(&mut NotchWin, &Toast)) {
        for w in self.windows.iter_mut().filter(|w| w.in_alert()) {
            restate(w, &t);
        }
        self.banner = Some(t);
        unsafe { SetTimer(Some(self.host), T_ALERT, ms, None) };
        self.kick_all();
    }

    fn end_alerts(&mut self) {
        for w in &mut self.windows {
            w.notch.on_alert_end();
        }
        self.kick_all();
    }

    fn activity_banner(&mut self, current: Option<activity::LiveActivity>) {
        self.task_target = current.as_ref().and_then(|a| a.target.clone());
        let next = current.map(|a| (a.progress, activity_icon(a.kind)));
        let changed = next != self.task_bubble;
        self.task_bubble = next;
        if self.task_bubble.is_none() {
            if let Some(a) = self.activity.take_finished() {
                let mut toast = activity_toast(&a);
                if self.open_apps && toast.open.is_none() {
                    toast.open = activity_link(&a);
                }
                self.show_activity(toast, ALERT_MS);
            }
        }
        if changed {
            self.show_bubble_change();
        }
    }

    fn show_connection_list(&mut self, t: Toast, ms: u32, replaces: bool) {
        if self.approval.is_some() {
            self.wait_for_room(t);
            return;
        }
        if self.in_alert() && self.banner.as_ref().is_some_and(|b| (replaces || b.app == t.app) && b.choices.is_empty()) {
            self.restate_banner(t, ms, NotchWin::restate_list);
        } else if !self.show_banner(t.clone(), ms) {
            self.wait_for_room(t);
        }
    }

    fn wait_for_room(&mut self, t: Toast) {
        if self.all_hidden() {
            return;
        }
        self.conn_queue.retain(|q| q.app != t.app);
        self.conn_queue.push(t);
    }

    fn next_connection_banner(&mut self) {
        if self.conn_queue.is_empty() {
            self.conn_busy = false;
            unsafe { let _ = KillTimer(Some(self.host), T_CONN); }
            return;
        }
        let t = self.conn_queue.remove(0);
        let opening = !self.in_alert();
        let spacing = if t.icon.is_none() {
            if opening { 4500 } else { NOTE_MS }
        } else {
            CONN_MS
        };
        let alert_ms = if self.conn_queue.is_empty() { ALERT_MS } else { spacing + 1500 };
        if !self.show_banner(t.clone(), alert_ms) {
            if !self.all_hidden() {
                self.conn_queue.insert(0, t);
            }
            self.conn_busy = false;
            unsafe { let _ = KillTimer(Some(self.host), T_CONN); }
            return;
        }
        self.conn_busy = true;
        unsafe { SetTimer(Some(self.host), T_CONN, spacing, None) };
    }

    fn show_activity(&mut self, t: Toast, ms: u32) {
        if self.approval.is_some() {
            return;
        }
        if !self.in_alert() {
            let modes: Vec<Mode> = self.windows.iter().map(|w| w.notch.mode).collect();
            let shown = self.show_banner(t, ms);
            if ACTIVITY_SHOWN.swap(shown, Ordering::Relaxed) != shown {
                system::log(&format!("live activity banner {}: notch modes {modes:?}", if shown { "shown" } else { "refused" }));
            }
        } else if self.banner.as_ref().is_some_and(|b| (b.app == t.app || (is_activity_app(&b.app) && is_activity_app(&t.app))) && b.icon.is_some() && b.choices.is_empty()) {
            self.restate_banner(t, ms, NotchWin::fit_banner_width);
        }
    }

    fn approve_next(&mut self) {
        if self.approval.is_some() {
            return;
        }
        while let Some(p) = self.approve.next() {
            if !self.approve.is_enabled() || self.approve.take_cancelled(p.id) {
                p.answer(approve::Answer::Ask);
                continue;
            }
            let choices = if p.options.is_empty() { vec![tr("Đồng ý", "Allow").to_string(), tr("Không", "Deny").to_string()] } else { p.options.clone() };
            let (title, body) = approve::format_banner(&p.title, &p.detail, !p.options.is_empty());
            let toast = Toast { app: p.app.clone(), title, body, level: None, icon: Some(render::ICON_WARN), image: None, open: None, badge: None, choices, app_id: None, rows: Vec::new() };
            if self.show_banner(toast, approve::BANNER.as_millis() as u32) {
                self.approval = Some(p);
                return;
            }
            p.answer(approve::Answer::Busy);
        }
    }

    fn finish_approval(&mut self, answer: approve::Answer) {
        let Some(p) = self.approval.take() else { return };
        p.answer(answer);
        unsafe { let _ = KillTimer(Some(self.host), T_ALERT); }
        self.end_alerts();
        self.approve_next();
    }

    fn usage_banner(&mut self) {
        if !render::page_shown(Page::Usage) {
            return;
        }
        let Some(alert) = self.usage_alerts.first() else { return };
        let now = usage::now_secs();
        let (title, body) = alert.text(now);
        let toast = status_toast(tr("Giới hạn", "Limits"), title, &body, Some(alert.bar.used / 100.0), render::ICON_WARN);
        if self.show_banner(toast, ALERT_MS) {
            self.usage_alerts.remove(0);
        }
    }

    fn focus_tick(&mut self) {
        if !render::page_shown(Page::Focus) {
            return;
        }
        if let Some(done) = self.focus.tick(Instant::now()) {
            if self.show_banner(focus_toast(done), ALERT_MS) {
                self.turn_alerting_to(Page::Focus);
            }
        }
    }

    fn turn_alerting_to(&mut self, page: Page) {
        let turned: Vec<HWND> = self.windows.iter().filter(|w| w.in_alert() && w.page != page).map(|w| w.hwnd).collect();
        self.leave_editing(&turned);
        for w in self.windows.iter_mut().filter(|w| w.in_alert()) {
            w.page = page;
        }
    }

    fn remind(&mut self) {
        if self.in_alert() {
            return;
        }
        let now = system::now_stamp();
        let hhmm = |d: u64| format!("{:02}:{:02}", d / 100 % 100, d % 100);
        let (tasks, health) = (render::page_shown(Page::Todo), render::page_shown(Page::Health));
        for (i, ring) in self.todo.rings(now).into_iter().filter(|_| tasks) {
            let Some(item) = self.todo.items.get(i) else { continue };
            let at = item.at.unwrap_or(now);
            let when = match ring {
                todo::Ring::Soon => format!("{} · {}", fill(tr("Còn {0} phút", "In {0} min"), &[&(todo::minutes(at) - todo::minutes(now))]), hhmm(at)),
                todo::Ring::Now => format!("{} · {}", tr("Đến giờ", "It's time"), hhmm(at)),
            };
            let toast = status_toast(tr("Nhắc ghi chú", "Note reminder"), item.text.clone(), &when, None, render::ICON_REMINDER);
            if !self.show_banner(toast, ALERT_MS) {
                return;
            }
            self.todo.mark(i, ring);
            if render::page_shown(Page::Todo) {
                self.turn_alerting_to(Page::Todo);
            }
            return;
        }
        let goal = self.health.goal_ml;
        if !health {
            return;
        }
        let mut ringed = false;
        for ring in self.health.tick(todo::minutes(now), minute_of_day(now), idle_seconds()) {
            ringed = true;
            match ring {
                health::Ring::Drink => self.reminder = Some(BubbleKind::Drink),
                health::Ring::StandUp => self.reminder = Some(BubbleKind::Stand),
                health::Ring::GoalReached => {
                    let toast = status_toast(tr("Uống nước", "Water"), fill(tr("Đạt mục tiêu {0} L hôm nay", "Goal of {0} L reached today"), &[&format!("{:.1}", goal as f32 / 1000.0)]), "", Some(1.0), render::ICON_DROP);
                    if self.show_banner(toast, ALERT_MS) && render::page_shown(Page::Health) {
                        self.turn_alerting_to(Page::Health);
                    }
                }
            }
        }
        if ringed {
            self.show_bubble_change();
            return;
        }
        for at in 0..self.windows.len() {
            let w = &self.windows[at];
            if !w.animating && w.active_page == Some(Page::Health) {
                self.redraw(at);
            }
        }
    }

    fn scroll(&self, at: usize) -> usize {
        match self.windows[at].page {
            Page::Notify => self.windows[at].note_scroll,
            Page::Task => self.windows[at].task_scroll,
            Page::LocalSend => self.windows[at].renderer.localsend.button_mask(),
            _ => self.windows[at].todo_scroll,
        }
    }

    fn rows(&self, at: usize) -> usize {
        match self.windows[at].page {
            Page::Todo => self.todo.items.len(),
            Page::Task => self.tasks.items.len(),
            Page::Notify => self.notes.len(),
            Page::Weather => usize::from(self.wx.now.is_some()),
            Page::LocalSend => self.windows[at].renderer.localsend.devices.len(),
            _ => 0,
        }
    }

    fn refresh_notes(&mut self) {
        self.notifications.request_refresh(NOTES_MAX, system::utc_offset_min());
    }

    fn hit(&self, at: usize, x: f32, y: f32) -> Option<Button> {
        let w = &self.windows[at];
        render::hit_button(w.win.2 as f32 / 2.0, w.scale, x, y, self.track.as_ref(), w.page, self.rows(at), self.scroll(at), w.settings_open, w.lyrics_wide(), w.renderer.nav_open, w.renderer.nav_labels, self.open_apps)
    }

    fn update_seek(&mut self, at: usize, x: f32) {
        let w = &mut self.windows[at];
        let wide = w.lyrics_wide();
        if let Some(drag) = &mut w.seek_drag {
            drag.update(w.win.2 as f32 / 2.0, w.scale, x, wide);
        }
        self.mark_dirty(at);
    }

    fn click(&mut self, at: usize, x: f32, y: f32) {
        if self.windows[at].notch.mode != Mode::Expanded {
            return;
        }
        let Some(button) = self.hit(at, x, y) else { return };
        match button {
            Button::Previous => self.music.send(music::Cmd::Previous),
            Button::PlayPause => self.music.send(music::Cmd::PlayPause),
            Button::Next => self.music.send(music::Cmd::Next),
            Button::Shuffle => if let Some(t) = self.music.snapshot() { self.music.send(music::Cmd::Shuffle(!t.shuffle)) },
            Button::Repeat => if let Some(t) = self.music.snapshot() { self.music.send(music::Cmd::Repeat(t.repeat.next())) },
            Button::Seek => return,
            Button::Lyrics => {
                self.windows[at].lyrics_open = !self.windows[at].lyrics_open;
                self.kick(at);
            }
            Button::UsageTab(i) => {
                (self.windows[at].renderer.usage_tab, self.windows[at].usage_tab_chosen) = (i, true);
                self.kick(at);
            }
            Button::UsageRefresh => self.usage.refresh(),
            Button::OpenMusic if self.open_apps => {
                if let Some(track) = &self.track {
                    self.open_source(&track.source_id);
                }
            }
            Button::OpenWeather if self.open_apps => open_target("bingweather:"),
            Button::OpenCalendar if self.open_apps => open_target("outlookcal:"),
            Button::OpenClock if self.open_apps => open_target("ms-clock:"),
            Button::OpenMusic | Button::OpenWeather | Button::OpenCalendar | Button::OpenClock => {}
            Button::Dots => self.set_nav(at, true),
            Button::GoPage(target) => {
                self.leave_editing(&[self.windows[at].hwnd]);
                if target != self.windows[at].page {
                    let from = PAGES.iter().position(|p| *p == self.windows[at].page).unwrap_or(0);
                    let to = PAGES.iter().position(|p| *p == target).unwrap_or(0);
                    self.windows[at].change_page(target, if to > from { 1 } else { -1 });
                    self.windows[at].settings_open = None;
                }
                self.kick(at);
            }
            Button::PagePrev | Button::PageNext => {
                self.leave_editing(&[self.windows[at].hwnd]);
                let dir = if button == Button::PageNext { 1 } else { -1 };
                let mut i = PAGES.iter().position(|p| *p == self.windows[at].page).unwrap_or(0) as i32;
                let next = loop {
                    i = (i + dir).rem_euclid(PAGES.len() as i32);
                    if render::page_shown(PAGES[i as usize]) {
                        break PAGES[i as usize];
                    }
                };
                self.windows[at].change_page(next, dir);
                self.windows[at].settings_open = None;
                self.kick(at);
            }
            Button::ListInput => self.begin_edit(at),
            Button::ListClear => {
                if self.windows[at].page == Page::Weather || self.row_edit(at).is_none() {
                    self.draft_mut(at).clear();
                }
                self.begin_edit(at);
            }
            Button::ListEdit(i) => {
                let text = self.todo.edit_text(i, self.today);
                self.begin_row_edit(at, i, text);
            }
            Button::ListToggle(i) => {
                self.cancel_row_edit();
                self.todo.toggle(i, self.today);
            }
            Button::ListDelete(i) => {
                self.cancel_row_edit();
                self.todo.remove(i);
                self.clamp_scrolls();
            }
            Button::CityOff => {
                self.weather.clear();
                self.wx = self.weather.snapshot();
                self.awaiting_city = false;
                system::save_settings(self.settings());
            }
            Button::Unit(unit) => {
                (self.unit, self.unit_chosen) = (unit, true);
                system::save_settings(self.settings());
            }
            Button::SunToggle => {
                self.sun_view = !self.sun_view;
                self.windows[at].page_since = Instant::now();
                system::save_settings(self.settings());
            }
            Button::CalPrev | Button::CalNext => {
                let delta = if button == Button::CalNext { 1 } else { -1 };
                (self.windows[at].cal_year, self.windows[at].cal_month) = calendar::shift_month(self.windows[at].cal_year, self.windows[at].cal_month, delta);
                let date = system::today();
                let (ty, tm, td) = ((date / 10_000) as i32, date / 100 % 100, date % 100);
                self.windows[at].cal_sel = if (ty, tm) == (self.windows[at].cal_year, self.windows[at].cal_month) { td } else { 1 };
            }
            Button::CalCell(i) => {
                let (cy, cm, cd, _) = calendar::cell_date(self.windows[at].cal_year, self.windows[at].cal_month, i);
                (self.windows[at].cal_year, self.windows[at].cal_month, self.windows[at].cal_sel) = (cy, cm, cd);
            }
            Button::CalMode(on) if self.windows[at].cal_zone.is_some() => self.windows[at].cal_lunar = on,
            Button::CalMode(_) => {}
            Button::NoteOpen(i) => {
                if let Some(note) = self.notes.get(i) {
                    match &note.open {
                        Some(target) => open_target(target),
                        None if self.open_apps => self.open_source(&note.id),
                        None => {}
                    }
                }
            }
            Button::NotesClear => {
                self.notifications.clear(NOTES_MAX, system::utc_offset_min());
                system::save_settings(self.settings());
            }
            Button::Gear(card) => self.windows[at].settings_open = if self.windows[at].settings_open == Some(card) { None } else { Some(card) },
            Button::RemindStep(dir) => self.todo.step_remind(dir, system::now_stamp()),
            Button::Drink => {
                self.health.drink(todo::minutes(system::now_stamp()));
                self.reminder = self.reminder.filter(|r| *r != BubbleKind::Drink);
            }
            Button::Snooze => {
                self.health.snooze(todo::minutes(system::now_stamp()));
                self.reminder = self.reminder.filter(|r| *r != BubbleKind::Drink);
            }
            Button::Stood => {
                self.health.stood_up(todo::minutes(system::now_stamp()));
                self.reminder = self.reminder.filter(|r| *r != BubbleKind::Stand);
            }
            Button::Step(set, dir) => self.health.change(set, dir),
            Button::Toggle(set) => self.health.change(set, 1),
            Button::FocusPlay => self.focus.toggle(Instant::now()),
            Button::FocusReset => self.focus.reset(),
            Button::FocusSkip => self.focus.skip(Instant::now()),
            Button::FocusMode(kind) => self.focus.pick(kind, Instant::now()),
            Button::FocusSeg(seg) => self.focus.jump(seg, Instant::now()),
            Button::TaskSwitch => {
                self.tasks.enabled = !self.tasks.enabled;
                self.tasks.save();
            }
            Button::TaskEdit => self.windows[at].settings_open = Some(Card::TaskEdit),
            Button::TaskRow(i) => {
                self.windows[at].task_sel = Some(i);
                self.windows[at].settings_open = Some(Card::TaskEdit);
            }
            Button::TaskBack => {
                self.windows[at].settings_open = None;
                if !self.edited_elsewhere(at) {
                    self.edit_item = None;
                    self.draft.clear();
                    self.end_edit();
                }
            }
            Button::TaskPick(i) => {
                self.windows[at].task_sel = Some(i);
                self.windows[at].settings_open = Some(Card::TaskEdit);
                if self.row_edit(at).is_some() {
                    self.cancel_row_edit();
                }
            }
            Button::TaskName => {
                if let Some(i) = render::picked(self.windows[at].task_sel, self.tasks.items.len()) {
                    let title = self.tasks.items[i].title.clone();
                    self.begin_row_edit(at, i, title);
                }
            }
            Button::TaskDelete => {
                if let Some(i) = render::picked(self.windows[at].task_sel, self.tasks.items.len()) {
                    self.tasks.remove(i);
                    task_alert::forget(&mut self.task_pending, i);
                    if let Some(alert) = &mut self.task_alert {
                        task_alert::forget(&mut alert.shown, i);
                    }
                    self.windows.iter_mut().for_each(|w| w.forget_task(i));
                    self.cancel_row_edit();
                    self.clamp_scrolls();
                }
            }
            Button::LsPick => {
                self.picker_from = Some(self.windows[at].hwnd);
                self.localsend.pick_files_async();
            }
            Button::LsPaste => {
                if let Some(txt) = localsend::read_clipboard_text() {
                    self.localsend.queue_text(txt);
                }
            }
            Button::LsClear => self.localsend.clear_queue(),
            Button::LsRefresh => self.localsend.refresh(),
            Button::LsSend(i) => {
                if let Some(dev) = self.windows[at].renderer.localsend.devices.get(i) {
                    self.localsend.send_to(dev.protocol, &dev.id);
                }
            }
            Button::LsAccept => self.localsend.respond_incoming(true),
            Button::LsDecline => self.localsend.respond_incoming(false),
            Button::LsCancel => self.localsend.cancel_transfer(),
            Button::LsAppStore => unsafe {
                ShellExecuteW(None, w!("open"), w!("https://apps.apple.com/app/localsend/id1661733229"), None, None, SW_SHOWNORMAL);
            },
            Button::LsPlayStore => unsafe {
                ShellExecuteW(None, w!("open"), w!("https://play.google.com/store/apps/details?id=org.localsend.localsend_app"), None, None, SW_SHOWNORMAL);
            },
            Button::WfDownload => unsafe {
                ShellExecuteW(None, w!("open"), w!("https://github.com/d-ranjan/wireferry/releases"), None, None, SW_SHOWNORMAL);
            },
            Button::TaskDueOpen => {
                if let Some(i) = render::picked(self.windows[at].task_sel, self.tasks.items.len()) {
                    let date = task::date_of(self.tasks.items[i].due);
                    self.windows[at].task_pick = ((date / 10_000) as i32, date / 100 % 100);
                    self.windows[at].settings_open = Some(Card::TaskDate);
                }
            }
            Button::TaskPickMonth(dir) => {
                let (y, m) = calendar::shift_month(self.windows[at].task_pick.0, self.windows[at].task_pick.1, dir);
                if y * 12 + m as i32 >= (self.today / 10_000) as i32 * 12 + (self.today / 100 % 100) as i32 {
                    self.windows[at].task_pick = (y, m);
                }
            }
            Button::TaskPickDay(c) => {
                let (y, m, d, _) = calendar::cell_date(self.windows[at].task_pick.0, self.windows[at].task_pick.1, c);
                if let Some(i) = render::picked(self.windows[at].task_sel, self.tasks.items.len()) {
                    if task::set_due_date(&mut self.tasks.items[i], y as u32 * 10_000 + m * 100 + d, self.today) {
                        self.tasks.save();
                        self.windows[at].settings_open = Some(Card::TaskEdit);
                    }
                }
            }
            Button::TaskPickClose => self.windows[at].settings_open = Some(Card::TaskEdit),
            Button::TaskRepeat(_) | Button::TaskHour(_) | Button::TaskSlot(_) | Button::TaskSnooze(_) => {
                if let Some(i) = render::picked(self.windows[at].task_sel, self.tasks.items.len()) {
                    let today = self.today;
                    let t = &mut self.tasks.items[i];
                    match button {
                        Button::TaskRepeat(r) => task::set_repeat(t, r, today),
                        Button::TaskHour(dir) => task::step_hour(t, dir),
                        Button::TaskSlot(slot) => t.slots ^= slot,
                        Button::TaskSnooze(dir) => t.snooze = task::step_snooze(t.snooze, dir),
                        _ => {}
                    }
                    self.tasks.save();
                }
            }
        }
        self.windows[at].hovered_button = self.hit(at, x, y);
        if self.windows[at].animating {
            self.redraw(at);
        }
        self.redraw_resting();
    }

    fn edits(&self, at: usize) -> bool {
        self.editing_hwnd == Some(self.windows[at].hwnd)
    }

    fn row_edit(&self, at: usize) -> Option<usize> {
        self.edit_item.filter(|e| e.owner == self.windows[at].hwnd).map(|e| e.row)
    }

    fn edited_elsewhere(&self, at: usize) -> bool {
        let here = self.windows[at].hwnd;
        self.editing_hwnd.or(self.edit_item.map(|e| e.owner)).is_some_and(|hwnd| hwnd != here)
    }

    fn cancel_row_edit(&mut self) {
        if self.edit_item.take().is_some() {
            self.draft.clear();
        }
    }

    fn leave_editing(&mut self, windows: &[HWND]) {
        if self.edit_item.is_some_and(|e| windows.contains(&e.owner)) {
            self.cancel_row_edit();
        }
        if self.editing_hwnd.is_some_and(|hwnd| windows.contains(&hwnd)) {
            self.end_edit();
        }
    }

    fn begin_row_edit(&mut self, at: usize, row: usize, text: String) {
        self.draft = text;
        self.edit_item = Some(RowEdit { owner: self.windows[at].hwnd, row });
        self.begin_edit(at);
    }

    fn draft_mut(&mut self, at: usize) -> &mut String {
        if self.windows[at].page == Page::Weather { &mut self.city_draft } else { &mut self.draft }
    }

    fn submit(&mut self, at: usize) {
        if self.windows[at].page == Page::Weather {
            if !self.city_draft.trim().is_empty() {
                self.weather.find(&self.city_draft);
                self.wx = self.weather.snapshot();
                self.awaiting_city = true;
            }
            return;
        }
        let now = system::now_stamp();
        if self.windows[at].page == Page::Task {
            let saved = match self.row_edit(at) {
                Some(i) => self.tasks.rename(i, &self.draft),
                None => self.tasks.add(&self.draft, now).map(|i| self.windows[at].task_sel = Some(i)).is_some(),
            };
            if saved {
                self.edit_item = None;
                self.draft.clear();
                self.clamp_scrolls();
            }
            return;
        }
        let saved = match self.row_edit(at) {
            Some(i) => self.todo.update(i, &self.draft, now),
            None => self.todo.add(&self.draft, now),
        };
        if saved {
            if self.edit_item.take().is_none() {
                self.windows[at].todo_scroll = 0;
            }
            self.draft.clear();
            self.clamp_scrolls();
        }
    }

    fn clamp_scrolls(&mut self) {
        let last = |rows: usize, shown: usize| rows.saturating_sub(shown);
        for w in &mut self.windows {
            w.todo_scroll = w.todo_scroll.min(last(self.todo.items.len(), LIST_ROWS));
            w.task_scroll = w.task_scroll.min(last(self.tasks.items.len(), LIST_ROWS));
            w.note_scroll = w.note_scroll.min(last(self.notes.len(), NOTE_ROWS));
        }
    }

    fn begin_edit(&mut self, at: usize) {
        if self.edits(at) {
            return;
        }
        let hwnd = self.windows[at].hwnd;
        if self.edit_item.is_some_and(|e| e.owner != hwnd) {
            self.cancel_row_edit();
        }
        match self.editing_hwnd.take() {
            Some(other) => self.stop_typing(other),
            None => self.prev_foreground = unsafe { GetForegroundWindow() },
        }
        unsafe {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_NOACTIVATE.0 as isize));
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            SetTimer(Some(hwnd), T_CARET, CARET_MS, None);
        }
        self.editing_hwnd = Some(hwnd);
        self.caret = true;
    }

    fn stop_typing(&mut self, hwnd: HWND) {
        self.high_surrogate = None;
        unsafe {
            let _ = KillTimer(Some(hwnd), T_CARET);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_NOACTIVATE.0 as isize);
        }
        if let Some(at) = self.window_at(hwnd) {
            let w = &mut self.windows[at];
            if !w.tracking && !w.cursor_inside() {
                w.notch.on_leave();
                self.kick(at);
            }
        }
    }

    fn end_edit(&mut self) {
        let Some(hwnd) = self.editing_hwnd.take() else { return };
        let prev = std::mem::take(&mut self.prev_foreground);
        self.stop_typing(hwnd);
        unsafe {
            if !prev.is_invalid() && prev != hwnd && IsWindow(Some(prev)).as_bool() && GetForegroundWindow() == hwnd {
                let _ = SetForegroundWindow(prev);
            }
        }
    }

    fn type_char(&mut self, at: usize, unit: u16) {
        match unit {
            0x0D => self.submit(at),
            0x1B => {
                self.draft_mut(at).clear();
                self.edit_item = None;
                self.end_edit();
            }
            0x08 => {
                self.draft_mut(at).pop();
            }
            0xD800..=0xDBFF => self.high_surrogate = Some(unit),
            0xDC00..=0xDFFF => {
                if let Some(high) = self.high_surrogate.take() {
                    if let Some(c) = char::decode_utf16([high, unit]).next().and_then(|r| r.ok()) {
                        self.push_char(at, c);
                    }
                }
            }
            u if u >= 0x20 => {
                if let Some(c) = char::from_u32(u as u32) {
                    self.push_char(at, c);
                }
            }
            _ => {}
        }
        self.caret = true;
        self.redraw(at);
        self.redraw_resting();
    }

    fn push_char(&mut self, at: usize, c: char) {
        let draft = self.draft_mut(at);
        if draft.chars().count() < todo::MAX_LEN {
            draft.push(c);
        }
    }

    fn set_hidden(&mut self, at: usize, hide: bool, by: Option<HWND>) {
        let w = &mut self.windows[at];
        if w.hidden == hide {
            return;
        }
        w.hidden = hide;
        w.notch.set_hidden(hide);
        let by = screen::class_name(by.unwrap_or_else(|| unsafe { GetForegroundWindow() }));
        system::log(&if hide { format!("hidden at {},{} by {by}", w.monitor.left, w.monitor.top) } else { format!("shown again at {},{}", w.monitor.left, w.monitor.top) });
        if hide {
            w.cancel_seek();
            w.hover_in = false;
            w.tracking = false;
            w.hovered_button = None;
            w.page_anim = None;
            w.stop_dwell();
            let hwnd = w.hwnd;
            if self.editing_hwnd == Some(hwnd) {
                self.end_edit();
            }
        } else {
            unsafe { let _ = ShowWindow(w.hwnd, SW_SHOWNOACTIVATE); }
            if let Some(t) = self.banner.as_ref().filter(|_| self.approval.is_some()) {
                w.raise(t, None);
            }
        }
        self.kick(at);
    }

    fn tray(&self, msg: NOTIFY_ICON_MESSAGE) {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.host,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: app_icon(true),
            ..Default::default()
        };
        for (d, s) in nid.szTip.iter_mut().zip("PUW Notch".encode_utf16()) {
            *d = s;
        }
        unsafe { let _ = Shell_NotifyIconW(msg, &nid); }
    }

    fn menu(&mut self) {
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let text = |s: &str| windows::core::HSTRING::from(s);
            let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, &text(tr("Cài đặt…", "Settings…")));
            let _ = AppendMenuW(menu, MF_STRING, MENU_ABOUT, &text(tr("Giới thiệu PUW Notch", "About PUW Notch")));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, &text(tr("Thoát", "Quit")));
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = SetForegroundWindow(self.host);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, self.host, None).0 as usize;
            let _ = DestroyMenu(menu);
            match cmd {
                MENU_SETTINGS => self.open_settings(),
                MENU_ABOUT => {
                    let body = windows::core::HSTRING::from(format!("{}\n\n{}", about_text(env!("CARGO_PKG_VERSION")), tr("Mở trang GitHub?", "Open the GitHub page?")));
                    let title = windows::core::HSTRING::from(tr("Giới thiệu PUW Notch", "About PUW Notch"));
                    if MessageBoxW(Some(self.host), &body, &title, MB_YESNO | MB_ICONINFORMATION) == IDYES {
                        self.apply_setting(settings_win::Action::OpenRepo);
                    }
                }
                MENU_QUIT => { let _ = DestroyWindow(self.host); }
                _ => self.kick_all(),
            }
        }
    }

    fn change_look(&mut self, change: impl FnOnce(&mut Look)) {
        change(&mut self.look);
        self.apply_look();
        system::save_settings(self.settings());
        self.kick_all();
    }

    fn rest_anew(&mut self) {
        for w in &mut self.windows {
            w.rested = 0;
            w.bump_liquid_poll();
        }
    }

    fn preview_slider(&mut self, kind: settings_win::SliderKind, value: u8) -> settings_win::Action {
        let action = match kind {
            settings_win::SliderKind::Tint => {
                self.look.glass_tint = value;
                settings_win::Action::GlassTint(value)
            }
            settings_win::SliderKind::Blur => {
                self.look.glass_blur = value;
                settings_win::Action::GlassBlur(value)
            }
        };
        self.apply_look();
        self.kick_all();
        action
    }

    fn apply_sharing(&mut self) {
        self.localsend.set_protocols(self.share_localsend, self.share_wireferry);
        self.show_sharing();
        system::save_settings(self.settings());
        self.kick_all();
    }

    fn show_sharing(&mut self) {
        let snap = self.localsend.snapshot();
        for w in &mut self.windows {
            w.renderer.localsend = snap.clone();
        }
    }

    fn apply_setting(&mut self, action: settings_win::Action) {
        use settings_win::Action;
        match action {
            Action::Minimal => {
                self.minimal = !self.minimal;
                for w in &mut self.windows {
                    w.notch.set_minimal(self.minimal);
                }
                system::save_settings(self.settings());
                self.kick_all();
            }
            Action::HudSize(size) => {
                if self.hud_size != size {
                    self.hud_size = size;
                    system::save_settings(self.settings());
                    self.reconcile_monitors(true);
                }
            }
            Action::NavAlways => {
                self.nav_always = !self.nav_always;
                system::save_settings(self.settings());
                for w in self.windows.iter_mut().filter(|w| w.notch.mode == Mode::Expanded) {
                    w.renderer.nav_open = self.nav_always;
                }
                self.kick_all();
            }
            Action::NavLabels => {
                self.nav_labels = !self.nav_labels;
                system::save_settings(self.settings());
                for w in &mut self.windows {
                    w.renderer.nav_labels = self.nav_labels;
                }
                self.kick_all();
            }
            Action::NotchStyle(style) => self.change_look(|look| look.style = style),
            Action::Page(page) => {
                let mask = settings_win::toggled_pages(render::pages_on(), page);
                if mask == render::pages_on() {
                    return;
                }
                render::set_pages_on(mask);
                for w in self.windows.iter_mut().filter(|w| !render::page_shown(w.page)) {
                    w.page = notch_win::first_page();
                    w.page_since = Instant::now();
                    w.settings_open = None;
                }
                if !render::page_shown(Page::Focus) {
                    self.focus = Focus::default();
                }
                if !render::page_shown(Page::Usage) {
                    self.usage_alerts.clear();
                }
                if !render::page_shown(Page::LocalSend) {
                    self.localsend.set_page_open(false);
                }
                if render::page_shown(Page::Weather) {
                    self.weather.refresh();
                }
                self.refresh_music();
                system::save_settings(self.settings());
                self.kick_all();
            }
            Action::Activity => {
                self.activity.enabled = !self.activity.enabled;
                system::save_settings(self.settings());
                self.kick_all();
            }
            Action::OpenApps => {
                self.open_apps = !self.open_apps;
                self.apply_look();
                system::save_settings(self.settings());
                self.kick_all();
            }
            Action::ShareLocalSend => {
                self.share_localsend = !self.share_localsend;
                self.apply_sharing();
            }
            Action::ShareWireFerry => {
                self.share_wireferry = !self.share_wireferry;
                self.apply_sharing();
            }
            Action::Glass => {
                self.rest_anew();
                self.change_look(|look| look.glass = !look.glass);
            }
            Action::GlassStyle(gs) => {
                self.rest_anew();
                self.change_look(|look| look.glass_style = gs);
            }
            Action::Connect(hook) => {
                self.hook_error = match hooks::Env::real() {
                    Some(env) => hooks::set(&env, hook, !hooks::is_on(&env, hook)).err(),
                    None => Some(tr("Không tìm thấy thư mục người dùng", "The user folder was not found").to_string()),
                }
                .map(|e| format!("{}: {e}", hooks::app_name(hook)));
                self.kick_all();
            }
            Action::Theme(theme) => self.change_look(|look| look.theme = theme),
            Action::GlassTint(tint) => self.change_look(|look| look.glass_tint = tint.min(100)),
            Action::GlassBlur(blur) => self.change_look(|look| look.glass_blur = blur.min(100)),
            Action::Approve => {
                self.approve.set_enabled(!self.approve.is_enabled());
                if self.approve.is_enabled() {
                    if let Some(env) = hooks::Env::real() {
                        hooks::sync_scripts(&env);
                    }
                }
                system::save_settings(self.settings());
                self.finish_approval(approve::Answer::Ask);
            }
            Action::Autostart => {
                let target = self.host.0 as isize;
                system::set_autostart(!system::autostart_enabled(), move || unsafe {
                    let _ = PostMessageW(Some(HWND(target as _)), WM_AUTOSTART_DONE, WPARAM(0), LPARAM(0));
                });
            }
            Action::MonitorPrimary => self.choose_monitor(monitor::Choice::Primary),
            Action::MonitorAll => self.choose_monitor(monitor::Choice::All),
            Action::Monitor(index) => {
                let listed = self.settings_win.as_ref().and_then(|win| win.model.monitors.get(index)).map(|m| m.id.clone());
                if let Some(id) = listed.or_else(|| self.monitors.get(index).map(|m| m.id.clone())).filter(|id| !id.is_empty()) {
                    self.choose_monitor(monitor::toggled(&self.monitor_choice, &id));
                }
            }
            Action::StayOver(index) => {
                let shown = self.settings_win.as_ref().and_then(|win| win.model.stay_over_apps.get(index));
                if let Some(exe) = shown.or_else(|| self.listed_apps.get(index)).map(|app| app.exe.clone()) {
                    self.stay_over = screen::toggle_app(&self.stay_over, &exe);
                    system::save_settings(self.settings());
                    self.check_screens();
                }
            }
            Action::Robot => {
                self.robot_on = !self.robot_on;
                system::save_settings(self.settings());
                self.refresh_robot();
            }
            Action::VolumeKeys => {
                status::take_volume_keys(!status::taking_volume_keys());
                system::save_settings(self.settings());
            }
            Action::Lang(lang) => {
                i18n::set_lang(lang);
                self.refresh_app_list();
                system::save_settings(self.settings());
                (self.time, self.date) = system::clock();
                self.redraw_all();
            }
            Action::OpenRepo => unsafe {
                let url = windows::core::HSTRING::from(REPO_URL);
                ShellExecuteW(None, w!("open"), &url, None, None, SW_SHOWNORMAL);
            },
            Action::Donate => unsafe {
                let url = windows::core::HSTRING::from(DONATE_URL);
                ShellExecuteW(None, w!("open"), &url, None, None, SW_SHOWNORMAL);
            },
            Action::Quit => unsafe {
                let _ = DestroyWindow(self.host);
            },
            Action::Go(_) | Action::Close | Action::LangMenu => {}
        }
    }

    fn settings_model(&self) -> settings_win::Model {
        settings_win::Model {
            minimal: self.minimal,
            robot: self.robot_on,
            glass: self.look.glass,
            glass_style: self.look.glass_style,
            theme: self.look.theme,
            glass_tint: self.look.glass_tint,
            glass_blur: self.look.glass_blur,
            glass_alpha: render::glass_alpha(self.look.light(), self.look.glass_tint),
            style: self.look.style,
            hud_size: self.hud_size,
            pages: render::pages_on(),
            nav_always: self.nav_always,
            nav_labels: self.nav_labels,
            approve: self.approve.is_enabled(),
            volume_keys: status::taking_volume_keys(),
            activity: self.activity.enabled,
            open_apps: self.open_apps,
            share_localsend: self.share_localsend,
            share_wireferry: self.share_wireferry,
            autostart: system::autostart_enabled(),
            lang: i18n::lang(),
            hooks: hooks::Env::real().map_or([false; 4], |env| hooks::ALL.map(|h| hooks::is_on(&env, h))),
            hook_error: self.hook_error.clone(),
            monitor: self.monitor_choice.clone(),
            monitors: self.monitors.iter().map(|m| settings_win::MonitorItem { id: m.id.clone(), label: m.label(), note: Some(format!("{}%", m.scale_percent())) }).collect(),
            monitor_missing: self.monitors_missing > 0,
            monitor_fallback: self.monitor_fallback,
            stay_over: self.stay_over.clone(),
            stay_over_apps: self.listed_apps.clone(),
        }
    }

    fn open_settings(&mut self) {
        self.list_monitors();
        self.refresh_app_list();
        self.refresh_settings_win();
        if let Some(win) = &self.settings_win {
            unsafe {
                if IsWindow(Some(win.hwnd)).as_bool() {
                    let _ = ShowWindow(win.hwnd, SW_SHOW);
                    let _ = BringWindowToTop(win.hwnd);
                    let _ = SetForegroundWindow(win.hwnd);
                    return;
                }
            }
            self.settings_win = None;
        }
        let shown_on = self.windows.first().map(|w| (w.monitor, w.dpi_scale));
        let (rect, scale) = monitor::under_cursor(&self.monitors).map(|m| (m.rect, m.scale())).or(shown_on).unwrap_or_else(|| {
            let m = monitor::primary_fallback();
            (m.rect, m.scale())
        });
        self.settings_win = settings_win::SettingsWin::open(rect, scale, self.settings_model());
    }

    fn settings_action(&mut self, action: settings_win::Action) {
        match action {
            settings_win::Action::Close => {
                self.settings_win = None;
                return;
            }
            settings_win::Action::Go(section) => {
                if let Some(win) = &mut self.settings_win {
                    win.go(section);
                }
            }
            settings_win::Action::LangMenu => {
                if let Some(win) = &mut self.settings_win {
                    win.menu_open = !win.menu_open;
                }
            }
            other => {
                self.hook_error = None;
                self.apply_setting(other);
                let flips = !matches!(other, settings_win::Action::HudSize(_) | settings_win::Action::Autostart | settings_win::Action::MonitorPrimary | settings_win::Action::MonitorAll | settings_win::Action::Monitor(_) | settings_win::Action::StayOver(_));
                if self.hook_error.is_none() && flips {
                    if let Some(win) = &mut self.settings_win {
                        win.flipped(other);
                    }
                }
            }
        }
        let model = self.settings_model();
        if let Some(win) = &mut self.settings_win {
            win.menu_open &= action == settings_win::Action::LangMenu;
            win.model = model;
            win.mark_dirty();
        }
    }

    fn handle_settings(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let win = self.settings_win.as_mut()?;
        let point = |lp: LPARAM| ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
        match msg {
            WM_NCHITTEST => {
                use windows::Win32::Graphics::Gdi::ScreenToClient;
                let mut at = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
                unsafe {
                    let _ = ScreenToClient(win.hwnd, &mut at);
                }
                return Some(LRESULT(if win.caption(at.x as f32, at.y as f32) { HTCAPTION } else { HTCLIENT } as isize));
            }
            WM_SETCURSOR if win.hovered.is_some() => {
                unsafe { let _ = SetCursor(LoadCursorW(None, IDC_HAND).ok()); }
                return Some(LRESULT(1));
            }
            WM_MOUSEMOVE => {
                win.track_leave();
                let (x, y) = point(lp);
                if let Some(kind) = win.dragging_slider {
                    if let Some(v) = win.slider_drag(kind, x) {
                        let hov = self.preview_slider(kind, v);
                        let model = self.settings_model();
                        if let Some(w) = &mut self.settings_win {
                            w.hovered = Some(hov);
                            w.model = model;
                            w.mark_dirty();
                        }
                    }
                } else {
                    win.point_at(x, y);
                }
            }
            WM_MOUSELEAVE => {
                if win.dragging_slider.is_none() {
                    win.left();
                    win.mark_dirty();
                }
            }
            WM_MOUSEWHEEL => {
                win.wheel(((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0);
                let at = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
                let mut local = at;
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ScreenToClient(win.hwnd, &mut local);
                }
                win.point_at(local.x as f32, local.y as f32);
            }
            WM_LBUTTONDOWN => {
                let (x, y) = point(lp);
                if let Some((kind, v)) = win.slider_hit(x, y) {
                    win.dragging_slider = Some(kind);
                    unsafe { let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(win.hwnd); }
                    let hov = self.preview_slider(kind, v);
                    let model = self.settings_model();
                    if let Some(w) = &mut self.settings_win {
                        w.hovered = Some(hov);
                        w.model = model;
                        w.mark_dirty();
                    }
                }
            }
            WM_LBUTTONUP => {
                let (x, y) = point(lp);
                if let Some(kind) = win.dragging_slider.take() {
                    unsafe { let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture(); }
                    if let Some(v) = win.slider_drag(kind, x) {
                        self.preview_slider(kind, v);
                    }
                    system::save_settings(self.settings());
                    let model = self.settings_model();
                    if let Some(w) = &mut self.settings_win {
                        w.model = model;
                        w.hovered = w.hit(x, y);
                        w.mark_dirty();
                    }
                } else if let Some(action) = win.hit(x, y) {
                    if !matches!(action, settings_win::Action::GlassTint(_) | settings_win::Action::GlassBlur(_)) {
                        self.settings_action(action);
                    }
                } else if win.menu_open {
                    win.menu_open = false;
                    win.mark_dirty();
                }
            }
            WM_CAPTURECHANGED => {
                if win.dragging_slider.take().is_some() {
                    system::save_settings(self.settings());
                }
            }
            WM_KEYDOWN if wp.0 == 0x1B && win.menu_open => {
                win.menu_open = false;
                win.mark_dirty();
            }
            WM_KEYDOWN if wp.0 == 0x1B => self.settings_win = None,
            WM_CLOSE => self.settings_win = None,
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn handle(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_AUTOSTART_DONE => {
                let model = self.settings_model();
                if let Some(win) = &mut self.settings_win {
                    if win.model.autostart != model.autostart {
                        win.flipped(settings_win::Action::Autostart);
                    }
                    win.model = model;
                    win.draw();
                }
            }
            WM_TIMER => match wp.0 {
                T_CHECK => self.tick(),
                T_SETTLE => {
                    unsafe { let _ = KillTimer(Some(self.host), T_SETTLE); }
                    self.check_screens();
                }
                T_CONN => self.next_connection_banner(),
                T_ALERT => {
                    self.stop_banner_timers();
                    self.conn_busy = false;
                    self.end_alerts();
                    self.finish_approval(approve::Answer::Ask);
                    let approving = self.approval.is_some();
                    for w in self.windows.iter_mut().filter(|w| w.hover_in && !approving) {
                        if w.notch.on_enter() {
                            unsafe { SetTimer(Some(w.hwnd), T_DWELL, DWELL_MS, None) };
                        }
                    }
                    self.kick_all();
                }
                _ => return None,
            },
            WM_SCREENEVENT => {
                self.windows.iter_mut().for_each(NotchWin::bump_liquid_poll);
                self.check_soon();
            }
            WM_LOCKKEY => {
                let (name, on) = status::lock_state(wp.0);
                self.show_banner(status_toast(tr("Bàn phím", "Keyboard"), name.to_string(), on_off(on), None, render::ICON_KEYBOARD), STATUS_MS);
            }
            WM_SCREENS => self.take_screens(),
            WM_VOLUMEKEY => self.audio.volume_key(wp.0 as u16),
            WM_VOLUME => {
                let (pct, muted) = (wp.0 as u8, lp.0 != 0);
                let title = if muted { tr("Đã tắt tiếng", "Muted").to_string() } else { format!("{} {pct}%", tr("Âm lượng", "Volume")) };
                let level = if muted { 0.0 } else { pct as f32 / 100.0 };
                self.show_banner(status_toast(tr("Loa", "Speaker"), title, "", Some(level), if muted { render::ICON_MUTE } else { render::ICON_VOLUME }), STATUS_MS);
                self.redraw_resting();
            }
            WM_MIC => self.mic_changed(lp.0 != 0),
            WM_MIC_FOUND => self.mic_muted = Some(lp.0 != 0),
            WM_POWERBROADCAST if wp.0 as u32 == PBT_APMPOWERSTATUSCHANGE => system::battery_changed(),
            WM_POWERBROADCAST if wp.0 as u32 == PBT_POWERSETTINGCHANGE => {
                let setting = unsafe { (lp.0 as *const POWERBROADCAST_SETTING).as_ref() };
                let data = setting.map(|ps| (&ps.PowerSetting, unsafe { std::slice::from_raw_parts(ps.Data.as_ptr(), ps.DataLength as usize) }));
                if let Some(lit) = data.and_then(|(setting, data)| status::display_lit(setting, data)) {
                    self.display_changed(lit);
                }
                let level = data.and_then(|(setting, data)| status::brightness_setting(setting, data));
                if let Some(p) = level {
                    if self.last_brightness.is_some_and(|before| before != p) {
                        self.show_banner(status_toast(tr("Màn hình", "Display"), format!("{} {p}%", tr("Độ sáng", "Brightness")), "", Some(p as f32 / 100.0), render::ICON_BRIGHTNESS), STATUS_MS);
                    }
                    self.last_brightness = Some(p);
                }
                return Some(LRESULT(1));
            }
            WM_MUSIC => {
                self.refresh_music();
                self.redraw_resting();
            }
            activity::WM_ACTIVITY => {
                let current = self.activity.latest(Instant::now());
                self.activity_banner(current);
            }
            notify::WM_NOTIFY => {
                let (new, notes) = self.notifications.take();
                let (listed, mut queued) = (notes.is_some(), false);
                if let Some(list) = notes {
                    self.notes = list;
                    self.clamp_scrolls();
                }
                if !new.is_empty() {
                    let mut pushed = false;
                    for toast in new {
                        let dup = self.conn_queue.last().or_else(|| self.banner.as_ref().filter(|_| self.in_alert()))
                            .is_some_and(|last| last.app == toast.app && last.title == toast.title && last.body == toast.body);
                        if !dup {
                            self.conn_queue.push(toast);
                            pushed = true;
                        }
                    }
                    if !self.conn_busy && !self.banner_paused && self.has_room() && self.approval.is_none() {
                        self.next_connection_banner();
                    } else {
                        queued = pushed;
                    }
                }
                for at in 0..self.windows.len() {
                    let w = &self.windows[at];
                    if !w.animating && ((listed && w.active_page == Some(Page::Notify)) || (queued && w.in_alert())) {
                        self.redraw(at);
                    }
                }
            }
            WM_CONN => {
                self.weather.refresh();
                let mut shown_at = None;
                let mut replaces = None;
                for e in connectivity::take_events() {
                    let now = Instant::now();
                    match &e {
                        Event::Device { up: true, .. } | Event::DeviceBattery { .. } if self.conn_list.as_ref().is_some_and(|l| l.hushes_devices(now)) => {}
                        Event::Device { up: false, .. } => self.conn_queue.push(connection_toast(e)),
                        Event::DeviceBattery { name, percent, .. } => {
                            if self.conn_list.as_mut().is_some_and(|l| device_battery(l, name, *percent, now)) {
                                shown_at = Some(now);
                            } else {
                                self.conn_queue.push(connection_toast(e));
                            }
                        }
                        _ => {
                            let expected = vpn_expected(self.vpn_was_up, self.vpn_lost, &e, self.conn_list.as_ref(), now);
                            if matches!(e, Event::Vpn(false)) && self.vpn_was_up && !expected {
                                self.vpn_lost = Some(now);
                            }
                            let devices = connectivity::expected_devices();
                            replaces.get_or_insert(self.conn_list.as_ref().is_some_and(|l| l.fresh(now)));
                            let list = conn_list_add(self.conn_list.take(), &e, now, Expect { vpn: self.vpn_was_up, devices: &devices });
                            self.vpn_was_up = expected;
                            self.conn_list = Some(list);
                            shown_at = Some(now);
                        }
                    }
                }
                if let Some(now) = shown_at {
                    let t = self.conn_list.as_ref().map(|l| (list_toast(l), l.life_ms(now)));
                    if let Some((t, ms)) = t {
                        self.show_connection_list(t, ms, replaces.unwrap_or(false));
                    }
                }
                if !self.conn_busy && !self.conn_queue.is_empty() {
                    self.next_connection_banner();
                }
            }
            localsend::WM_LOCALSEND => {
                if self.localsend.take_picked_ready() && render::page_shown(Page::LocalSend) {
                    let asker = self.picker_from.take().and_then(|hwnd| self.window_at(hwnd)).filter(|at| !self.windows[*at].hidden);
                    if let Some(at) = asker.or_else(|| self.windows.iter().position(|w| !w.hidden)) {
                        self.leave_editing(&[self.windows[at].hwnd]);
                        self.open_page(at, Page::LocalSend);
                    }
                }
                if let Some((title, body, open_dir)) = self.localsend.take_done_banner() {
                    let toast = Toast {
                        app: title.clone(),
                        title,
                        body,
                        level: None,
                        icon: Some("\u{E72D}"),
                        image: None,
                        open: open_dir.map(|p| p.to_string_lossy().into_owned()),
                        badge: None,
                        choices: Vec::new(),
                        app_id: None,
                        rows: Vec::new(),
                    };
                    self.show_banner(toast, ALERT_MS);
                }
                self.localsend.recheck_idle();
                self.show_sharing();
                self.kick_all();
                return Some(LRESULT(0));
            }
            approve::WM_APPROVE => {
                if self.approval.as_ref().is_some_and(|p| self.approve.take_cancelled(p.id)) {
                    self.finish_approval(approve::Answer::Ask);
                }
                self.approve_next();
                return Some(LRESULT(0));
            }
            usage::WM_USAGE if !render::page_shown(Page::Usage) => return Some(LRESULT(0)),
            usage::WM_USAGE => {
                let snap = self.usage.snapshot();
                render::set_usage_apps(snap.mask());
                let day = (usage::now_secs() + system::utc_offset_min() * 60).div_euclid(86_400);
                self.usage_alerts.extend(self.usage_watch.check(&snap, day));
                for w in &mut self.windows {
                    show_usage(w, &snap);
                }
                self.usage_banner();
                self.kick_all();
                return Some(LRESULT(0));
            }
            WM_WEATHER => {
                let before = self.wx.place.clone();
                self.wx = self.weather.snapshot();
                if self.wx.place != before {
                    system::save_settings(self.settings());
                }
                if self.awaiting_city && !self.wx.looking {
                    self.awaiting_city = false;
                    if self.wx.not_found.is_none() {
                        self.city_draft.clear();
                        if self.editing_hwnd.and_then(|hwnd| self.window_at(hwnd)).is_some_and(|at| self.windows[at].page == Page::Weather) {
                            self.end_edit();
                        }
                    }
                }
                self.redraw_resting();
            }
            WM_POWERBROADCAST if wp.0 as u32 == PBT_APMRESUMEAUTOMATIC => self.weather.refresh(),
            WM_DEVICECHANGE => {
                if let Some((change, path)) = usb::parse_message(wp, lp) {
                    self.usb_changed(change, &path);
                }
            }
            WM_TRAY => {
                match (lp.0 & 0xffff) as u32 {
                    WM_LBUTTONUP => self.open_settings(),
                    WM_RBUTTONUP | WM_CONTEXTMENU => self.menu(),
                    _ => {}
                }
            }
            WM_RELAYOUT => self.reconcile_monitors(true),
            WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                self.look.system_light = system::windows_light();
                self.apply_look();
                self.reconcile_monitors(msg == WM_DISPLAYCHANGE);
            }
            m if m == self.taskbar_created && m != 0 => self.tray(NIM_ADD),
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn asks_here(&self, at: usize) -> bool {
        self.approval.is_some() && self.windows[at].in_alert()
    }

    fn handle_notch(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let at = self.window_at(hwnd)?;
        let lp = if (WM_MOUSEMOVE..=WM_MBUTTONDBLCLK).contains(&msg) { self.windows[at].renderer.canvas_point(lp) } else { lp };
        match msg {
            WM_TIMER => match wp.0 {
                T_DWELL => {
                    let w = &mut self.windows[at];
                    w.stop_dwell();
                    let inside = w.cursor_inside();
                    w.hover_in &= inside;
                    w.notch.on_dwell(inside);
                    self.pin_nav(at);
                    self.kick(at);
                }
                T_CARET => {
                    self.caret = !self.caret;
                    self.mark_dirty(at);
                }
                _ => return None,
            },
            WM_MOUSEMOVE => {
                if self.windows[at].seek_drag.is_some() {
                    self.update_seek(at, (lp.0 & 0xffff) as i16 as f32);
                    return Some(LRESULT(0));
                }
                if !self.windows[at].tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.windows[at].hwnd, dwHoverTime: 0 };
                    self.windows[at].tracking = unsafe { TrackMouseEvent(&mut tme) }.is_ok();
                }
                if self.windows[at].cursor_inside() {
                    self.pause_banner(at);
                }
                if !self.windows[at].hover_in && self.windows[at].cursor_inside() {
                    self.windows[at].hover_in = true;
                    if self.windows[at].notch.on_enter() && self.banner_target(at).is_none() && !self.asks_here(at) {
                        unsafe { SetTimer(Some(self.windows[at].hwnd), T_DWELL, DWELL_MS, None) };
                    }
                    self.kick(at);
                }
                let hover = if self.windows[at].notch.mode == Mode::Expanded {
                    let x = (lp.0 & 0xffff) as i16 as f32;
                    let y = ((lp.0 >> 16) & 0xffff) as i16 as f32 - self.windows[at].top_px();
                    self.hit(at, x, y)
                } else { None };
                if hover != self.windows[at].hovered_button { self.windows[at].hovered_button = hover; self.mark_dirty(at); }
                if self.windows[at].notch.mode == Mode::Expanded {
                    let (x, y) = ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32 - self.windows[at].top_px());
                    if self.nav_always {
                        self.set_nav(at, true);
                    } else if !self.windows[at].renderer.nav_open && hover == Some(Button::Dots) {
                        self.set_nav(at, true);
                    } else if self.windows[at].renderer.nav_open && !render::in_nav_zone(self.windows[at].win.2 as f32 / 2.0, self.windows[at].scale, render::panel_size(self.windows[at].page)[1], self.windows[at].renderer.nav_labels, x, y) {
                        self.set_nav(at, false);
                    }
                }
                let hot = self.windows[at].notch.mode == Mode::Alert && self.banner_target(at).is_some() && {
                    let (x, y) = ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32 - self.windows[at].top_px());
                    self.windows[at].over_banner_close(x, y)
                };
                if hot != self.windows[at].renderer.close_hot { self.windows[at].renderer.close_hot = hot; self.mark_dirty(at); }
            }
            WM_SETCURSOR if self.banner_target(at).is_some() || self.asks_here(at) => {
                unsafe { let _ = SetCursor(LoadCursorW(None, IDC_HAND).ok()); }
                return Some(LRESULT(1));
            }
            WM_SETCURSOR if self.windows[at].hovered_button.is_some_and(|b| b.enabled(self.track.as_ref())) => {
                let cursor = if self.windows[at].hovered_button == Some(Button::ListInput) { IDC_IBEAM } else { IDC_HAND };
                unsafe { let _ = SetCursor(LoadCursorW(None, cursor).ok()); }
                return Some(LRESULT(1));
            }
            WM_MOUSELEAVE => {
                if self.windows[at].seek_drag.is_some() {
                    self.windows[at].tracking = false;
                    return Some(LRESULT(0));
                }
                self.windows[at].hovered_button = None;
                if std::mem::take(&mut self.windows[at].renderer.close_hot) { self.mark_dirty(at); }
                self.windows[at].tracking = false;
                self.windows[at].hover_in = false;
                self.resume_banner();
                self.windows[at].stop_dwell();
                if !self.edits(at) && self.windows[at].seek_drag.is_none() {
                    self.windows[at].notch.on_leave();
                }
                self.kick(at);
            }
            WM_CHAR if self.edits(at) => self.type_char(at, wp.0 as u16),
            WM_ACTIVATE if self.edits(at) && (wp.0 & 0xffff) as u32 == WA_INACTIVE => self.end_edit(),
            WM_MOUSEWHEEL if self.windows[at].notch.mode == Mode::Expanded && matches!(self.windows[at].page, Page::Todo | Page::Notify | Page::Task) => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16;
                let max = self.rows(at).saturating_sub(if self.windows[at].page == Page::Notify { NOTE_ROWS } else { LIST_ROWS });
                let scroll = match self.windows[at].page {
                    Page::Notify => &mut self.windows[at].note_scroll,
                    Page::Task => &mut self.windows[at].task_scroll,
                    _ => &mut self.windows[at].todo_scroll,
                };
                *scroll = if delta > 0 { scroll.saturating_sub(1) } else { (*scroll + 1).min(max) };
                if self.windows[at].page == Page::Notify { self.kick(at); } else { self.redraw(at); }
            }
            WM_LBUTTONDOWN => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32 - self.windows[at].top_px();
                if self.windows[at].notch.mode == Mode::Expanded && self.hit(at, x, y) == Some(Button::Seek) {
                    self.windows[at].seek_drag = self.track.as_ref().and_then(SeekDrag::new);
                    if self.windows[at].seek_drag.is_some() {
                        unsafe { SetCapture(self.windows[at].hwnd); }
                        if unsafe { GetCapture() } != self.windows[at].hwnd { self.windows[at].seek_drag = None; }
                        self.windows[at].hovered_button = Some(Button::Seek);
                        self.update_seek(at, x);
                    }
                }
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                self.windows[at].cancel_seek();
                self.release_stale_hover(at);
                self.redraw(at);
            }
            WM_LBUTTONUP => {
                let x = (lp.0 & 0xffff) as i16 as f32;
                let y = ((lp.0 >> 16) & 0xffff) as i16 as f32 - self.windows[at].top_px();
                if self.windows[at].seek_drag.is_some() {
                    self.update_seek(at, x);
                    let drag = self.windows[at].seek_drag.take().unwrap();
                    if drag.current(self.music.snapshot().as_ref()) {
                        self.music.seek(&drag.track);
                        let mut preview = drag.track;
                        preview.at = Some(Instant::now());
                        self.track = Some(preview);
                    }
                    self.windows[at].release_capture();
                    self.release_stale_hover(at);
                    self.redraw(at);
                    return Some(LRESULT(0));
                }
                if let Some(p) = self.approval.as_ref().filter(|_| self.windows[at].notch.mode == Mode::Alert) {
                    let plain = p.options.is_empty();
                    let labels = self.banner.as_ref().map(|b| b.choices.clone()).unwrap_or_default();
                    let size = self.windows[at].notch.size();
                    let hit = render::approve_buttons(self.windows[at].win.2 as f32 / 2.0, self.windows[at].scale, size[0], size[1], &labels)
                        .iter().position(|b| x >= b.left && x <= b.right && y >= b.top && y <= b.bottom);
                    if let Some(i) = hit {
                        self.finish_approval(match (plain, i) {
                            (true, 0) => approve::Answer::Allow,
                            (true, _) => approve::Answer::Deny,
                            (false, i) => approve::Answer::Choice(i),
                        });
                    }
                    return Some(LRESULT(0));
                }
                match self.banner_target(at) {
                    Some(_) if self.windows[at].over_banner_close(x, y) => {
                        self.stop_banner_timers();
                        self.windows.iter().for_each(NotchWin::stop_dwell);
                        self.conn_busy = false;
                        self.conn_queue.clear();
                        self.banner_paused = false;
                        self.windows.iter_mut().for_each(NotchWin::end_banner_swap);
                        self.end_alerts();
                    }
                    Some(_) => self.open_banner_target(at),
                    None => {
                        if !self.bubble_click(at, x, y) {
                            self.click(at, x, y);
                        }
                    }
                }
            }
            render::WM_ICONS => {
                let w = &self.windows[at];
                if w.active_page == Some(Page::Notify) || (!w.hidden && w.in_alert()) {
                    self.redraw(at);
                }
            }
            WM_DROPFILES => {
                let hdrop = HDROP(wp.0 as _);
                let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
                let mut paths = Vec::new();
                for i in 0..count {
                    let len = unsafe { DragQueryFileW(hdrop, i, None) };
                    if len > 0 {
                        let mut buf = vec![0u16; len as usize + 1];
                        unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) };
                        if let Ok(s) = String::from_utf16(&buf[..len as usize]) {
                            paths.push(std::path::PathBuf::from(s));
                        }
                    }
                }
                unsafe { DragFinish(hdrop) };
                if !paths.is_empty() && render::page_shown(Page::LocalSend) {
                    self.leave_editing(&[self.windows[at].hwnd]);
                    self.open_page(at, Page::LocalSend);
                    self.localsend.set_page_open(true);
                    self.localsend.queue_files(paths);
                    self.windows[at].renderer.localsend = self.localsend.snapshot();
                    self.kick(at);
                }
                return Some(LRESULT(0));
            }
            WM_WINDOWPOSCHANGING => {
                let p = self.windows[at].renderer.placed();
                if p.2 > 0 && p.3 > 0 && lp.0 != 0 {
                    let wp = unsafe { &mut *(lp.0 as *mut WINDOWPOS) };
                    if (wp.flags & SWP_NOMOVE).0 == 0 {
                        wp.x = p.0;
                        wp.y = p.1;
                    }
                    if (wp.flags & SWP_NOSIZE).0 == 0 {
                        wp.cx = p.2;
                        wp.cy = p.3;
                    }
                }
            }
            WM_DPICHANGED => unsafe {
                let _ = PostMessageW(Some(self.host), WM_RELAYOUT, WPARAM(0), LPARAM(0));
            },
            WM_CLOSE => unsafe {
                let _ = PostMessageW(Some(self.host), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

fn banner_swap(since: Instant) -> f32 {
    (since.elapsed().as_secs_f32() / anim::BANNER_SWAP_S).min(1.0)
}

fn show_usage(w: &mut NotchWin, snap: &usage::Snapshot) {
    let tabs = || 0..usage::APPS.len();
    if !w.usage_tab_chosen || !snap.shown(usage::APPS[w.renderer.usage_tab]) {
        w.renderer.usage_tab = tabs().find(|&i| snap.get(usage::APPS[i]).is_some()).or_else(|| tabs().find(|&i| snap.shown(usage::APPS[i]))).unwrap_or(0);
    }
    w.renderer.usage = snap.clone();
}

fn about_text(version: &str) -> String {
    let what = tr(
        "Notch kiểu Dynamic Island cho Windows: giờ, pin, nhạc, việc cần làm, thông báo, sức khỏe và banner trạng thái. Viết bằng Rust và Direct2D, không dùng WebView.",
        "A Dynamic Island-style notch for Windows: clock, battery, music, tasks, notifications, health and status banners. Written in Rust and Direct2D, no WebView.",
    );
    format!("PUW Notch {version}\n\n{what}\n\n{REPO_URL}")
}

fn minute_of_day(stamp: u64) -> u32 {
    ((stamp / 100 % 100) * 60 + stamp % 100) as u32
}

fn idle_seconds() -> u32 {
    let mut lii = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        if GetLastInputInfo(&mut lii).as_bool() {
            windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(lii.dwTime) / 1000
        } else {
            0
        }
    }
}

fn app_icon(small: bool) -> HICON {
    unsafe {
        let module = GetModuleHandleW(None).ok().map(HINSTANCE::from);
        let (cx, cy) = if small { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) } else { (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON)) };
        LoadImageW(module, PCWSTR(1 as _), IMAGE_ICON, cx, cy, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
    }
}

fn status_toast(source: &str, title: String, body: &str, level: Option<f32>, icon: &'static str) -> Toast {
    Toast { app: source.to_string(), title, body: body.to_string(), level, icon: Some(icon), image: None, open: None, badge: None, choices: Vec::new(), app_id: None, rows: Vec::new() }
}

fn is_activity_app(app: &str) -> bool {
    [tr("Tệp", "Files"), tr("Tải xuống", "Download"), tr("Build", "Build")].contains(&app)
}

fn activity_icon(kind: activity::ActivityKind) -> &'static str {
    use activity::ActivityKind::*;
    match kind {
        FileOp => render::ICON_COPY,
        Move => render::ICON_MOVE,
        Delete => render::ICON_TRASH,
        Download => render::ICON_DOWNLOAD,
        Build => render::ICON_BUILD,
    }
}

fn activity_toast(a: &activity::LiveActivity) -> Toast {
    use activity::ActivityKind::*;
    let icon = activity_icon(a.kind);
    let app = match a.kind {
        FileOp | Move | Delete => tr("Tệp", "Files"),
        Download => tr("Tải xuống", "Download"),
        Build => tr("Build", "Build"),
    };
    match (a.kind, a.result) {
        (Download, Some(true)) => {
            let open = a.file.as_ref().map(|f| format!("select:{}", f.display()));
            return Toast { open, ..status_toast(app, tr("Tải xuống hoàn tất", "Download complete").to_string(), &format!("{} · {}", a.title, a.detail), None, render::ICON_DONE) };
        }
        (Build, Some(ok)) => {
            let (what, icon) = if ok { (tr("hoàn tất", "finished"), render::ICON_DONE) } else { (tr("thất bại", "failed"), render::ICON_FAILED) };
            return status_toast(app, format!("{} {what}", a.title), &a.detail, None, icon);
        }
        _ => {}
    }
    let title = match a.kind {
        Download if a.title.is_empty() => tr("Đã dừng tải xuống", "Download stopped").to_string(),
        Download => format!("{}: {}", tr("Đã dừng tải xuống", "Download stopped"), a.title),
        _ => format!("{} {}", tr("Đã kết thúc:", "Ended:"), a.title),
    };
    status_toast(app, title, &a.detail, None, icon)
}

fn path_link(path: &std::path::Path) -> Option<String> {
    if path.is_file() {
        return Some(format!("select:{}", path.display()));
    }
    let folder = if path.is_dir() { Some(path) } else { path.parent().filter(|dir| dir.is_dir()) };
    folder.map(|dir| dir.display().to_string())
}

fn activity_link(a: &activity::LiveActivity) -> Option<String> {
    match a.target.as_ref()? {
        activity::ActivityTarget::Pid(pid) => Some(format!("{}{pid}", notify::PID_LINK)),
        activity::ActivityTarget::Path(path) => path_link(path),
        activity::ActivityTarget::Window(_) => None,
    }
}

fn focus_toast(done: focus::Done) -> Toast {
    let min = |k: focus::Kind| k.minutes();
    let (title, body) = match (done.ended, done.next) {
        (focus::Kind::Long, _) => (tr("Xong 4 vòng", "4 rounds done").to_string(), tr("Bấm bắt đầu để làm chu kỳ mới", "Press start for a new cycle").to_string()),
        (focus::Kind::Focus, next) => {
            let rest = if next == focus::Kind::Long { tr("Nghỉ dài {0} phút", "Take a {0} min long break") } else { tr("Nghỉ {0} phút", "Take a {0} min break") };
            (fill(tr("Hết {0} phút tập trung", "{0} min of focus done"), &[&min(focus::Kind::Focus)]), fill(rest, &[&min(next)]))
        }
        (_, next) => (tr("Hết giờ nghỉ", "Break is over").to_string(), fill(tr("Sẵn sàng tập trung {0} phút", "Ready for {0} min of focus"), &[&min(next)])),
    };
    status_toast(tr("Tập trung", "Focus"), title, &body, None, render::ICON_REMINDER)
}

fn turned(what: &str, on: bool) -> String {
    fill(if on { tr("Đã bật {0}", "Turned on {0}") } else { tr("Đã tắt {0}", "Turned off {0}") }, &[&what])
}

fn on_off(on: bool) -> &'static str {
    if on { tr("Bật", "On") } else { tr("Tắt", "Off") }
}

fn open_target(target: &str) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        match target.strip_prefix("select:") {
            Some(file) => ShellExecuteW(None, w!("open"), w!("explorer.exe"), &windows::core::HSTRING::from(format!("/select,\"{file}\"")), None, SW_SHOWNORMAL),
            None => ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(target), None, None, SW_SHOWNORMAL),
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Domain {
    Air,
    Net,
    Bt,
}

fn subject(e: &Event) -> Option<&'static str> {
    match e {
        Event::Airplane(_) => Some("air"),
        Event::Radio(RadioType::Wifi, _) => Some("wifi"),
        Event::Radio(RadioType::Bluetooth, _) => Some("bt"),
        Event::Radio(RadioType::Mobile, _) => Some("mobile"),
        Event::Net(_) => Some("net"),
        Event::Vpn(_) => Some("vpn"),
        Event::Device { .. } | Event::DeviceBattery { .. } => None,
    }
}

fn domain_of(e: &Event) -> Domain {
    match e {
        Event::Airplane(_) => Domain::Air,
        Event::Radio(RadioType::Bluetooth, _) | Event::Device { .. } | Event::DeviceBattery { .. } => Domain::Bt,
        _ => Domain::Net,
    }
}

struct ConnList {
    head: Toast,
    head_row: String,
    rows: Vec<Row>,
    at: Instant,
    single: bool,
    devices_head: bool,
    devices: usize,
    net: Option<Row>,
    vpn: Option<Row>,
    deadline: Instant,
    domain: Domain,
    bt: Option<Row>,
    head_key: Option<&'static str>,
    before: Option<Box<ConnList>>,
}

impl ConnList {
    fn new(head: Toast, head_row: String, rows: Vec<Row>, at: Instant, domain: Domain) -> Self {
        ConnList { head, head_row, rows, at, single: false, devices_head: false, devices: 0, net: None, vpn: None, deadline: at, domain, bt: None, head_key: None, before: None }
    }

    fn take_in(&mut self, old: ConnList, keep_steps: bool) {
        let ConnList { head_row, head_key, rows, at, single, devices_head, net, vpn, deadline, domain, before, .. } = old;
        if let Some(b) = before {
            self.take_in(*b, keep_steps);
        }
        let bt_on_text = row_text(&Event::Radio(RadioType::Bluetooth, true));
        let mut bt_head = domain == Domain::Bt && head_row == bt_on_text;
        let mut told = Vec::new();
        if !single && !devices_head && !bt_head && !head_row.is_empty() {
            told.push(Row::line(head_row, at).keyed(head_key));
        }
        let mut had_device = single;
        for r in rows {
            if r.icon.is_some() {
                had_device |= r.state == RowState::Done;
            } else if r.text == bt_on_text {
                bt_head = true;
            } else {
                told.push(r);
            }
        }
        for r in told {
            if !self.rows.iter().any(|x| x.text == r.text) {
                self.rows.push(r);
            }
        }
        if keep_steps {
            if bt_head || had_device {
                self.bt.get_or_insert_with(|| Row::line(bt_on_text, at));
            }
            self.net = net.or(self.net.take());
            self.vpn = vpn.or(self.vpn.take());
            self.deadline = self.deadline.max(deadline);
        }
    }

    fn rows_shown(&self) -> Vec<Row> {
        let (devices, told): (Vec<Row>, Vec<Row>) = self.rows.iter().cloned().partition(|r| r.icon.is_some());
        told.into_iter().chain(self.bt.iter().cloned()).chain(self.net.iter().cloned()).chain(self.vpn.iter().cloned()).chain(devices).collect()
    }

    fn hushes_devices(&self, now: Instant) -> bool {
        self.domain == Domain::Air && self.fresh(now)
    }

    fn start_devices(&mut self, devices: &[(String, connectivity::DeviceKind)], now: Instant) {
        let missing: Vec<_> = devices.iter().filter(|(name, _)| !self.rows.iter().any(|r| r.icon.is_some() && r.text == *name)).take(MAX_WAIT_DEVICES).collect();
        for (name, kind) in missing {
            let mut row = device_row(name, render::device_icon(*kind), None, now);
            row.state = RowState::Wait;
            self.rows.push(row);
        }
        if !devices.is_empty() {
            self.deadline = now + Duration::from_millis(WAIT_MAX_MS as u64);
        }
    }

    fn start_waiting(&mut self, vpn_expected: bool, now: Instant) {
        if self.net.is_none() {
            self.net = Some(Row::step(tr("Kết nối mạng", "Network connection").to_string(), RowState::Wait, now));
        }
        if self.vpn.is_none() && vpn_expected {
            let state = if self.net.as_ref().is_some_and(|n| n.state == RowState::Done) { RowState::Wait } else { RowState::Todo };
            self.vpn = Some(Row::step("VPN".to_string(), state, now));
        }
        self.deadline = now + Duration::from_millis(WAIT_MAX_MS as u64);
    }

    fn pending(&self) -> bool {
        self.net.iter().chain(self.vpn.iter()).any(|r| matches!(r.state, RowState::Wait | RowState::Todo))
            || self.rows.iter().any(|r| r.icon.is_some() && r.state == RowState::Wait)
    }

    fn life_ms(&self, now: Instant) -> u32 {
        if self.pending() {
            (self.deadline.saturating_duration_since(now).as_millis() as u32).saturating_add(1500)
        } else {
            ALERT_MS
        }
    }

    fn done_coming_back(&self, e: &Event, now: Instant) -> bool {
        let awaiting_radios = self.net.is_none() && now.saturating_duration_since(self.at) < Duration::from_millis(RADIOS_MS as u64);
        matches!(e, Event::Radio(..)) && self.domain == Domain::Air && !self.pending() && !awaiting_radios && self.head_row == row_text(&Event::Airplane(false))
    }

    fn fresh(&self, now: Instant) -> bool {
        if self.pending() { now < self.deadline } else { now.saturating_duration_since(self.at) < Duration::from_millis(ALERT_MS as u64) }
    }

    fn expire(&mut self, now: Instant) -> bool {
        if !self.pending() || now < self.deadline {
            return false;
        }
        if self.net.as_ref().is_some_and(|n| n.state == RowState::Wait) {
            self.net = Some(Row::step(tr("Không kết nối được", "Could not connect").to_string(), RowState::Failed, now));
        }
        if self.vpn.as_ref().is_some_and(|v| v.state != RowState::Done) {
            self.vpn = None;
        }
        self.rows.retain(|r| !(r.icon.is_some() && r.state == RowState::Wait));
        self.at = now;
        true
    }

    fn step_event(&mut self, e: &Event, now: Instant) -> bool {
        match e {
            Event::Net(Net::Offline) if self.net.as_ref().is_some_and(|n| n.state != RowState::Done) => true,
            Event::Vpn(false) if self.vpn.as_ref().is_some_and(|v| v.state != RowState::Done) => true,
            Event::Net(Net::Online { .. }) if self.net.is_some() => {
                self.rows.retain(|r| r.key != Some("net"));
                self.net = Some(Row::line(row_text(e), now));
                if let Some(v) = self.vpn.as_mut().filter(|v| v.state == RowState::Todo) {
                    (v.state, v.at) = (RowState::Wait, now);
                }
                true
            }
            Event::Net(Net::Limited { .. }) if self.net.as_ref().is_some_and(|n| n.state == RowState::Wait) => {
                self.net = Some(Row::step(row_text(e), RowState::Failed, now));
                self.vpn = None;
                true
            }
            Event::Vpn(true) if self.vpn.is_some() || self.net.is_some() => {
                self.rows.retain(|r| r.key != Some("vpn"));
                self.vpn = Some(Row::line(row_text(e), now));
                true
            }
            Event::Radio(RadioType::Bluetooth, true) if self.domain == Domain::Air => {
                self.bt.get_or_insert_with(|| Row::line(row_text(e), now));
                true
            }
            Event::Radio(RadioType::Wifi, false) => {
                (self.net, self.vpn) = (None, None);
                self.rows.retain(|r| r.key != Some("net"));
                false
            }
            _ => false,
        }
    }

    fn takes_devices(&self) -> bool {
        self.devices_head || (self.domain == Domain::Bt && self.rows.iter().any(|r| r.icon.is_some()))
    }
}

const WAIT_MAX_MS: u32 = 15_000;
const RADIOS_MS: u32 = 3_000;

const MAX_ROWS: usize = 8;
const MAX_WAIT_DEVICES: usize = 5;

#[derive(Clone, Copy, Default)]
struct Expect<'a> {
    vpn: bool,
    devices: &'a [(String, connectivity::DeviceKind)],
}

fn devices_title(n: usize) -> String {
    fill(tr("{0} thiết bị Bluetooth", "{0} Bluetooth devices"), &[&n])
}

fn low_battery(value: Option<&str>) -> bool {
    value.and_then(|v| v.trim_end_matches('%').parse::<u8>().ok()).is_some_and(|p| p <= connectivity::LOW_BATTERY)
}

fn device_row(name: &str, icon: &'static str, value: Option<String>, at: Instant) -> Row {
    Row { text: name.to_string(), at, icon: Some(icon), low: low_battery(value.as_deref()), value, state: RowState::Done, key: None }
}

fn device_connected(fresh: Option<ConnList>, e: &Event, now: Instant) -> ConnList {
    let Event::Device { name, kind, battery, .. } = e else { unreachable!("a device event") };
    let value = battery.map(|p| format!("{p}%"));
    match fresh {
        Some(mut l) if l.single => {
            if l.head.title == *name {
                l.head.badge = l.head.badge.take().or(value);
            } else {
                let first = device_row(&l.head.title, l.head.icon.unwrap_or(render::ICON_BT), l.head.badge.clone(), l.at);
                l.rows = vec![first, device_row(name, render::device_icon(*kind), value, now)];
                (l.single, l.devices_head, l.devices) = (false, true, 2);
                l.head_row = String::new();
                l.head = status_toast("Bluetooth", devices_title(2), "", None, render::ICON_BT);
            }
            l.at = now;
            l
        }
        Some(mut l) if l.takes_devices() => {
            match l.rows.iter_mut().find(|r| r.icon.is_some() && r.text == *name) {
                Some(row) => {
                    row.value = value.or(row.value.take());
                    row.low = low_battery(row.value.as_deref());
                    if row.state == RowState::Wait {
                        (row.state, row.at) = (RowState::Done, now);
                    }
                }
                None => {
                    l.devices += 1;
                    if l.rows.len() < MAX_ROWS {
                        l.rows.push(device_row(name, render::device_icon(*kind), value, now));
                    }
                }
            }
            if l.devices_head {
                l.head.title = devices_title(l.devices);
            }
            l.at = now;
            l
        }
        other => ConnList { single: true, before: other.map(Box::new), ..ConnList::new(connection_toast(e.clone()), name.clone(), Vec::new(), now, Domain::Bt) },
    }
}

fn device_battery(l: &mut ConnList, name: &str, percent: u8, now: Instant) -> bool {
    if !l.fresh(now) {
        return false;
    }
    let value = format!("{percent}%");
    if l.single && l.head.title == name {
        l.head.badge = Some(value);
        if percent <= connectivity::LOW_BATTERY {
            l.head.body = tr("Pin yếu, nên sạc", "Low battery, charge soon").to_string();
        }
    } else if let Some(row) = l.rows.iter_mut().find(|r| r.icon.is_some() && r.text == name) {
        row.low = percent <= connectivity::LOW_BATTERY;
        row.value = Some(value);
    } else {
        return false;
    }
    l.at = now;
    true
}

fn row_text(e: &Event) -> String {
    let radio = |name: &str, on: bool| format!("{name} {}", if on { tr("bật", "on") } else { tr("tắt", "off") });
    match e {
        Event::Radio(RadioType::Wifi, on) => radio("Wi-Fi", *on),
        Event::Radio(RadioType::Bluetooth, on) => radio("Bluetooth", *on),
        Event::Radio(RadioType::Mobile, on) => radio(tr("Mạng di động", "Mobile data"), *on),
        Event::Airplane(on) => format!("{} {}", tr("Chế độ máy bay", "Airplane mode"), on_off(*on)),
        Event::Net(Net::Online { name, .. }) => fill(tr("Đã kết nối {0}", "Connected to {0}"), &[&name]),
        Event::Net(Net::Limited { .. }) => tr("Không có internet", "No internet").to_string(),
        Event::Net(Net::Offline) => tr("Mất kết nối mạng", "Disconnected").to_string(),
        Event::Vpn(up) => if *up { tr("VPN kết nối", "VPN connected") } else { tr("VPN tắt", "VPN off") }.to_string(),
        Event::Device { name, .. } | Event::DeviceBattery { name, .. } => name.clone(),
    }
}

fn conn_list_add(prev: Option<ConnList>, e: &Event, now: Instant, expect: Expect) -> ConnList {
    let fresh = prev.filter(|l| l.fresh(now));
    if matches!(e, Event::Device { up: true, .. }) {
        return device_connected(fresh, e, now);
    }
    let domain = domain_of(e);
    match fresh {
        Some(mut l) if !l.single && !matches!(e, Event::Airplane(_)) && (l.domain == domain || (l.domain == Domain::Air && !l.done_coming_back(e, now))) => {
            let key = subject(e);
            let wifi_on = matches!(e, Event::Radio(RadioType::Wifi, true));
            let bt_on = matches!(e, Event::Radio(RadioType::Bluetooth, true));
            if wifi_on {
                l.rows.retain(|r| !matches!(r.key, Some("vpn" | "net")));
            }
            if !l.step_event(e, now) {
                let text = row_text(e);
                if (wifi_on || bt_on) && l.domain != Domain::Air {
                    l.rows.retain(|r| r.key != key);
                    (l.head, l.head_row, l.head_key) = (connection_toast(e.clone()), text, key);
                } else if key.is_some() && key == l.head_key {
                    (l.head, l.head_row) = (connection_toast(e.clone()), text);
                } else if let Some(r) = l.rows.iter_mut().find(|r| key.is_some() && r.key == key) {
                    (r.text, r.at) = (text, now);
                } else if text != l.head_row && !l.rows.iter().any(|r| r.text == text) && l.rows.len() < MAX_ROWS {
                    l.rows.push(Row::line(text, now).keyed(key));
                }
            }
            if wifi_on {
                l.start_waiting(expect.vpn, now);
            }
            if bt_on && l.domain == Domain::Bt && expect.devices.len() >= 2 {
                l.start_devices(expect.devices, now);
            }
            l.at = now;
            l
        }
        prev => {
            let airplane = matches!(e, Event::Airplane(_));
            let fold = prev.as_ref().is_some_and(|l| l.head.icon != Some(render::ICON_AIRPLANE) && (airplane || (l.single && l.domain == domain)));
            let (old, before) = if fold { (prev, None) } else { (None, prev.map(Box::new)) };
            let mut l = match old {
                Some(old) if airplane => {
                    let mut l = ConnList::new(connection_toast(e.clone()), row_text(e), Vec::new(), now, Domain::Air);
                    l.take_in(old, matches!(e, Event::Airplane(false)));
                    l
                }
                Some(old) => {
                    let first = device_row(&old.head.title, old.head.icon.unwrap_or(render::ICON_BT), old.head.badge.clone(), old.at);
                    ConnList::new(connection_toast(e.clone()), row_text(e), vec![first], now, domain)
                }
                None => ConnList::new(connection_toast(e.clone()), row_text(e), Vec::new(), now, domain),
            };
            l.head_key = subject(e);
            l.before = before.filter(|b| b.domain != Domain::Air);
            if matches!(e, Event::Radio(RadioType::Wifi, true)) {
                l.start_waiting(expect.vpn, now);
            }
            if matches!(e, Event::Airplane(true)) && expect.vpn {
                l.rows.push(Row::line(row_text(&Event::Vpn(false)), now).keyed(Some("vpn")));
            }
            if matches!(e, Event::Radio(RadioType::Bluetooth, true)) && expect.devices.len() >= 2 {
                l.start_devices(expect.devices, now);
            }
            l
        }
    }
}

const VPN_LOST: Duration = Duration::from_secs(3);

fn vpn_expected(was: bool, lost: Option<Instant>, e: &Event, list: Option<&ConnList>, now: Instant) -> bool {
    match e {
        Event::Vpn(true) => true,
        Event::Radio(RadioType::Wifi, false) | Event::Airplane(true) | Event::Net(Net::Offline) => was || lost.is_some_and(|t| now.saturating_duration_since(t) < VPN_LOST),
        Event::Vpn(false) => list.is_some_and(|l| l.fresh(now) && matches!(l.head.icon, Some(render::ICON_AIRPLANE | render::ICON_WIFI_OFF))) && was,
        _ => was,
    }
}

fn list_toast(l: &ConnList) -> Toast {
    Toast { rows: l.rows_shown(), ..l.head.clone() }
}

fn connection_toast(e: Event) -> Toast {
    match e {
        Event::Radio(RadioType::Wifi, on) => status_toast("Wi-Fi", turned("Wi-Fi", on), "", None, if on { render::ICON_WIFI } else { render::ICON_WIFI_OFF }),
        Event::Radio(RadioType::Bluetooth, on) => status_toast("Bluetooth", turned("Bluetooth", on), "", None, render::ICON_BT),
        Event::Radio(RadioType::Mobile, on) => status_toast(tr("Mạng di động", "Mobile data"), format!("{} {}", tr("Mạng di động", "Mobile data"), on_off(on)), "", None, render::ICON_MOBILE),
        Event::Airplane(on) => status_toast(tr("Chế độ máy bay", "Airplane mode"), format!("{} {}", tr("Chế độ máy bay", "Airplane mode"), on_off(on)), "", None, render::ICON_AIRPLANE),
        Event::Vpn(up) => status_toast("VPN", if up { tr("VPN đã kết nối", "VPN connected") } else { tr("VPN đã tắt", "VPN off") }.to_string(), "", None, render::ICON_VPN),
        Event::Net(Net::Online { name, wifi }) => {
            let (source, icon) = if wifi { ("Wi-Fi", render::ICON_WIFI) } else { (tr("Mạng", "Network"), render::ICON_ETHERNET) };
            status_toast(source, fill(tr("Đã kết nối {0}", "Connected to {0}"), &[&name]), "", None, icon)
        }
        Event::Net(Net::Limited { name, .. }) => status_toast(tr("Mạng", "Network"), tr("Không có internet", "No internet").to_string(), &name, None, render::ICON_NO_INTERNET),
        Event::Net(Net::Offline) => status_toast(tr("Mạng", "Network"), tr("Mất kết nối mạng", "Disconnected").to_string(), "", None, render::ICON_NO_INTERNET),
        Event::Device { name, kind, up, battery } => {
            let state = if up { tr("Đã kết nối", "Connected") } else { tr("Đã ngắt kết nối", "Disconnected") };
            Toast { badge: battery.map(|p| format!("{p}%")), ..status_toast("Bluetooth", name, state, None, render::device_icon(kind)) }
        }
        Event::DeviceBattery { name, kind, percent } => {
            let state = if percent <= connectivity::LOW_BATTERY { tr("Pin yếu, nên sạc", "Low battery, charge soon") } else { tr("Pin", "Battery") };
            Toast { badge: Some(format!("{percent}%")), ..status_toast("Bluetooth", name, state, None, render::device_icon(kind)) }
        }
    }
}

fn power_toast(e: system::PowerEvent, b: system::Battery) -> Toast {
    use system::PowerEvent::*;
    let battery = |title: &str, body: &str, icon| Toast { badge: Some(format!("{}%", b.percent)), ..status_toast(tr("Pin", "Battery"), title.to_string(), body, None, icon) };
    match e {
        Plugged => battery(tr("Đang sạc", "Charging"), tr("Đã cắm sạc", "Charger connected"), render::ICON_PLUG),
        Unplugged => battery(tr("Đã rút sạc", "Unplugged"), tr("Đang dùng pin", "On battery"), render::ICON_UNPLUG),
        SaverOn => status_toast(tr("Tiết kiệm pin", "Battery saver"), format!("{} {}", tr("Tiết kiệm pin", "Battery saver"), on_off(true)), "", None, render::ICON_SAVER),
        SaverOff => status_toast(tr("Tiết kiệm pin", "Battery saver"), format!("{} {}", tr("Tiết kiệm pin", "Battery saver"), on_off(false)), "", None, render::ICON_SAVER),
        Low => battery(tr("Pin yếu", "Low battery"), tr("Nên cắm sạc", "Plug in soon"), render::ICON_BATTERY_LOW),
        Critical => battery(tr("Pin rất yếu", "Battery critical"), tr("Cắm sạc ngay", "Plug in now"), render::ICON_BATTERY_LOW),
        Full => battery(tr("Đã sạc đầy", "Fully charged"), tr("Có thể rút sạc", "You can unplug"), render::ICON_BATTERY),
    }
}

#[derive(Clone, PartialEq, Debug)]
enum WaitMode {
    Idle,
    Animate(Vec<HANDLE>, u32),
    Timed(u32),
}

fn wait_for(wants: impl Iterator<Item = Want>) -> WaitMode {
    let mut waitables = Vec::new();
    let timeout = wants
        .filter_map(|want| match want {
            Want::Nothing => None,
            Want::Frame(None) => Some(TIMED_FRAME_MS),
            Want::Frame(Some(h)) => {
                waitables.push(h);
                Some(FRAME_STALL_MS)
            }
            Want::After(ms) => Some(ms),
        })
        .min();
    waitables.truncate(MAX_WAITABLES);
    match timeout {
        None => WaitMode::Idle,
        Some(ms) if waitables.is_empty() => WaitMode::Timed(ms),
        Some(ms) => WaitMode::Animate(waitables, ms),
    }
}

fn precise_timer(ms: u32) -> Option<HANDLE> {
    thread_local! {
        static TIMER: Option<HANDLE> = unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) }.ok();
    }
    let timer = TIMER.with(|t| *t).filter(|_| (1..=PRECISE_WAIT_MS).contains(&ms))?;
    unsafe { SetWaitableTimer(timer, &(ms as i64 * -10_000), 0, None, None, false) }.ok().map(|_| timer)
}

fn message_wait(waitables: &[HANDLE], ms: u32) -> Option<Option<HANDLE>> {
    let timer = precise_timer(ms);
    let timed = timer.map(|t| [waitables, &[t]].concat());
    let handles = timed.as_deref().unwrap_or(waitables);
    let limit = if timer.is_some() { ms + PRECISE_WAIT_MS } else { ms };
    let r = unsafe { MsgWaitForMultipleObjectsEx(Some(handles).filter(|h| !h.is_empty()), limit, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    let signaled = handles.get(r.0.wrapping_sub(WAIT_OBJECT_0.0) as usize).copied();
    (r == WAIT_TIMEOUT || signaled.is_some()).then(|| signaled.filter(|h| Some(*h) != timer))
}

struct MotionProbe {
    active: bool,
    mode: Mode,
    period_ms: f32,
    gaps_ms: Vec<f32>,
    drops: u32,
}

impl Default for MotionProbe {
    fn default() -> Self {
        Self { active: false, mode: Mode::Collapsed, period_ms: 16.67, gaps_ms: Vec::new(), drops: 0 }
    }
}

impl MotionProbe {
    fn reset(&mut self) {
        self.active = false;
        self.gaps_ms.clear();
        self.drops = 0;
    }

    /// Accumulate frame intervals in memory and emit one summary line when motion settles.
    fn sample(&mut self, moving: bool, gap_s: f32, period_s: Option<f32>, mode: Mode) -> Option<String> {
        if moving {
            if !self.active {
                self.active = true;
                self.mode = mode;
                self.period_ms = period_s.map_or(16.67, |p| p * 1000.0);
                self.gaps_ms.clear();
                self.drops = 0;
                return None;
            }
            self.mode = mode;
            let ms = gap_s * 1000.0;
            self.gaps_ms.push(ms);
            if ms > self.period_ms * 1.5 {
                self.drops += 1;
            }
            return None;
        }
        if !self.active {
            return None;
        }
        let n = self.gaps_ms.len();
        let mode = self.mode;
        let period_ms = self.period_ms;
        let drops = self.drops;
        let out = if n >= 3 {
            self.gaps_ms.sort_by(|a, b| a.total_cmp(b));
            let sum: f32 = self.gaps_ms.iter().sum();
            let avg = sum / n as f32;
            let p95 = self.gaps_ms[((n - 1) * 95) / 100];
            let max = self.gaps_ms[n - 1];
            let hz = (1000.0 / period_ms).round();
            let fps = if avg > 0.0 { 1000.0 / avg } else { 0.0 };
            Some(format!("motion {:?} ({:.0}Hz): {}f, {:.1}fps, avg {:.1}ms, p95 {:.1}ms, max {:.1}ms, drops {}", mode, hz, n, fps, avg, p95, max, drops))
        } else {
            None
        };
        self.reset();
        out
    }
}

fn refresh_period_s() -> Option<f32> {
    let mut info = DWM_TIMING_INFO { cbSize: size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.ok()?;
    let (num, den) = (info.rateRefresh.uiNumerator, info.rateRefresh.uiDenominator);
    if num == 0 || den == 0 {
        return None;
    }
    let p = den as f32 / num as f32;
    (1.0 / 1000.0..=1.0 / 24.0).contains(&p).then_some(p)
}

fn first_gap(period: Option<f32>) -> f32 {
    period.unwrap_or(1.0 / 60.0).min(0.05)
}

fn pace_dt(gap: f32, period: Option<f32>) -> f32 {
    if let Some(p) = period {
        let frames = (gap / p).round().max(1.0);
        if (gap - frames * p).abs() <= p * 0.35 {
            return (frames * p).min(0.05);
        }
    }
    gap.min(0.05)
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    let handled = APP.with(|a| match a.try_borrow_mut() {
        Ok(mut g) => g.as_mut().and_then(|app| app.handle(msg, wp, lp)),
        Err(_) => {
            RELAYOUT_DUE.fetch_or(matches!(msg, WM_DISPLAYCHANGE | WM_RELAYOUT), Ordering::Relaxed);
            None
        }
    });
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

extern "system" fn notch_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = APP.with(|a| match a.try_borrow_mut() {
        Ok(mut g) => g.as_mut().and_then(|app| app.handle_notch(hwnd, msg, wp, lp)),
        Err(_) => {
            RELAYOUT_DUE.fetch_or(msg == WM_DPICHANGED, Ordering::Relaxed);
            None
        }
    });
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

extern "system" fn alert_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().and_then(|app| app.handle_alert(msg, wp, lp))));
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

extern "system" fn settings_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().and_then(|app| app.handle_settings(msg, wp, lp))));
    handled.unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wp, lp) })
}

fn main() -> windows::core::Result<()> {
    watchdog();
    std::panic::set_hook(Box::new(|info| system::log(&format!("panic: {info}"))));
    let result = run();
    match &result {
        Ok(()) => system::log("exit"),
        Err(e) => system::log(&format!("failed: {e} ({:?})", e.code())),
    }
    result
}

fn run() -> windows::core::Result<()> {
    unsafe {
        let _mutex = CreateMutexW(None, false, w!("Local\\PuwNotch.SingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            system::log("already running, leaving");
            return Ok(());
        }
        system::log_open();
        let cwd = std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default();
        system::log(&format!("start v{} pid {} cwd {cwd}", env!("CARGO_PKG_VERSION"), std::process::id()));
        system::refresh_autostart();
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let eco = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED, StateMask: 0 };
        let _ = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, &eco as *const _ as *const std::ffi::c_void, size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: app_icon(false),
            hIconSm: app_icon(true),
            lpszClassName: HOST_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        RegisterClassExW(&WNDCLASSEXW { lpfnWndProc: Some(notch_wndproc), lpszClassName: notch_win::CLASS, ..wc });
        RegisterClassExW(&WNDCLASSEXW { lpfnWndProc: Some(alert_wndproc), lpszClassName: task_alert::CLASS, ..wc });
        RegisterClassExW(&WNDCLASSEXW { lpfnWndProc: Some(settings_wndproc), lpszClassName: settings_win::CLASS, ..wc });
        let host = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, HOST_CLASS, w!("PUW Notch"), WS_POPUP, 0, 0, 1, 1, None, None, Some(instance), None)?;

        let settings = system::load_settings();
        render::set_pages_on(settings.pages);
        i18n::set_lang(settings.lang);
        let (time, date) = system::clock();
        let mut app = App {
            host,
            windows: Vec::new(),
            look: Look::of(&settings),
            minimal: settings.minimal,
            hud_size: settings.hud_size,
            nav_always: settings.nav_always,
            nav_labels: settings.nav_labels,
            stay_over: settings.stay_over.clone(),
            open_apps: settings.open_apps,
            share_localsend: settings.share_localsend,
            share_wireferry: settings.share_wireferry,
            listed_apps: Vec::new(),
            live: false,
            work: OpenWork::default(),
            monitor_choice: settings.monitor.clone(),
            monitors: Vec::new(),
            monitors_missing: 0,
            monitor_fallback: false,
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            time,
            date,
            battery: system::battery(),
            notifications: notify::Watcher::start(host, settings.notes_cleared),
            banner: None,
            banner_at: Instant::now(),
            banner_paused: false,
            usb_last: None,
            last_brightness: None,
            audio: audio::Mixer::start(host),
            prober: screen::Prober::start(host),
            display_lit: true,
            mic_muted: None,
            ticks: 0,
            check_ms: CHECK_MS,
            music: music::Music::start(host),
            usage: usage::Monitor::start(host),
            approve: {
                let server = approve::Server::start(host);
                server.set_enabled(settings.approve);
                if let Some(env) = hooks::Env::real() {
                    hooks::sync_scripts(&env);
                }
                antigravity::watch(server.queue(), server.cancelled(), server.enabled(), host);
                server
            },
            approval: None,
            hook_error: None,
            usage_watch: usage::Watch::default(),
            usage_alerts: Vec::new(),
            conn_queue: Vec::new(),
            conn_busy: false,
            conn_list: None,
            vpn_was_up: false,
            vpn_lost: None,
            track: None,
            robot_on: settings.robot,
            paused_since: None,
            started: Instant::now(),
            last_slow_tick: None,
            todo: todo::Todo::load(system::now_stamp()),
            tasks: task::Tasks::load(system::now_stamp()),
            task_alert: None,
            settings_win: None,
            task_pending: Vec::new(),
            task_minute: 0,
            today: system::today(),
            draft: String::new(),
            editing_hwnd: None,
            edit_item: None,
            caret: false,
            notes: Vec::new(),
            health: health::Health::load(system::today()),
            activity: activity::Watch::new(settings.activity),
            reminder: None,
            task_bubble: None,
            task_target: None,
            focus: Focus::default(),
            prev_foreground: HWND::default(),
            high_surrogate: None,
            weather: weather::Weather::start(host, settings.place.clone()),
            wx: weather::State { place: settings.place.clone(), ..weather::State::default() },
            city_draft: String::new(),
            awaiting_city: false,
            unit: settings.unit.unwrap_or_else(weather::Unit::automatic),
            unit_chosen: settings.unit.is_some(),
            sun_view: settings.sun_view,
            localsend: localsend::LocalSend::new(host),
            picker_from: None,
        };
        app.localsend.set_protocols(settings.share_localsend, settings.share_wireferry);
        for setting in [&status::VIDEO_BRIGHTNESS, &status::DISPLAY_STATE] {
            let _ = RegisterPowerSettingNotification(HANDLE(host.0), setting, DEVICE_NOTIFY_WINDOW_HANDLE);
        }
        status::take_volume_keys(settings.volume_keys);
        status::watch_lock_keys(host);
        connectivity::watch(host);
        usb::register(host);
        app.reconcile_monitors(false);
        if app.windows.is_empty() {
            return Err(E_FAIL.into());
        }
        app.tray(NIM_ADD);
        APP.with(|a| *a.borrow_mut() = Some(app));

        screen::watch(host);
        SetTimer(Some(host), T_CHECK, CHECK_MS, None);

        let mut msg = MSG::default();
        'main: loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'main;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            APP.with(|a| if let Some(app) = a.borrow_mut().as_mut() { app.flush_dirty(); });
            let mode = APP.with(|a| a.borrow().as_ref().map_or(WaitMode::Idle, App::wait_mode));
            let ready = match mode {
                WaitMode::Idle => message_wait(&[], INFINITE),
                WaitMode::Timed(ms) => message_wait(&[], ms),
                WaitMode::Animate(waitables, ms) => message_wait(&waitables, ms),
            };
            if let Some(signaled) = ready {
                APP.with(|a| if let Some(app) = a.borrow_mut().as_mut() { app.on_wait_ready(signaled); });
            }
        }
        let app = APP.with(|a| a.borrow_mut().take());
        if let Some(app) = app {
            app.tray(NIM_DELETE);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn memory_is_trimmed_once_still_and_again_only_after_a_long_while() {
        assert!(!super::trim_due(3, super::PAGE_TRIM_TICKS), "a page still for 1.5 s keeps its memory");
        assert!(super::trim_due(super::PAGE_TRIM_TICKS, super::PAGE_TRIM_TICKS), "a page still for 2 s is trimmed");
        assert!(!super::trim_due(super::PAGE_TRIM_TICKS + 1, super::PAGE_TRIM_TICKS), "only once");
        assert!(super::trim_due(super::RETRIM_TICKS, super::PAGE_TRIM_TICKS), "and again after a minute");
        assert!(!super::trim_due(super::TRIM_TICKS + 1, super::TRIM_TICKS), "only once after coming to rest");
        assert!(super::trim_due(super::TRIM_TICKS, super::TRIM_TICKS), "a notch at rest for 5 s is trimmed");
        assert!((0..super::TRIM_TICKS).all(|still| !super::trim_due(still, super::TRIM_TICKS)), "opened again sooner, it keeps its memory");
    }

    #[test]
    fn liquid_poll_is_fast_during_burst_and_slow_when_idle() {
        let now = std::time::Instant::now();
        assert_eq!(super::liquid_poll_ms(now, now + std::time::Duration::from_millis(200)), super::LIQUID_FAST_MS);
        assert_eq!(super::liquid_poll_ms(now, now), super::LIQUID_IDLE_MS);
        assert_eq!(super::liquid_poll_ms(now + std::time::Duration::from_millis(1), now), super::LIQUID_IDLE_MS);
    }

    #[test]
    fn pace_dt_snaps_jitter_to_refresh_multiples() {
        let p = 1.0 / 60.0;
        assert!((super::pace_dt(0.015, Some(p)) - p).abs() < 1e-6);
        assert!((super::pace_dt(0.019, Some(p)) - p).abs() < 1e-6);
        assert!((super::pace_dt(0.034, Some(p)) - 2.0 * p).abs() < 1e-6);
        assert!((super::pace_dt(0.004, Some(p)) - 0.004).abs() < 1e-6);
    }

    #[test]
    fn the_first_frame_of_a_motion_moves_by_one_whole_refresh() {
        for hz in [60.0, 240.0, 480.0] {
            let p = Some(1.0 / hz);
            assert_eq!(super::pace_dt(super::first_gap(p), p), 1.0 / hz);
        }
        assert_eq!(super::first_gap(None), 1.0 / 60.0);
    }

    #[test]
    fn motion_probe_summarizes_frames_and_resets() {
        let mut probe = super::MotionProbe::default();
        let p = Some(1.0 / 60.0);
        // First moving frame after kick() is ignored as frame 0.
        assert!(probe.sample(true, 0.250, p, super::Mode::Expanded).is_none());
        assert!(probe.sample(true, 0.0166, p, super::Mode::Expanded).is_none());
        assert!(probe.sample(true, 0.0167, p, super::Mode::Expanded).is_none());
        assert!(probe.sample(true, 0.0333, p, super::Mode::Expanded).is_none());
        let line = probe.sample(false, 0.0166, p, super::Mode::Expanded).expect("summary expected");
        assert!(line.contains("Expanded (60Hz): 3f"), "got: {line}");
        assert!(line.contains("drops 1"), "got: {line}");
        assert!(probe.sample(false, 0.0166, p, super::Mode::Expanded).is_none());
    }
    #[test]
    fn a_build_ends_with_a_check_or_a_cross_and_others_running_are_counted() {
        let mut a = activity::LiveActivity { kind: activity::ActivityKind::Build, title: "Cargo".into(), detail: "1m 15s".into(), progress: None, result: Some(true), file: None, more: 0, target: None };
        assert_eq!(activity_toast(&a).icon, Some(render::ICON_DONE));
        a.result = Some(false);
        let failed = activity_toast(&a);
        assert_eq!((failed.icon, failed.title.as_str()), (Some(render::ICON_FAILED), format!("Cargo {}", tr("thất bại", "failed")).as_str()));
        a.result = None;
        assert_eq!(activity_toast(&a).icon, Some(render::ICON_BUILD), "exit code unknown: only 'ended'");
        (a.result, a.more) = (None, 2);
        assert!(!activity_toast(&a).title.contains('+'), "an ending counts nothing");
    }

    #[test]
    fn network_events_that_come_together_are_one_banner_with_lines() {
        let t0 = Instant::now();
        let later = |ms: u64| t0 + Duration::from_millis(ms);
        let texts = |l: &ConnList| l.rows.iter().map(|r| r.text.clone()).collect::<Vec<String>>();
        let wifi_off = Event::Radio(RadioType::Wifi, false);
        let l = conn_list_add(None, &wifi_off, t0, Expect::default());
        assert_eq!((l.head.icon, l.rows.len()), (Some(render::ICON_WIFI_OFF), 0), "alone it is the banner it always was");
        let l = conn_list_add(Some(l), &Event::Vpn(false), later(600), Expect::default());
        assert_eq!((l.head.title.as_str(), texts(&l)), (turned("Wi-Fi", false).as_str(), vec![tr("VPN tắt", "VPN off").to_string()]));
        let mut l = conn_list_add(None, &Event::Airplane(true), t0, Expect::default());
        for (ms, e) in [(100, wifi_off.clone()), (200, Event::Radio(RadioType::Bluetooth, false)), (300, Event::Vpn(false)), (400, wifi_off.clone())] {
            l = conn_list_add(Some(l), &e, later(ms), Expect::default());
        }
        assert_eq!(l.head.icon, Some(render::ICON_AIRPLANE));
        assert_eq!(texts(&l), [tr("Wi-Fi tắt", "Wi-Fi off"), tr("Bluetooth tắt", "Bluetooth off"), tr("VPN tắt", "VPN off")]);
        let l = conn_list_add(Some(conn_list_add(None, &wifi_off, t0, Expect::default())), &Event::Airplane(true), later(300), Expect::default());
        assert_eq!((l.head.icon, texts(&l)), (Some(render::ICON_AIRPLANE), vec![tr("Wi-Fi tắt", "Wi-Fi off").to_string()]));
        let l = conn_list_add(Some(l), &Event::Vpn(true), later(300 + ALERT_MS as u64 + 1), Expect::default());
        assert_eq!((l.head.title.as_str(), l.rows.len()), (tr("VPN đã kết nối", "VPN connected"), 0));
    }

    #[test]
    fn a_banner_that_waits_lists_its_steps_and_ticks_them_off() {
        use RowState::*;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let online = Event::Net(Net::Online { name: "JihoonKim".into(), wifi: true });
        let shown = |l: &ConnList| l.rows_shown().into_iter().map(|r| (r.text, r.state)).collect::<Vec<_>>();
        let (net, connected) = (tr("Kết nối mạng", "Network connection").to_string(), "Đã kết nối JihoonKim".to_string());
        let (wifi_on, bt_on, vpn_on) = (tr("Wi-Fi bật", "Wi-Fi on").to_string(), tr("Bluetooth bật", "Bluetooth on").to_string(), tr("VPN kết nối", "VPN connected").to_string());
        let mut l = conn_list_add(None, &Event::Airplane(false), t0, Expect { vpn: true, ..Expect::default() });
        assert!(shown(&l).is_empty() && !l.pending(), "airplane off settles alone first: no network or VPN step yet");
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Wifi, true), at(100), Expect { vpn: true, ..Expect::default() });
        assert_eq!(shown(&l), [(wifi_on.clone(), Done), (net.clone(), Wait), ("VPN".to_string(), Todo)], "the network and VPN steps come with Wi-Fi");
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Bluetooth, true), at(120), Expect { vpn: true, ..Expect::default() });
        assert_eq!(shown(&l), [(wifi_on.clone(), Done), (bt_on.clone(), Done), (net.clone(), Wait), ("VPN".to_string(), Todo)]);
        assert!(l.pending() && l.fresh(at(14_000)) && l.life_ms(at(14_000)) > 1_000);
        l = conn_list_add(Some(l), &online, at(7000), Expect { vpn: true, ..Expect::default() });
        assert_eq!(shown(&l), [(wifi_on.clone(), Done), (bt_on.clone(), Done), (connected.clone(), Done), ("VPN".to_string(), Wait)]);
        l = conn_list_add(Some(l), &Event::Vpn(true), at(9000), Expect { vpn: true, ..Expect::default() });
        assert_eq!(l.head.icon, Some(render::ICON_AIRPLANE), "one banner, not a second one");
        assert!(shown(&l).iter().all(|(_, s)| *s == Done) && shown(&l).last().map(|r| r.0.clone()) == Some(vpn_on.clone()));
        assert!(!l.pending() && l.life_ms(at(9000)) == ALERT_MS);
        assert!(l.fresh(at(9000 + ALERT_MS as u64 - 1)) && !l.fresh(at(9000 + ALERT_MS as u64 + 1)));
        let mut l = conn_list_add(None, &Event::Airplane(false), t0, Expect::default());
        assert!(shown(&l).is_empty());
        l = conn_list_add(Some(l), &online, at(3000), Expect::default());
        assert!(!l.pending());
        assert!(conn_list_add(None, &Event::Radio(RadioType::Wifi, true), t0, Expect::default()).vpn.is_none());
        l = conn_list_add(Some(l), &Event::Vpn(true), at(3500), Expect::default());
        assert_eq!(shown(&l), [(connected.clone(), Done), (vpn_on.clone(), Done)]);
    }

    #[test]
    fn a_step_that_does_not_come_fails_at_the_deadline_and_then_the_banner_ends() {
        use RowState::*;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let shown = |l: &ConnList| l.rows_shown().into_iter().map(|r| (r.text, r.state)).collect::<Vec<_>>();
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Wifi, true), t0, Expect { vpn: true, ..Expect::default() });
        assert!(!l.expire(at(WAIT_MAX_MS as u64 - 1)));
        assert!(l.expire(at(WAIT_MAX_MS as u64)));
        assert_eq!(shown(&l), [(tr("Không kết nối được", "Could not connect").to_string(), Failed)], "the VPN cannot come without it");
        assert!(!l.pending() && l.fresh(at(WAIT_MAX_MS as u64 + ALERT_MS as u64 - 1)) && !l.fresh(at(WAIT_MAX_MS as u64 + ALERT_MS as u64 + 1)));
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Wifi, true), t0, Expect { vpn: true, ..Expect::default() });
        l = conn_list_add(Some(l), &Event::Net(Net::Limited { name: "Cafe".into(), wifi: true }), at(9000), Expect { vpn: true, ..Expect::default() });
        assert_eq!(shown(&l), [(tr("Không có internet", "No internet").to_string(), Failed)]);
        l = conn_list_add(Some(l), &Event::Net(Net::Online { name: "Cafe".into(), wifi: true }), at(12_000), Expect { vpn: true, ..Expect::default() });
        assert_eq!(shown(&l), [("Đã kết nối Cafe".to_string(), Done)]);
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Wifi, true), t0, Expect { vpn: true, ..Expect::default() });
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Wifi, false), at(500), Expect { vpn: true, ..Expect::default() });
        assert!(!l.pending());
    }

    #[test]
    fn devices_that_were_connected_are_listed_and_ticked_off_as_they_connect() {
        use connectivity::DeviceKind::{Gamepad, Headphones, Mouse};
        use RowState::*;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let known = vec![("WH-1000XM5".to_string(), Headphones), ("MX Master 3".to_string(), Mouse), ("Tay cầm".to_string(), Gamepad)];
        let expect = Expect { devices: &known, ..Expect::default() };
        let dev = |name: &str, kind, battery| Event::Device { name: name.into(), kind, up: true, battery };
        let shown = |l: &ConnList| l.rows_shown().into_iter().map(|r| (r.text, r.state, r.value)).collect::<Vec<_>>();
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, expect);
        assert!(l.pending() && l.rows_shown().iter().all(|r| r.state == Wait && r.icon.is_some()));
        l = conn_list_add(Some(l), &dev("MX Master 3", Mouse, Some(64)), at(1500), expect);
        l = conn_list_add(Some(l), &dev("WH-1000XM5", Headphones, None), at(2000), expect);
        assert!(device_battery(&mut l, "WH-1000XM5", 80, at(2600)));
        assert_eq!(shown(&l), [("WH-1000XM5".into(), Done, Some("80%".into())), ("MX Master 3".into(), Done, Some("64%".into())), ("Tay cầm".into(), Wait, None)]);
        assert!(l.pending() && l.fresh(at(14_000)), "it stays while one is waited for");
        l = conn_list_add(Some(l), &dev("Tay cầm", Gamepad, Some(18)), at(4000), expect);
        assert!(!l.pending() && l.life_ms(at(4000)) == ALERT_MS, "all connected: the usual time, no more");
        assert!(l.rows_shown().last().is_some_and(|r| r.low));
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, expect);
        l = conn_list_add(Some(l), &dev("WH-1000XM5", Headphones, Some(80)), at(1000), expect);
        assert!(l.expire(at(WAIT_MAX_MS as u64)));
        assert_eq!(l.rows_shown().len(), 1);
        assert!(!l.pending());
        let l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, Expect::default());
        assert!(!l.pending() && l.rows_shown().is_empty());
        let many: Vec<_> = (0..8).map(|i| (format!("Thiết bị {i}"), Mouse)).collect();
        let l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, Expect { devices: &many, ..Expect::default() });
        assert_eq!(l.rows_shown().len(), MAX_WAIT_DEVICES);
    }

    #[test]
    fn airplane_off_tells_bluetooth_on_and_leaves_the_devices_out() {
        use connectivity::DeviceKind::{Headphones, Mouse};
        use RowState::*;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let known = vec![("WH-1000XM5".to_string(), Headphones), ("MX Master 3".to_string(), Mouse)];
        let air = Expect { vpn: true, devices: &known };
        let states = |l: &ConnList| l.rows_shown().into_iter().map(|r| (r.text, r.state)).collect::<Vec<_>>();
        let (wifi_on, bt_on, net) = (tr("Wi-Fi bật", "Wi-Fi on").to_string(), tr("Bluetooth bật", "Bluetooth on").to_string(), tr("Kết nối mạng", "Network connection").to_string());
        let mut l = conn_list_add(None, &Event::Airplane(false), t0, air);
        assert!(states(&l).is_empty(), "airplane off alone first: no line waits for the radios or the remembered devices");
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Wifi, true), at(100), air);
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Bluetooth, true), at(120), air);
        assert_eq!(states(&l), [(wifi_on, Done), (bt_on, Done), (net, Wait), ("VPN".to_string(), Todo)]);
        assert!(l.hushes_devices(at(500)), "devices that come back while it shows are not told");
        l = conn_list_add(Some(l), &Event::Net(Net::Online { name: "W".into(), wifi: true }), at(2000), air);
        l = conn_list_add(Some(l), &Event::Vpn(true), at(2500), air);
        assert!(!l.pending() && l.hushes_devices(at(2500 + ALERT_MS as u64 - 1)));
        assert!(!l.hushes_devices(at(2500 + ALERT_MS as u64)), "once it is gone a device has its own banner again");
        let bt = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, Expect::default());
        assert!(!bt.hushes_devices(t0), "only the airplane banner keeps the devices out");
    }

    #[test]
    fn many_devices_back_after_airplane_mode_are_left_out_while_it_shows_then_one_list() {
        use connectivity::DeviceKind::{Headphones, Keyboard, Mouse};
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let air = Expect { vpn: true, devices: &[] };
        let dev = |n: &str, k| Event::Device { name: n.into(), kind: k, up: true, battery: Some(70) };
        let names = [("Tai nghe", Headphones), ("Chuột", Mouse), ("Bàn phím", Keyboard), ("Loa", Headphones), ("Bút", Mouse), ("Tay cầm", Mouse)];
        let mut l = conn_list_add(None, &Event::Airplane(false), t0, air);
        for (ms, e) in [(1000, Event::Radio(RadioType::Wifi, true)), (1300, Event::Radio(RadioType::Bluetooth, true))] {
            l = conn_list_add(Some(l), &e, at(ms), air);
        }
        let rows_before = l.rows_shown().len();
        for i in 0..3 {
            assert!(l.hushes_devices(at(2000 + 1000 * i)), "a device that comes back while the airplane banner shows is left out");
        }
        assert_eq!(l.rows_shown().len(), rows_before, "the airplane list does not grow with the devices");
        for (ms, e) in [(6000, Event::Net(Net::Online { name: "W".into(), wifi: true })), (6300, Event::Vpn(true))] {
            l = conn_list_add(Some(l), &e, at(ms), air);
        }
        assert!(!l.pending());
        let end = at(6300 + ALERT_MS as u64);
        assert!(!l.hushes_devices(end), "once the airplane banner is over the devices are told again");
        let mut next: Option<ConnList> = None;
        for (i, (name, kind)) in names.iter().enumerate() {
            next = Some(conn_list_add(next.take(), &dev(name, *kind), end + Duration::from_millis(1000 * i as u64), Expect::default()));
        }
        let list = next.unwrap();
        assert_eq!((list.domain, list.devices_head, list.devices), (Domain::Bt, true, names.len()), "six devices in a row are one list that counts them");
        assert!(list.rows_shown().len() <= MAX_ROWS);
        assert_eq!(list.head.title, devices_title(names.len()));
    }

    #[test]
    fn airplane_off_is_one_list_whatever_order_the_events_come_in() {
        use connectivity::DeviceKind::{Gamepad, Headphones, Keyboard, Mouse};
        let t0 = Instant::now();
        let known = vec![("Tai nghe".to_string(), Headphones), ("Chuột".to_string(), Mouse), ("Bàn phím".to_string(), Keyboard), ("Tay cầm".to_string(), Gamepad)];
        let expect = Expect { vpn: true, devices: &known };
        let dev = |n: &str, k| Event::Device { name: n.into(), kind: k, up: true, battery: Some(70) };
        let online = Event::Net(Net::Online { name: "W".into(), wifi: true });
        let wifi = || Event::Radio(RadioType::Wifi, true);
        let bt = || Event::Radio(RadioType::Bluetooth, true);
        let orders: Vec<Vec<Event>> = vec![
            vec![Event::Airplane(false), wifi(), bt(), dev("Tai nghe", Headphones), dev("Chuột", Mouse), dev("Bàn phím", Keyboard), dev("Tay cầm", Gamepad), online.clone(), Event::Vpn(true)],
            vec![dev("Tai nghe", Headphones), dev("Chuột", Mouse), bt(), wifi(), Event::Airplane(false), dev("Bàn phím", Keyboard), dev("Tay cầm", Gamepad), online.clone(), Event::Vpn(true)],
            vec![bt(), dev("Tai nghe", Headphones), Event::Airplane(false), dev("Chuột", Mouse), dev("Bàn phím", Keyboard), dev("Tay cầm", Gamepad), wifi(), online.clone(), Event::Vpn(true)],
            vec![dev("Tai nghe", Headphones), dev("Chuột", Mouse), Event::Airplane(false), wifi(), bt(), dev("Bàn phím", Keyboard), dev("Tay cầm", Gamepad), online.clone(), Event::Vpn(true)],
            vec![wifi(), dev("Tai nghe", Headphones), dev("Chuột", Mouse), Event::Airplane(false), bt(), dev("Bàn phím", Keyboard), dev("Tay cầm", Gamepad), online, Event::Vpn(true)],
        ];
        for (n, events) in orders.iter().enumerate() {
            let mut l: Option<ConnList> = None;
            for (i, e) in events.iter().enumerate() {
                let now = t0 + Duration::from_millis(100 * i as u64);
                if matches!(e, Event::Device { .. }) && l.as_ref().is_some_and(|l| l.hushes_devices(now)) {
                    continue;
                }
                l = Some(conn_list_add(l.take(), e, now, expect));
            }
            let l = l.unwrap();
            let rows = l.rows_shown();
            assert_eq!(l.head.icon, Some(render::ICON_AIRPLANE), "order {n}");
            let texts: Vec<String> = rows.iter().map(|r| r.text.clone()).collect();
            let expected = [
                tr("Wi-Fi bật", "Wi-Fi on").to_string(),
                tr("Bluetooth bật", "Bluetooth on").to_string(),
                "Đã kết nối W".to_string(),
                tr("VPN kết nối", "VPN connected").to_string(),
            ];
            assert_eq!(texts, expected, "order {n}");
            assert!(rows.iter().all(|r| r.state == RowState::Done && r.icon.is_none()) && !l.pending(), "order {n}: {rows:?}");
        }
    }

    #[test]
    fn wifi_bluetooth_and_airplane_each_have_their_own_banner_and_airplane_takes_the_others() {
        use connectivity::DeviceKind::Mouse;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let none = Expect::default();
        let dev = Event::Device { name: "Chuột".into(), kind: Mouse, up: true, battery: Some(64) };
        let wifi = conn_list_add(None, &Event::Radio(RadioType::Wifi, false), t0, none);
        let wifi = conn_list_add(Some(wifi), &Event::Vpn(false), at(100), none);
        assert_eq!((wifi.domain, wifi.rows.len()), (Domain::Net, 1));
        let bt = conn_list_add(Some(wifi), &Event::Radio(RadioType::Bluetooth, true), at(200), none);
        assert_eq!((bt.domain, bt.head.icon, bt.rows_shown().len()), (Domain::Bt, Some(render::ICON_BT), 0));
        let wifi_on = conn_list_add(Some(bt), &Event::Radio(RadioType::Wifi, true), at(300), none);
        assert_eq!(wifi_on.domain, Domain::Net);
        let one = conn_list_add(None, &dev, t0, none);
        assert!(one.single && one.head.badge.as_deref() == Some("64%"));
        let next = conn_list_add(Some(one), &Event::Net(Net::Online { name: "W".into(), wifi: true }), at(100), none);
        assert_eq!((next.domain, next.rows.len(), next.single), (Domain::Net, 0, false));
        let mut air = conn_list_add(None, &Event::Airplane(true), t0, none);
        for e in [Event::Radio(RadioType::Wifi, false), Event::Radio(RadioType::Bluetooth, false), Event::Vpn(false)] {
            air = conn_list_add(Some(air), &e, at(100), none);
        }
        assert_eq!((air.domain, air.rows_shown().len()), (Domain::Air, 3));
    }

    #[test]
    fn one_bluetooth_device_is_the_banner_with_the_battery_large_two_or_more_a_list() {
        use connectivity::DeviceKind::{Headphones, Mouse};
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let one = vec![("UGREEN".to_string(), Headphones)];
        let two = vec![("UGREEN".to_string(), Headphones), ("Chuột".to_string(), Mouse)];
        let dev = |n: &str, k, b| Event::Device { name: n.into(), kind: k, up: true, battery: b };
        let e1 = Expect { devices: &one, ..Expect::default() };
        let l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, e1);
        assert!(!l.pending() && l.rows_shown().is_empty());
        let l = conn_list_add(Some(l), &dev("UGREEN", Headphones, Some(80)), at(1000), e1);
        assert!(l.single && l.head.title == "UGREEN" && l.head.badge.as_deref() == Some("80%") && l.rows_shown().is_empty());
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, e1);
        l = conn_list_add(Some(l), &dev("UGREEN", Headphones, None), at(1000), e1);
        assert!(device_battery(&mut l, "UGREEN", 80, at(1500)) && l.head.badge.as_deref() == Some("80%"));
        let e2 = Expect { devices: &two, ..Expect::default() };
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, e2);
        assert!(l.pending() && l.rows_shown().len() == 2);
        l = conn_list_add(Some(l), &dev("UGREEN", Headphones, Some(80)), at(1000), e2);
        assert!(!l.single && l.rows_shown().iter().filter(|r| r.state == RowState::Done).count() == 1);
    }

    #[test]
    fn switched_off_and_on_again_quickly_is_just_on() {
        use RowState::*;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let vpn = Expect { vpn: true, ..Expect::default() };
        let shown = |l: &ConnList| l.rows_shown().into_iter().map(|r| (r.text, r.state)).collect::<Vec<_>>();
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, false), t0, Expect::default());
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Bluetooth, true), at(300), Expect::default());
        assert_eq!(l.head.title, turned("Bluetooth", true));
        assert!(l.rows_shown().is_empty());
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Wifi, false), t0, vpn);
        l = conn_list_add(Some(l), &Event::Vpn(false), at(100), vpn);
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Wifi, true), at(400), vpn);
        assert_eq!(l.head.title, turned("Wi-Fi", true));
        assert_eq!(shown(&l), [(tr("Kết nối mạng", "Network connection").to_string(), Wait), ("VPN".to_string(), Todo)]);
        l = conn_list_add(Some(l), &Event::Net(Net::Online { name: "W".into(), wifi: true }), at(2000), vpn);
        l = conn_list_add(Some(l), &Event::Vpn(true), at(3000), vpn);
        assert!(!l.pending() && shown(&l).iter().all(|(_, s)| *s == Done));
        let mut l = conn_list_add(None, &Event::Net(Net::Offline), t0, vpn);
        for (ms, e) in [(100, Event::Vpn(false)), (200, Event::Radio(RadioType::Wifi, false)), (300, Event::Radio(RadioType::Wifi, true))] {
            l = conn_list_add(Some(l), &e, at(ms), vpn);
        }
        assert_eq!(l.head.title, turned("Wi-Fi", true));
        assert_eq!(shown(&l), [(tr("Kết nối mạng", "Network connection").to_string(), Wait), ("VPN".to_string(), Todo)]);
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Wifi, true), t0, vpn);
        l = conn_list_add(Some(l), &Event::Net(Net::Online { name: "W".into(), wifi: true }), at(1000), vpn);
        l = conn_list_add(Some(l), &Event::Radio(RadioType::Wifi, false), at(2000), vpn);
        assert_eq!(l.head.title, turned("Wi-Fi", false));
        assert!(l.rows_shown().is_empty());
    }

    #[test]
    fn a_radio_switched_after_airplane_mode_is_done_has_its_own_banner() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let vpn = Expect { vpn: true, ..Expect::default() };
        let mut l = conn_list_add(None, &Event::Airplane(false), t0, vpn);
        for (ms, e) in [(100, Event::Radio(RadioType::Wifi, true)), (200, Event::Radio(RadioType::Bluetooth, true)), (1000, Event::Net(Net::Online { name: "W".into(), wifi: true })), (1500, Event::Vpn(true))] {
            l = conn_list_add(Some(l), &e, at(ms), vpn);
        }
        assert!(!l.pending() && l.domain == Domain::Air);
        let w = conn_list_add(Some(l), &Event::Radio(RadioType::Wifi, false), at(2000), vpn);
        assert_eq!((w.domain, w.head.title.clone()), (Domain::Net, turned("Wi-Fi", false)));
        let b = conn_list_add(Some(w), &Event::Radio(RadioType::Bluetooth, false), at(2200), vpn);
        assert_eq!(b.domain, Domain::Bt);
        let l = conn_list_add(None, &Event::Airplane(false), t0, vpn);
        let l = conn_list_add(Some(l), &Event::Radio(RadioType::Wifi, true), at(100), vpn);
        assert_eq!(l.domain, Domain::Air);
    }

    #[test]
    fn offline_and_vpn_off_told_late_while_wifi_comes_on_leave_no_old_lines() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let vpn = Expect { vpn: true, ..Expect::default() };
        let online = Event::Net(Net::Online { name: "W".into(), wifi: true });
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Wifi, true), t0, vpn);
        for (ms, e) in [(100, Event::Net(Net::Offline)), (200, Event::Vpn(false)), (3000, online.clone()), (4000, Event::Vpn(true))] {
            l = conn_list_add(Some(l), &e, at(ms), vpn);
        }
        let texts: Vec<String> = l.rows_shown().into_iter().map(|r| r.text).collect();
        assert_eq!(texts, vec![row_text(&online), row_text(&Event::Vpn(true))]);
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Wifi, true), t0, vpn);
        l = conn_list_add(Some(l), &online, at(100), vpn);
        l = conn_list_add(Some(l), &Event::Vpn(true), at(200), vpn);
        l = conn_list_add(Some(l), &Event::Vpn(false), at(300), vpn);
        assert!(l.rows_shown().iter().any(|r| r.text == row_text(&Event::Vpn(false))), "a VPN that really drops after it was up is still told");
    }

    #[test]
    fn a_step_told_again_after_it_is_done_is_not_a_second_line() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let vpn = Expect { vpn: true, ..Expect::default() };
        let online = Event::Net(Net::Online { name: "W".into(), wifi: true });
        for start in [Event::Radio(RadioType::Wifi, true), Event::Airplane(false)] {
            let mut l = conn_list_add(None, &start, t0, vpn);
            for (ms, e) in [(500, &online), (900, &Event::Vpn(true)), (1000, &online), (1100, &Event::Vpn(true)), (1200, &Event::Radio(RadioType::Wifi, true)), (1300, &online)] {
                l = conn_list_add(Some(l), e, at(ms), vpn);
            }
            let texts: Vec<String> = l.rows_shown().into_iter().map(|r| r.text).filter(|t| t.starts_with("Đã kết nối") || t.contains("VPN")).collect();
            assert_eq!(texts.len(), 2, "{texts:?}");
        }
    }

    #[test]
    fn airplane_mode_on_tells_the_vpn_off_even_when_it_was_down_already() {
        let t0 = Instant::now();
        let vpn = Expect { vpn: true, ..Expect::default() };
        let texts = |l: &ConnList| l.rows_shown().into_iter().map(|r| r.text).collect::<Vec<_>>();
        let vpn_off = row_text(&Event::Vpn(false));
        let mut l = conn_list_add(None, &Event::Airplane(false), t0, vpn);
        l = conn_list_add(Some(l), &Event::Airplane(true), t0 + Duration::from_millis(300), vpn);
        assert_eq!(texts(&l).iter().filter(|t| **t == vpn_off).count(), 1);
        l = conn_list_add(Some(l), &Event::Vpn(false), t0 + Duration::from_millis(500), vpn);
        assert_eq!(texts(&l).iter().filter(|t| **t == vpn_off).count(), 1);
        let l = conn_list_add(None, &Event::Airplane(true), t0, Expect::default());
        assert!(!texts(&l).contains(&vpn_off));
    }

    #[test]
    fn a_vpn_is_expected_back_only_when_it_went_down_with_the_network() {
        let t0 = Instant::now();
        let vpn_up = Event::Vpn(true);
        assert!(vpn_expected(false, None, &vpn_up, None, t0), "it came up: expected from now on");
        let wifi_off = conn_list_add(None, &Event::Radio(RadioType::Wifi, false), t0, Expect { vpn: true, ..Expect::default() });
        assert!(vpn_expected(true, None, &Event::Vpn(false), Some(&wifi_off), t0));
        assert!(!vpn_expected(true, None, &Event::Vpn(false), None, t0));
        let other = conn_list_add(None, &Event::Net(Net::Offline), t0, Expect { vpn: true, ..Expect::default() });
        assert!(!vpn_expected(true, None, &Event::Vpn(false), Some(&other), t0));
        assert!(vpn_expected(true, None, &Event::Radio(RadioType::Wifi, true), None, t0), "other events change nothing");
        assert!(vpn_expected(false, Some(t0), &Event::Radio(RadioType::Wifi, false), None, t0 + Duration::from_secs(1)));
        assert!(!vpn_expected(false, Some(t0), &Event::Radio(RadioType::Wifi, false), None, t0 + Duration::from_secs(10)));
    }

    #[test]
    fn bluetooth_devices_are_one_banner_that_becomes_a_list() {
        use connectivity::DeviceKind::{Headphones, Mouse};
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let dev = |name: &str, kind, battery| Event::Device { name: name.into(), kind, up: true, battery };
        let mut l = conn_list_add(None, &dev("WH-1000XM5", Headphones, None), t0, Expect::default());
        assert_eq!((l.head.title.as_str(), l.head.badge.clone(), l.rows.len()), ("WH-1000XM5", None, 0));
        assert!(device_battery(&mut l, "WH-1000XM5", 80, at(700)));
        assert_eq!(l.head.badge.as_deref(), Some("80%"));
        let l = conn_list_add(Some(l), &dev("MX Master 3", Mouse, Some(64)), at(2800), Expect::default());
        assert_eq!(l.head.title, devices_title(2));
        let lines: Vec<_> = l.rows.iter().map(|r| (r.text.as_str(), r.value.as_deref(), r.icon.is_some())).collect();
        assert_eq!(lines, [("WH-1000XM5", Some("80%"), true), ("MX Master 3", Some("64%"), true)]);
        let mut l = l;
        assert!(device_battery(&mut l, "MX Master 3", 18, at(3000)) && l.rows[1].low && !l.rows[0].low);
        assert!(!device_battery(&mut l, "Tay cầm", 50, at(3100)));
        assert!(!device_battery(&mut l, "MX Master 3", 18, at(3000 + ALERT_MS as u64 + 1)), "its banner has gone");
        let mut l = conn_list_add(None, &Event::Radio(RadioType::Bluetooth, true), t0, Expect::default());
        for i in 0..8u64 {
            l = conn_list_add(Some(l), &dev(&format!("Thiết bị {i}"), Mouse, Some(50)), at(100 * i), Expect::default());
        }
        assert_eq!((l.head.icon, l.rows.len(), l.devices), (Some(render::ICON_BT), MAX_ROWS, 8));
        let wifi = conn_list_add(None, &Event::Radio(RadioType::Wifi, false), t0, Expect::default());
        let l = conn_list_add(Some(wifi), &dev("Chuột", Mouse, Some(70)), at(200), Expect::default());
        assert_eq!((l.head.title.as_str(), l.rows.len(), l.single), ("Chuột", 0, true));
    }

    #[test]
    fn a_finished_download_opens_its_folder_with_the_file_selected_on_click() {
        let a = activity::LiveActivity { kind: activity::ActivityKind::Download, title: "model.gguf".into(), detail: "1 MB".into(), progress: None, result: Some(true), file: Some(r"E:\Download\model.gguf".into()), more: 0, target: None };
        assert_eq!(activity_toast(&a).open.as_deref(), Some(r"select:E:\Download\model.gguf"));
    }

    #[test]
    fn a_banner_opens_its_app_or_its_terminal_only_when_that_is_turned_on() {
        let build = activity::LiveActivity { kind: activity::ActivityKind::Build, title: "Cargo".into(), detail: "7s".into(), progress: None, result: Some(true), file: None, more: 0, target: Some(activity::ActivityTarget::Pid(42)) };
        assert_eq!(activity_toast(&build).open, None, "without the switch the banner stays as it was");
        let done = Toast { open: activity_link(&build), ..activity_toast(&build) };
        assert_eq!((done.pid(), done.link(true), done.link(false)), (Some(42), Some("pid:42"), None));
        let mail = Toast { icon: None, app_id: Some("Mail!App".into()), ..status_toast("Mail", "Hi".into(), "", None, render::ICON_BELL) };
        assert_eq!((mail.link(true), mail.link(false)), (Some("Mail!App"), None));
        let link = Toast { open: Some("pid:42".into()), ..mail.clone() };
        assert_eq!((link.pid(), link.link(false)), (None, Some("pid:42")), "a notification cannot name a process");
        let shot = Toast { image: Some("a.png".into()), open: Some("x:y".into()), ..mail };
        assert_eq!((shot.link(true), shot.link(false)), (Some("a.png"), Some("a.png")));
        assert_eq!(status_toast("USB", "Mouse".into(), "", None, render::ICON_USB).link(true), None);
    }

    #[test]
    fn a_download_leads_to_its_file_or_else_to_its_folder() {
        let dir = std::env::temp_dir().join(format!("puw-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("movie.mkv.crdownload");
        std::fs::write(&part, b"1").unwrap();
        assert_eq!(path_link(&part), Some(format!("select:{}", part.display())));
        let folder = Some(dir.display().to_string());
        assert_eq!((path_link(&dir.join("gone.part")), path_link(&dir)), (folder.clone(), folder));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(path_link(&part), None);
    }

    #[test]
    fn a_download_banner_names_the_file_and_ends_with_a_tick() {
        let mut a = activity::LiveActivity { kind: activity::ActivityKind::Download, title: String::new(), detail: "196.6 MB".into(), progress: None, result: None, file: None, more: 0, target: None };
        assert_eq!(activity_toast(&a).title, tr("Đã dừng tải xuống", "Download stopped"));
        a.title = "model.gguf".into();
        assert_eq!(activity_toast(&a).title, format!("{}: model.gguf", tr("Đã dừng tải xuống", "Download stopped")));
        assert_eq!(activity_toast(&a).icon, Some(render::ICON_DOWNLOAD), "vanished without a file: no tick");
        a.result = Some(true);
        let done = activity_toast(&a);
        assert_eq!((done.title.as_str(), done.icon), (tr("Tải xuống hoàn tất", "Download complete"), Some(render::ICON_DONE)));
        assert_eq!(done.body, "model.gguf · 196.6 MB");
    }

    use super::*;

    #[test]
    fn seek_drag_previews_clamps_and_cancels_when_the_track_changes() {
        let track = music::Track { source_id: "player".into(), title: "Song".into(), art_key: 7,
            duration_ms: 120_000, can_seek: true, playing: true, ..Default::default() };
        let mut drag = SeekDrag::new(&track).unwrap();
        for wide in [false, true] {
            for scale in [1.0, 1.5, 2.0] {
                let cx = 410.0 * scale;
                let bar = render::seek_bar(cx, scale, wide);
                drag.update(cx, scale, (bar.left + bar.right) / 2.0, wide);
                assert_eq!(drag.track.position_ms(), 60_000);
                assert!(drag.track.playing && drag.track.at.is_none());
                drag.update(cx, scale, bar.left - 100.0, wide);
                assert_eq!(drag.track.position_ms(), 0);
                drag.update(cx, scale, bar.right + 100.0, wide);
                assert_eq!(drag.track.position_ms(), 120_000);
            }
        }
        assert!(drag.current(Some(&track)));
        let mut changed = track.clone();
        changed.art_key += 1;
        assert!(!drag.current(Some(&changed)));
        changed = track.clone();
        changed.source_id = "other player".into();
        assert!(!drag.current(Some(&changed)));
        changed = track.clone();
        changed.can_seek = false;
        assert!(!drag.current(Some(&changed)));
        assert!(SeekDrag::new(&changed).is_none());
        assert!(!drag.current(None));
    }

    #[test]
    fn about_text_names_the_app_its_version_and_where_to_get_it() {
        for text in [about_text("1.0.10")] {
            assert!(text.starts_with("PUW Notch 1.0.10\n"), "{text}");
            assert!(text.contains(REPO_URL) && text.contains("Rust"), "{text}");
            assert!(!text.contains("Nusa"), "{text}");
        }
        assert_ne!(about_text("1.0.10"), about_text("1.0.11"));
    }

    #[test]
    fn destroy_posts_quit_while_app_is_borrowed() {
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None).unwrap().into();
            let class = w!("PuwNotchShutdownTest");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            };
            assert_ne!(RegisterClassExW(&wc), 0);
            let hwnd = CreateWindowExW(WINDOW_EX_STYLE::default(), class, w!(""),
                WS_POPUP, 0, 0, 1, 1, None, None, Some(instance), None).unwrap();
            APP.with(|app| {
                let _busy = app.borrow_mut();
                DestroyWindow(hwnd).unwrap();
            });
            assert!(!IsWindow(Some(hwnd)).as_bool());
            let mut msg = MSG::default();
            let quit = PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE).as_bool();
            UnregisterClassW(class, Some(instance)).unwrap();
            assert!(quit, "destroying the window must stop the message loop");
            assert_eq!(msg.wParam.0, 0);
        }
    }

    static NOTCH_CLASS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    unsafe fn with_notch_class(test: impl FnOnce()) {
        let _alone = NOTCH_CLASS.lock().unwrap_or_else(|e| e.into_inner());
        let instance: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(notch_wndproc),
            hInstance: instance,
            lpszClassName: notch_win::CLASS,
            ..Default::default()
        };
        assert_ne!(RegisterClassExW(&wc), 0);
        test();
        UnregisterClassW(notch_win::CLASS, Some(instance)).unwrap();
    }

    fn quit_was_asked() -> bool {
        unsafe { PeekMessageW(&mut MSG::default(), None, WM_QUIT, WM_QUIT, PM_REMOVE) }.as_bool()
    }

    fn test_monitor(id: &str, left: i32, dpi: u32) -> monitor::Monitor {
        monitor::Monitor { id: id.into(), rect: RECT { left, top: 0, right: left + 1920, bottom: 1080 }, dpi, ..monitor::primary_fallback() }
    }

    #[test]
    fn removing_a_notch_window_leaves_the_app_and_the_other_notch_running() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            with_notch_class(|| {
                let look = Look::of(&system::Settings::default());
                let mut main = NotchWin::open(&test_monitor("main", 0, 96), &look, false, notch::HudSize::Normal).unwrap();
                let side = NotchWin::open(&test_monitor("side", -1920, 144), &look, true, notch::HudSize::Normal).unwrap();
                assert_eq!((main.scale, side.scale), (1.0, 1.5), "each has the scale of its own monitor");
                assert!(side.win.0 < 0 && main.win.0 > 0);

                main.open_page(Page::Todo);
                main.renderer.nav_open = true;
                main.notch.set_hidden(false);
                main.todo_scroll = 3;
                assert_eq!((side.notch.mode, side.todo_scroll, side.renderer.nav_open, side.hover_in), (Mode::Mini, 0, false, false), "the other one does not follow");

                let hwnd = side.hwnd;
                drop(side);
                assert!(!IsWindow(Some(hwnd)).as_bool() && IsWindow(Some(main.hwnd)).as_bool());
                assert!(!quit_was_asked(), "one notch gone must not stop the message loop");
                APP.with(|app| {
                    let _busy = app.borrow_mut();
                    drop(main);
                });
                assert!(!quit_was_asked(), "nor the last one, nor while the app is busy");
            });
        }
    }

    #[test]
    fn the_hud_size_scales_the_notch_but_not_the_scale_kept_for_other_windows() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            with_notch_class(|| {
                let on = test_monitor("side", -1920, 144);
                let mut w = NotchWin::open(&on, &Look::of(&system::Settings::default()), false, notch::HudSize::Large).unwrap();
                assert_eq!((w.dpi_scale, w.scale), (1.5, 1.875));
                assert!(w.place(&on, notch::HudSize::ExtraLarge, false), "another size counts as a move");
                assert_eq!((w.dpi_scale, w.scale, w.win.2), (1.5, 2.25, 1845));
                assert!(!w.place(&on, notch::HudSize::ExtraLarge, false), "the same size does not");
                APP.with(|app| {
                    let _busy = app.borrow_mut();
                    drop(w);
                });
            });
        }
    }

    #[test]
    fn a_window_keeps_the_refresh_of_its_monitor_and_marks_where_a_motion_begins() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            with_notch_class(|| {
                let look = Look::of(&system::Settings::default());
                let fast = monitor::Monitor { refresh_hz: Some(240.0), ..test_monitor("fast", 0, 96) };
                let mut w = NotchWin::open(&fast, &look, false, notch::HudSize::Normal).unwrap();
                assert_eq!((w.refresh_period, w.animating, w.fresh_motion), (Some(1.0 / 240.0), false, false));
                w.dirty = true;
                w.start_motion();
                assert_eq!((w.animating, w.fresh_motion, w.dirty), (true, true, false));
                w.fresh_motion = false;
                w.start_motion();
                assert!(!w.fresh_motion, "a motion already running is not new");
                w.last_frame = Instant::now();
                assert!(matches!(w.want(w.last_frame), Want::After(1..=4)), "without a waitable it still keeps the pace of the screen");
                assert!(w.is_due(w.last_frame + Duration::from_millis(5), None));
                w.place(&monitor::Monitor { refresh_hz: Some(60.0), ..fast }, notch::HudSize::Normal, false);
                assert_eq!(w.refresh_period, Some(1.0 / 60.0));
                APP.with(|app| {
                    let _busy = app.borrow_mut();
                    drop(w);
                });
            });
        }
    }

    #[test]
    fn a_loop_that_only_decorates_is_drawn_less_often_and_gives_way_to_a_motion() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            with_notch_class(|| {
                let look = Look::of(&system::Settings::default());
                let fast = monitor::Monitor { refresh_hz: Some(240.0), ..test_monitor("fast", 0, 96) };
                let mut w = NotchWin::open(&fast, &look, false, notch::HudSize::Normal).unwrap();
                w.start_motion();
                (w.ambient, w.fresh_motion) = (true, false);
                assert!(!w.in_motion());
                assert!(matches!(w.want(w.last_frame), Want::After(15..=17)), "four refreshes of a 240 Hz screen");
                assert!(!w.is_due(w.last_frame + Duration::from_millis(5), None) && w.is_due(w.last_frame + Duration::from_millis(17), None));
                w.robot.update(robot::SLEEP_S, true);
                assert!(matches!(w.want(w.last_frame), Want::After(32..=34)), "asleep: half as often");
                w.start_motion();
                assert!(w.in_motion() && w.fresh_motion, "opening it goes back to every refresh at once");
                assert!(matches!(w.want(w.last_frame), Want::After(1..=4)));
                w.ambient = true;
                w.place(&monitor::Monitor { refresh_hz: Some(60.0), ..fast }, notch::HudSize::Normal, false);
                assert!(matches!(w.want(w.last_frame), Want::After(32..=34)), "asleep on a 60 Hz screen");
                w.robot = robot::Robot::default();
                assert!(matches!(w.want(w.last_frame), Want::After(1..=16)), "a 60 Hz screen has no frame to spare");
                assert!(w.bars_active(true));
                w.display_lit = false;
                assert!(!w.bars_active(true), "nobody sees them while the display is off");
                APP.with(|app| {
                    let _busy = app.borrow_mut();
                    drop(w);
                });
            });
        }
    }

    #[test]
    fn a_page_is_worked_for_while_any_window_shows_it() {
        let work = |windows: &[(Mode, bool, Page)]| open_work(windows.iter().copied());
        assert_eq!(work(&[]), OpenWork::default());
        let (music, usage) = ((Mode::Expanded, false, Page::Music), (Mode::Expanded, false, Page::Usage));
        assert_eq!(work(&[music, (Mode::Collapsed, false, Page::Usage)]), OpenWork { pill: true, music: true, ..OpenWork::default() });
        assert_eq!(work(&[music, usage]), OpenWork { music: true, usage: true, ..OpenWork::default() });
        assert_eq!(work(&[(Mode::Expanded, true, Page::Music), (Mode::Hidden, true, Page::Usage)]), OpenWork::default(), "hidden windows need nothing");
        assert!(work(&[(Mode::Mini, false, Page::Music), (Mode::Expanded, false, Page::LocalSend)]).localsend);
    }

    #[test]
    fn the_app_waits_for_the_frames_of_every_moving_window_or_the_earliest_check() {
        let (a, b) = (HANDLE(8 as _), HANDLE(12 as _));
        let wait = |wants: &[Want]| wait_for(wants.iter().copied());
        assert_eq!(wait(&[]), WaitMode::Idle);
        assert_eq!(wait(&[Want::Nothing, Want::Nothing]), WaitMode::Idle, "at rest nothing wakes the app");
        assert_eq!(wait(&[Want::Frame(Some(a)), Want::Nothing, Want::Frame(Some(b))]), WaitMode::Animate(vec![a, b], FRAME_STALL_MS));
        assert_eq!(wait(&[Want::Frame(Some(a)), Want::After(160)]), WaitMode::Animate(vec![a], FRAME_STALL_MS));
        assert_eq!(wait(&[Want::Frame(Some(a)), Want::After(5)]), WaitMode::Animate(vec![a], 5));
        assert_eq!(wait(&[Want::After(160), Want::After(40), Want::Nothing]), WaitMode::Timed(40));
        assert_eq!(wait(&[Want::Frame(None), Want::After(160)]), WaitMode::Timed(TIMED_FRAME_MS));
        let many = vec![Want::Frame(Some(a)); MAX_WAITABLES + 5];
        assert!(matches!(wait(&many), WaitMode::Animate(waitables, _) if waitables.len() == MAX_WAITABLES), "Windows takes no more at once");
    }

    #[test]
    fn a_short_wait_ends_on_time_and_not_at_the_next_system_tick() {
        let mut waits: Vec<Duration> = (0..9)
            .map(|_| {
                let start = Instant::now();
                assert_eq!(message_wait(&[], 4), Some(None));
                start.elapsed()
            })
            .collect();
        waits.sort();
        assert!(waits[0] >= Duration::from_micros(3_900), "{waits:?}");
        assert!(waits[4] < Duration::from_millis(8), "the usual 15.6 ms tick would miss three frames at 240 Hz: {waits:?}");
    }

    #[test]
    fn a_signaled_window_is_told_apart_from_a_message() {
        use windows::Win32::System::Threading::{CreateEventW, SetEvent};
        unsafe {
            let (a, b) = (CreateEventW(None, true, false, None).unwrap(), CreateEventW(None, true, false, None).unwrap());
            assert_eq!(message_wait(&[a, b], 0), Some(None), "timed out");
            SetEvent(b).unwrap();
            assert_eq!(message_wait(&[a, b], 0), Some(Some(b)));
            assert_eq!(message_wait(&[a, b], 5), Some(Some(b)), "a frame that is ready goes before the timer");
            PostMessageW(None, WM_APP, WPARAM(0), LPARAM(0)).unwrap();
            assert_eq!(message_wait(&[a], 0), None, "a message is handled first");
            assert!(PeekMessageW(&mut MSG::default(), None, WM_APP, WM_APP, PM_REMOVE).as_bool());
            CloseHandle(a).unwrap();
            CloseHandle(b).unwrap();
        }
    }
}
