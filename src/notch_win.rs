use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture};
use windows::Win32::UI::Shell::DragAcceptFiles;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::notch::{self, Mode, Notch, MAX_H, MAX_W};
use crate::notify::{BannerKind, Toast};
use crate::render::{self, BubbleKind, Button, Card, Page, Renderer, PAGES};
use crate::{anim, calendar, liquid_poll_ms, monitor, robot, screen, system, MotionProbe, SeekDrag, LIQUID_BURST, T_CARET, T_DWELL};

pub const CLASS: PCWSTR = w!("PuwNotchWindow");
const WM_COPYGLOBALDATA: u32 = 0x0049;
const FRAME_LATE: Duration = Duration::from_millis(100);
const FRAME_WITHOUT_WAITABLE: Duration = Duration::from_millis(15);
const AMBIENT_HZ: f32 = 60.0;
const ASLEEP_HZ: f32 = 30.0;
const SHORTEST_FRAME_S: f32 = 0.002;
const LONGEST_FRAME_S: f32 = 0.016;
const ZONE_CHECK: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub struct Look {
    pub style: notch::Style,
    pub glass: bool,
    pub glass_style: notch::GlassStyle,
    pub theme: notch::Theme,
    pub glass_tint: u8,
    pub glass_blur: u8,
    pub system_light: bool,
}

impl Look {
    pub fn of(s: &system::Settings) -> Self {
        Look { style: s.style, glass: s.glass, glass_style: s.glass_style, theme: s.theme, glass_tint: s.glass_tint, glass_blur: s.glass_blur, system_light: system::windows_light() }
    }

    pub fn light(&self) -> bool {
        self.theme.light(self.system_light)
    }

    pub fn apply(&self, r: &mut Renderer) {
        (r.style, r.glass, r.glass_style, r.theme) = (self.style, self.glass, self.glass_style, self.theme);
        (r.glass_tint, r.glass_blur, r.system_light) = (self.glass_tint, self.glass_blur, self.system_light);
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Want {
    Nothing,
    Frame(Option<HANDLE>),
    After(u32),
}

fn frame_without_waitable(period: Option<f32>) -> Duration {
    period.map_or(FRAME_WITHOUT_WAITABLE, |p| Duration::from_secs_f32(p.clamp(SHORTEST_FRAME_S, LONGEST_FRAME_S)))
}

fn ambient_gap(period: Option<f32>, hz: f32) -> Option<Duration> {
    let frame = period.unwrap_or(LONGEST_FRAME_S);
    let frames = (1.0 / hz / frame).round();
    (frames >= 2.0).then(|| Duration::from_secs_f32(frames * frame))
}

fn left_ms(gap: Duration, waited: Duration) -> u32 {
    gap.saturating_sub(waited).as_millis() as u32
}

pub fn frame_due(waitable: Option<HANDLE>, signaled: Option<HANDLE>, waited: Duration, period: Option<f32>) -> bool {
    match waitable {
        None => waited >= frame_without_waitable(period),
        Some(h) => signaled == Some(h) || unsafe { WaitForSingleObject(h, 0) } == WAIT_OBJECT_0 || waited >= FRAME_LATE,
    }
}

pub struct NotchWin {
    pub monitor_id: String,
    pub hwnd: HWND,
    pub monitor: RECT,
    pub dpi_scale: f32,
    pub scale: f32,
    pub win: (i32, i32, i32, i32),
    pub notch: Notch,
    pub renderer: Renderer,
    pub hidden: bool,
    pub tracking: bool,
    pub hover_in: bool,
    pub animating: bool,
    pub ambient: bool,
    pub display_lit: bool,
    pub fresh_motion: bool,
    pub dirty: bool,
    pub refresh_period: Option<f32>,
    pub last_frame: Instant,
    pub lyrics_open: bool,
    pub seek_drag: Option<SeekDrag>,
    pub robot: robot::Robot,
    pub robot_at: Instant,
    pub hovered_button: Option<Button>,
    pub rested: u32,
    pub liquid_fast_until: Instant,
    pub liquid_polled: Instant,
    pub focus_mins: u64,
    pub logged_open: bool,
    pub last_gap_log: Option<Instant>,
    pub motion: MotionProbe,
    pub page: Page,
    pub task_sel: Option<usize>,
    pub task_pick: (i32, u32),
    pub task_scroll: usize,
    pub todo_scroll: usize,
    pub note_scroll: usize,
    pub note_pos: f32,
    pub bubble_kind: Option<BubbleKind>,
    pub bubble_since: Instant,
    pub settings_open: Option<Card>,
    pub page_anim: Option<(anim::PageMorph<Page>, Instant)>,
    pub icons_morphing: bool,
    pub active_page: Option<Page>,
    pub page_since: Instant,
    pub chart_since: Instant,
    pub usage_tab_chosen: bool,
    pub cal_year: i32,
    pub cal_month: u32,
    pub cal_sel: u32,
    pub cal_lunar: bool,
    pub cal_zone: Option<f64>,
    pub cal_zone_at: Option<Instant>,
}

fn create_window(x: i32, y: i32) -> Result<HWND> {
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let style = WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(style, CLASS, w!("PUW Notch"), WS_POPUP, x, y, 1, 1, None, None, Some(instance), None)?;
        DragAcceptFiles(hwnd, true);
        for msg in [WM_DROPFILES, WM_COPYGLOBALDATA, WM_COPYDATA] {
            let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None);
        }
        Ok(hwnd)
    }
}

pub fn first_page() -> Page {
    PAGES.into_iter().find(|p| render::page_shown(*p)).unwrap_or(Page::Music)
}

impl NotchWin {
    pub fn open(on: &monitor::Monitor, look: &Look, minimal: bool, hud_size: notch::HudSize) -> Result<Self> {
        let hwnd = create_window(on.rect.left, on.rect.top)?;
        let mut renderer = Renderer::new().inspect_err(|_| unsafe {
            let _ = DestroyWindow(hwnd);
        })?;
        look.apply(&mut renderer);
        let now = Instant::now();
        let mut win = NotchWin {
            monitor_id: on.id.clone(),
            hwnd,
            monitor: RECT::default(),
            dpi_scale: 1.0,
            scale: 1.0,
            win: (0, 0, 1, 1),
            notch: Notch::new(minimal),
            renderer,
            hidden: false,
            tracking: false,
            hover_in: false,
            animating: false,
            ambient: false,
            display_lit: true,
            fresh_motion: false,
            dirty: false,
            refresh_period: None,
            last_frame: now,
            lyrics_open: false,
            seek_drag: None,
            robot: robot::Robot::default(),
            robot_at: now,
            hovered_button: None,
            rested: 0,
            liquid_fast_until: now,
            liquid_polled: now,
            focus_mins: 0,
            logged_open: false,
            last_gap_log: None,
            motion: MotionProbe::default(),
            page: first_page(),
            task_sel: None,
            task_pick: (2026, 1),
            task_scroll: 0,
            todo_scroll: 0,
            note_scroll: 0,
            note_pos: 0.0,
            bubble_kind: None,
            bubble_since: now,
            settings_open: None,
            page_anim: None,
            icons_morphing: false,
            active_page: None,
            page_since: now,
            chart_since: now,
            usage_tab_chosen: false,
            cal_year: 0,
            cal_month: 0,
            cal_sel: 0,
            cal_lunar: false,
            cal_zone: None,
            cal_zone_at: None,
        };
        win.place(on, hud_size, false);
        Ok(win)
    }

    pub fn place(&mut self, on: &monitor::Monitor, hud_size: notch::HudSize, reset_liquid: bool) -> bool {
        let before = (self.monitor, self.scale);
        self.renderer.reset_placement();
        (self.monitor, self.dpi_scale) = (on.rect, on.scale());
        (self.scale, self.win) = monitor::window_bounds_scaled(on.rect, on.dpi, hud_size.factor(), MAX_W, MAX_H);
        self.refresh_period = on.refresh_period_s().or_else(crate::refresh_period_s);
        let moved = before != (self.monitor, self.scale);
        if moved {
            system::log(&format!("notch on {} {} at {},{} ({}%)", on.device, on.label(), on.rect.left, on.rect.top, on.scale_percent()));
        }
        if reset_liquid || moved {
            self.renderer.reset_liquid();
            self.bump_liquid_poll();
        }
        moved
    }

    pub fn is_gone(&self) -> bool {
        self.hidden && self.notch.is_hidden()
    }

    pub fn in_alert(&self) -> bool {
        self.notch.mode == Mode::Alert
    }

    pub fn has_room(&self) -> bool {
        !self.hidden && self.notch.mode != Mode::Expanded
    }

    pub fn liquid_active(&self) -> bool {
        !self.hidden && self.renderer.glass && self.renderer.glass_style == notch::GlassStyle::Liquid
    }

    pub fn bump_liquid_poll(&mut self) {
        self.liquid_fast_until = Instant::now() + LIQUID_BURST;
    }

    pub fn halo_live(&self) -> bool {
        !self.hidden && self.notch.mode == Mode::Expanded && self.renderer.halos_live()
    }

    fn halo_left_ms(&self) -> Option<u32> {
        self.halo_live().then(|| self.renderer.halo_wait_ms()).flatten()
    }

    fn liquid_left_ms(&self, now: Instant) -> Option<u32> {
        let since = now.saturating_duration_since(self.liquid_polled).as_millis().min(u32::MAX as u128) as u32;
        self.liquid_active().then(|| self.renderer.liquid_wait_ms(now, liquid_poll_ms(now, self.liquid_fast_until).saturating_sub(since)))
    }

    pub fn liquid_due(&self, now: Instant) -> bool {
        self.liquid_left_ms(now) == Some(0)
    }

    pub fn halo_due(&self) -> bool {
        self.halo_left_ms() == Some(0)
    }

    pub fn want(&self, now: Instant) -> Want {
        if self.is_gone() {
            return Want::Nothing;
        }
        if self.animating {
            let waited = now.saturating_duration_since(self.last_frame);
            if let Some(gap) = self.ambient.then(|| ambient_gap(self.refresh_period, self.ambient_hz())).flatten() {
                return Want::After(left_ms(gap, waited));
            }
            return match self.renderer.frame_waitable() {
                None if self.refresh_period.is_some() => Want::After(left_ms(frame_without_waitable(self.refresh_period), waited)),
                waitable => Want::Frame(waitable),
            };
        }
        self.halo_left_ms().into_iter().chain(self.liquid_left_ms(now)).min().map_or(Want::Nothing, Want::After)
    }

    pub fn is_due(&self, now: Instant, signaled: Option<HANDLE>) -> bool {
        let waited = now.saturating_duration_since(self.last_frame);
        match self.want(now) {
            Want::Nothing => false,
            Want::After(ms) => ms == 0,
            Want::Frame(waitable) => frame_due(waitable, signaled, waited, self.refresh_period),
        }
    }

    pub fn in_motion(&self) -> bool {
        self.animating && !self.ambient
    }

    fn ambient_hz(&self) -> f32 {
        if self.robot.state == robot::State::Asleep { ASLEEP_HZ } else { AMBIENT_HZ }
    }

    pub fn start_motion(&mut self) {
        if !self.is_gone() && !self.in_motion() {
            self.animating = true;
            self.ambient = false;
            self.fresh_motion = true;
            self.dirty = false;
            self.last_frame = Instant::now();
        }
    }

    pub fn sync_bubble(&mut self, want: Option<BubbleKind>) -> bool {
        if let (Some(w), Some(k)) = (want, self.bubble_kind) {
            if w.same_slot(k) {
                let changed = self.bubble_kind != Some(w);
                self.bubble_kind = Some(w);
                return self.notch.set_bubble(true) || changed;
            }
        }
        if !self.notch.bubble_gone() {
            return self.notch.set_bubble(false);
        }
        let changed = self.bubble_kind != want;
        if changed && want.is_some() {
            self.bubble_since = Instant::now();
        }
        self.bubble_kind = want;
        self.notch.set_bubble(want.is_some()) || changed
    }

    pub fn bars_active(&self, playing: bool) -> bool {
        let bars = playing && matches!(self.notch.mode, Mode::Collapsed | Mode::Peek);
        let aurora = playing && self.notch.mode == Mode::Expanded && self.page == Page::Music;
        self.display_lit && !self.hidden && (bars || aurora || self.robot.visible())
    }

    pub fn robot_eyes(&mut self, battery: Option<system::Battery>) -> Option<robot::Eyes> {
        if !self.robot.visible() {
            self.robot_at = Instant::now();
            return None;
        }
        let dt = self.robot_at.elapsed().as_secs_f32().min(0.1);
        self.robot_at = Instant::now();
        let mut p = POINT::default();
        let cursor = unsafe { GetCursorPos(&mut p) }.is_ok().then(|| {
            let cx = (self.win.0 + self.win.2 / 2) as f32;
            let cy = self.win.1 as f32 + self.top_px() + self.notch.size()[1] * self.scale / 2.0;
            let (half_w, h) = (((self.monitor.right - self.monitor.left) as f32 / 2.0).max(1.0), ((self.monitor.bottom - self.monitor.top) as f32).max(1.0));
            (((p.x as f32 - cx) / half_w).clamp(-1.0, 1.0), ((p.y as f32 - cy) / h).clamp(-1.0, 1.0))
        });
        let mood = match battery {
            Some(b) if b.percent <= 20 && !b.charging => robot::Mood::Low,
            _ => robot::Mood::Normal,
        };
        Some(self.robot.step(dt, cursor, mood))
    }

    pub fn page_morph(&self) -> Option<anim::PageMorph<Page>> {
        self.page_anim.map(|(m, t0)| m.at(t0.elapsed().as_secs_f32() / anim::PAGE_MORPH_S))
    }

    pub fn change_page(&mut self, to: Page, dir: i32) {
        let running = self.page_morph();
        self.page_anim = Some((anim::PageMorph::start(running.as_ref(), self.page, to, dir), Instant::now()));
        self.page = to;
        self.chart_since = Instant::now();
    }

    pub fn open_page(&mut self, page: Page) {
        self.page = page;
        self.hover_in = true;
        self.notch.open_panel();
    }

    pub fn top_px(&self) -> f32 {
        (self.renderer.style.gap_at(self.notch.size()[1]) * self.scale).round()
    }

    pub fn cursor_inside(&self) -> bool {
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) }.is_err() {
            return false;
        }
        let (half, h) = notch::hover_area(self.notch.size());
        let h = if self.renderer.nav_open && self.notch.mode == Mode::Expanded { h.max(render::panel_size(self.page)[1] + render::nav_extra(self.renderer.nav_labels)) } else { h };
        let (half, h) = (half * self.scale, h * self.scale);
        let cx = (self.win.0 + self.win.2 / 2) as f32;
        let (x, y) = (p.x as f32, (p.y - self.win.1) as f32);
        (x - cx).abs() <= half && y >= 0.0 && y <= h + self.top_px()
    }

    pub fn over_banner_close(&self, x: f32, y: f32) -> bool {
        let b = render::banner_close(self.win.2 as f32 / 2.0, self.scale, self.notch.size()[0], self.renderer.style == notch::Style::Pill);
        x >= b.left && x <= b.right && y >= b.top && y <= b.bottom
    }

    pub fn keep_on_top(&self) {
        if self.hidden {
            return;
        }
        let p = self.renderer.placed();
        let mut actual = RECT::default();
        let drifted = p.2 > 0
            && p.3 > 0
            && unsafe { GetWindowRect(self.hwnd, &mut actual) }.is_ok()
            && (actual.left, actual.top, actual.right - actual.left, actual.bottom - actual.top) != p;
        if drifted {
            unsafe { let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), p.0, p.1, p.2, p.3, SWP_NOACTIVATE); }
        } else if screen::buried(self.hwnd) {
            unsafe { let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE); }
        }
    }

    pub fn log_panel(&mut self) {
        let open = self.notch.mode == Mode::Expanded;
        if open != self.logged_open {
            self.logged_open = open;
            system::log(&if open { format!("panel open: {}", self.page.name()) } else { "panel closed".to_string() });
        }
    }

    pub fn raise(&mut self, t: &Toast, before: Option<&Toast>) -> bool {
        if self.hidden {
            return false;
        }
        let lines = if !t.choices.is_empty() {
            self.renderer.banner_lines(&t.body, self.scale, false, true).clamp(1, 3) as u8
        } else if t.icon.is_none() && !t.body.is_empty() {
            self.renderer.banner_lines(&t.body, self.scale, t.image.is_some(), false).min(notch::BANNER_MAX_LINES) as u8
        } else {
            0
        };
        let opening = !self.in_alert();
        let shown = if t.choices.is_empty() { self.notch.on_alert(lines) } else { self.notch.on_alert_choice(lines) };
        if !shown {
            return false;
        }
        if opening {
            self.renderer.forget_morph("banner");
        }
        if t.icon.is_some() && t.choices.is_empty() && t.badge.is_none() {
            self.fit_banner_width(t);
        }
        self.notch.set_alert_rows(t.rows.len() as u8);
        let swaps = !opening && t.kind() == BannerKind::Notification;
        self.renderer.banner_prev = before.filter(|b| swaps && b.kind() == BannerKind::Notification).cloned();
        true
    }

    pub fn fit_banner_width(&mut self, t: &Toast) {
        let width = self.renderer.status_banner_width(&t.title, &t.body, &t.rows, self.scale);
        self.notch.set_alert_width(width);
    }

    pub fn restate_list(&mut self, t: &Toast) {
        if t.badge.is_none() {
            self.fit_banner_width(t);
        } else {
            self.notch.set_alert_width(0.0);
        }
        self.notch.set_alert_status(t.rows.len() as u8);
    }

    pub fn end_banner_swap(&mut self) {
        self.renderer.banner_prev = None;
        self.renderer.banner_swap = 1.0;
    }

    pub fn cal_view(&mut self, now: u64) -> calendar::CalView {
        let date = (now / 10_000) as u32;
        let today = ((date / 10_000) as i32, date / 100 % 100, date % 100);
        if self.cal_year == 0 {
            (self.cal_year, self.cal_month, self.cal_sel) = today;
        }
        if self.page == Page::Calendar && self.cal_zone_at.is_none_or(|t| t.elapsed() >= ZONE_CHECK) {
            self.cal_zone = calendar::lunar_zone(&calendar::region());
            self.cal_zone_at = Some(Instant::now());
        }
        calendar::CalView { year: self.cal_year, month: self.cal_month, sel: self.cal_sel, today, zone: self.cal_zone, lunar_on: self.cal_lunar && self.cal_zone.is_some() }
    }

    pub fn lyrics_wide(&self) -> bool {
        self.lyrics_open && self.page == Page::Music && self.notch.mode == Mode::Expanded
    }

    pub fn cancel_seek(&mut self) {
        if self.seek_drag.take().is_some() {
            self.release_capture();
        }
    }

    pub fn release_capture(&self) {
        unsafe {
            if GetCapture() == self.hwnd {
                let _ = ReleaseCapture();
            }
        }
    }

    pub fn stop_dwell(&self) {
        unsafe { let _ = KillTimer(Some(self.hwnd), T_DWELL); }
    }

    pub fn forget_task(&mut self, removed: usize) {
        self.task_sel = match self.task_sel {
            Some(sel) if sel == removed => {
                if self.settings_open == Some(Card::TaskDate) {
                    self.settings_open = Some(Card::TaskEdit);
                }
                None
            }
            Some(sel) if sel > removed => Some(sel - 1),
            sel => sel,
        };
    }
}

impl Drop for NotchWin {
    fn drop(&mut self) {
        self.renderer.restore_liquid_affinity(self.hwnd);
        self.renderer.drop_surface();
        self.stop_dwell();
        self.release_capture();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_CARET);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
