use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, DISPLAY_DEVICEW, DISPLAY_DEVICE_ACTIVE,
    HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, EDD_GET_DEVICE_INTERFACE_NAME, MONITORINFOF_PRIMARY};

use crate::i18n::tr;

const BASE_DPI: u32 = 96;
const GENERIC_NAMES: [&str; 2] = ["Generic PnP Monitor", "Generic Non-PnP Monitor"];

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum Choice {
    #[default]
    Primary,
    All,
    Selected(Vec<String>),
}

fn distinct_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for id in ids.map(str::trim).filter(|id| !id.is_empty()) {
        if !holds(&kept, id) {
            kept.push(id.to_string());
        }
    }
    kept
}

fn holds(ids: &[String], id: &str) -> bool {
    ids.iter().any(|saved| saved.eq_ignore_ascii_case(id))
}

impl Choice {
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if raw.eq_ignore_ascii_case("primary") {
            return Choice::Primary;
        }
        if raw.eq_ignore_ascii_case("all") {
            return Choice::All;
        }
        Choice::from_ids(raw.split('|'))
    }

    pub fn from_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Self {
        let ids = distinct_ids(ids);
        if ids.is_empty() { Choice::Primary } else { Choice::Selected(ids) }
    }

    #[cfg(test)]
    pub fn as_setting(&self) -> Option<String> {
        match self {
            Choice::Primary => None,
            Choice::All => Some("all".to_string()),
            Choice::Selected(ids) => {
                let bare: Vec<String> = ids.iter().map(|id| id.replace(['\r', '\n', '|'], "")).collect();
                let clean = distinct_ids(bare.iter().map(String::as_str));
                (!clean.is_empty()).then(|| clean.join("|"))
            }
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        matches!(self, Choice::Selected(ids) if holds(ids, id))
    }

    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Choice::Primary, Choice::Primary) | (Choice::All, Choice::All) => true,
            (Choice::Selected(a), Choice::Selected(b)) => a.iter().all(|id| holds(b, id)) && b.iter().all(|id| holds(a, id)),
            _ => false,
        }
    }
}

pub fn toggled(choice: &Choice, id: &str) -> Choice {
    let Choice::Selected(ids) = choice else { return Choice::Selected(vec![id.to_string()]) };
    let mut ids = ids.clone();
    if !holds(&ids, id) {
        ids.push(id.to_string());
    } else if ids.len() > 1 {
        ids.retain(|saved| !saved.eq_ignore_ascii_case(id));
    }
    Choice::Selected(ids)
}

#[derive(Clone, PartialEq, Debug)]
pub struct Monitor {
    pub id: String,
    pub device: String,
    pub name: String,
    pub rect: RECT,
    pub dpi: u32,
    pub primary: bool,
    pub refresh_hz: Option<f32>,
}

impl Monitor {
    pub fn refresh_period_s(&self) -> Option<f32> {
        self.refresh_hz.map(|hz| 1.0 / hz)
    }

    pub fn width(&self) -> i32 {
        self.rect.right - self.rect.left
    }

    pub fn height(&self) -> i32 {
        self.rect.bottom - self.rect.top
    }

    pub fn scale(&self) -> f32 {
        dpi_scale(self.dpi)
    }

    pub fn scale_percent(&self) -> u32 {
        (self.scale() * 100.0).round() as u32
    }

    pub fn label(&self) -> String {
        format_label(self)
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct ResolvedSet<'a> {
    pub monitors: Vec<&'a Monitor>,
    pub missing: usize,
    pub fallback: bool,
}

fn dpi_scale(dpi: u32) -> f32 {
    if dpi == 0 { 1.0 } else { dpi as f32 / BASE_DPI as f32 }
}

pub fn resolve_many<'a>(monitors: &'a [Monitor], choice: &Choice) -> ResolvedSet<'a> {
    let saved: &[String] = match choice {
        Choice::Selected(ids) => ids,
        _ => &[],
    };
    let missing = saved.iter().filter(|id| !monitors.iter().any(|m| m.id.eq_ignore_ascii_case(id))).count();
    let Some(primary) = monitors.iter().find(|m| m.primary).or(monitors.first()) else {
        return ResolvedSet { monitors: Vec::new(), missing, fallback: false };
    };
    let chosen: Vec<&Monitor> = match choice {
        Choice::Primary => vec![primary],
        Choice::All => monitors.iter().collect(),
        Choice::Selected(_) => monitors.iter().filter(|m| choice.contains(&m.id)).collect(),
    };
    let fallback = chosen.is_empty();
    ResolvedSet { monitors: if fallback { vec![primary] } else { chosen }, missing, fallback }
}

pub fn reuse_plan(open: &[&str], wanted: &[&str]) -> Vec<Option<usize>> {
    let mut taken = vec![false; open.len()];
    wanted
        .iter()
        .map(|id| {
            let at = (0..open.len()).find(|&i| !taken[i] && open[i].eq_ignore_ascii_case(id))?;
            taken[at] = true;
            Some(at)
        })
        .collect()
}

#[cfg(test)]
pub fn window_bounds(rect: RECT, dpi: u32, max_w: f32, max_h: f32) -> (f32, (i32, i32, i32, i32)) {
    window_bounds_scaled(rect, dpi, 1.0, max_w, max_h)
}

pub fn window_bounds_scaled(rect: RECT, dpi: u32, hud_scale: f32, max_w: f32, max_h: f32) -> (f32, (i32, i32, i32, i32)) {
    let scale = dpi_scale(dpi) * hud_scale;
    let w = (max_w * scale).ceil() as i32;
    let h = (max_h * scale).ceil() as i32;
    (scale, (rect.left + (rect.right - rect.left - w) / 2, rect.top, w, h))
}

pub fn sort_monitors(monitors: &mut [Monitor]) {
    monitors.sort_by(|a, b| (!a.primary, a.rect.left, a.rect.top, &a.id).cmp(&(!b.primary, b.rect.left, b.rect.top, &b.id)));
}

pub fn format_label(m: &Monitor) -> String {
    let name = match m.name.trim() {
        "" => tr("Màn hình", "Display"),
        name => name,
    };
    if m.primary {
        format!("{name} · {}×{} ({})", m.width(), m.height(), tr("chính", "primary"))
    } else {
        format!("{name} · {}×{}", m.width(), m.height())
    }
}

fn pick_name(ccd_friendly: Option<&str>, gdi_desc: &str, device: &str) -> String {
    let friendly = ccd_friendly.unwrap_or_default().trim();
    let described = gdi_desc.trim();
    let bare = device.strip_prefix(r"\\.\").unwrap_or(device);
    let specific = if GENERIC_NAMES.contains(&described) { "" } else { described };
    [friendly, specific, described, bare].into_iter().find(|name| !name.is_empty()).unwrap_or_else(|| tr("Màn hình", "Display")).to_string()
}

fn wide_text(raw: &[u16]) -> String {
    let end = raw.iter().position(|c| *c == 0).unwrap_or(raw.len());
    String::from_utf16_lossy(&raw[..end])
}

#[allow(dead_code)]
mod ccd {
    use windows::Win32::Foundation::LUID;

    pub const QDC_ONLY_ACTIVE_PATHS: u32 = 2;
    pub const GET_SOURCE_NAME: u32 = 1;
    pub const GET_TARGET_NAME: u32 = 2;
    pub const GET_SDR_WHITE_LEVEL: u32 = 11;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct PathSourceInfo {
        pub adapter_id: LUID,
        pub id: u32,
        pub mode_info_idx: u32,
        pub status_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct PathTargetInfo {
        pub adapter_id: LUID,
        pub id: u32,
        pub mode_info_idx: u32,
        pub output_technology: u32,
        pub rotation: u32,
        pub scaling: u32,
        pub refresh_rate: [u32; 2],
        pub scan_line_ordering: u32,
        pub target_available: i32,
        pub status_flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct PathInfo {
        pub source: PathSourceInfo,
        pub target: PathTargetInfo,
        pub flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct ModeInfo {
        pub info_type: u32,
        pub id: u32,
        pub adapter_id: LUID,
        pub mode: [u64; 6],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DeviceInfoHeader {
        pub kind: u32,
        pub size: u32,
        pub adapter_id: LUID,
        pub id: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SourceDeviceName {
        pub header: DeviceInfoHeader,
        pub gdi_device_name: [u16; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct TargetDeviceName {
        pub header: DeviceInfoHeader,
        pub flags: u32,
        pub output_technology: u32,
        pub edid_manufacture_id: u16,
        pub edid_product_code_id: u16,
        pub connector_instance: u32,
        pub friendly_name: [u16; 64],
        pub device_path: [u16; 128],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SdrWhiteLevel {
        pub header: DeviceInfoHeader,
        pub level: u32,
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn GetDisplayConfigBufferSizes(flags: u32, path_count: *mut u32, mode_count: *mut u32) -> u32;
        pub fn QueryDisplayConfig(flags: u32, path_count: *mut u32, paths: *mut PathInfo, mode_count: *mut u32, modes: *mut ModeInfo, topology: *mut u32) -> u32;
        pub fn DisplayConfigGetDeviceInfo(request: *mut DeviceInfoHeader) -> i32;
    }

    pub fn source_name(source: &PathSourceInfo) -> Option<SourceDeviceName> {
        let header = DeviceInfoHeader { kind: GET_SOURCE_NAME, size: size_of::<SourceDeviceName>() as u32, adapter_id: source.adapter_id, id: source.id };
        let mut request = SourceDeviceName { header, gdi_device_name: [0; 32] };
        (unsafe { DisplayConfigGetDeviceInfo((&raw mut request).cast()) } == 0).then_some(request)
    }

    pub fn sdr_white_level(target: &PathTargetInfo) -> Option<u32> {
        let header = DeviceInfoHeader { kind: GET_SDR_WHITE_LEVEL, size: size_of::<SdrWhiteLevel>() as u32, adapter_id: target.adapter_id, id: target.id };
        let mut request = SdrWhiteLevel { header, level: 0 };
        (unsafe { DisplayConfigGetDeviceInfo((&raw mut request).cast()) } == 0).then_some(request.level)
    }

    pub fn target_name(target: &PathTargetInfo) -> Option<TargetDeviceName> {
        let header = DeviceInfoHeader { kind: GET_TARGET_NAME, size: size_of::<TargetDeviceName>() as u32, adapter_id: target.adapter_id, id: target.id };
        let mut request = TargetDeviceName {
            header,
            flags: 0,
            output_technology: 0,
            edid_manufacture_id: 0,
            edid_product_code_id: 0,
            connector_instance: 0,
            friendly_name: [0; 64],
            device_path: [0; 128],
        };
        (unsafe { DisplayConfigGetDeviceInfo((&raw mut request).cast()) } == 0).then_some(request)
    }
}

const SDR_WHITE_UNIT: f32 = 1000.0;

fn white_scale(level: Option<u32>) -> f32 {
    level.filter(|l| *l > 0).map_or(1.0, |l| l as f32 / SDR_WHITE_UNIT)
}

pub fn sdr_white(device: &[u16; 32]) -> f32 {
    let device = wide_text(device);
    let on_device = |path: &ccd::PathInfo| ccd::source_name(&path.source).is_some_and(|s| wide_text(&s.gdi_device_name).eq_ignore_ascii_case(&device));
    white_scale(active_paths().iter().filter(|path| on_device(path)).find_map(|path| ccd::sdr_white_level(&path.target)))
}

struct ConfiguredTarget {
    device: String,
    friendly: String,
    path: String,
    refresh_hz: Option<f32>,
}

fn refresh_hz([num, den]: [u32; 2]) -> Option<f32> {
    if num == 0 || den == 0 {
        return None;
    }
    let hz = (num as f64 / den as f64) as f32;
    (24.0..=1000.0).contains(&hz).then_some(hz)
}

const TOPOLOGY_RACE_TRIES: usize = 3;

fn active_paths() -> Vec<ccd::PathInfo> {
    for _ in 0..TOPOLOGY_RACE_TRIES {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        if unsafe { ccd::GetDisplayConfigBufferSizes(ccd::QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) } != ERROR_SUCCESS.0 {
            break;
        }
        let mut paths = vec![ccd::PathInfo::default(); path_count as usize];
        let mut modes = vec![ccd::ModeInfo::default(); mode_count as usize];
        let answer = unsafe { ccd::QueryDisplayConfig(ccd::QDC_ONLY_ACTIVE_PATHS, &mut path_count, paths.as_mut_ptr(), &mut mode_count, modes.as_mut_ptr(), std::ptr::null_mut()) };
        if answer == ERROR_SUCCESS.0 {
            paths.truncate(path_count as usize);
            return paths;
        }
        if answer != ERROR_INSUFFICIENT_BUFFER.0 {
            break;
        }
    }
    Vec::new()
}

fn configured_targets() -> Vec<ConfiguredTarget> {
    active_paths()
        .iter()
        .filter_map(|path| {
            let source = ccd::source_name(&path.source)?;
            let target = ccd::target_name(&path.target)?;
            Some(ConfiguredTarget { device: wide_text(&source.gdi_device_name), friendly: wide_text(&target.friendly_name), path: wide_text(&target.device_path), refresh_hz: refresh_hz(path.target.refresh_rate) })
        })
        .collect()
}

fn attached_display(device: &[u16; 32]) -> (String, String) {
    let mut first = None;
    for i in 0.. {
        let mut dd = DISPLAY_DEVICEW { cb: size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
        if !unsafe { EnumDisplayDevicesW(PCWSTR(device.as_ptr()), i, &mut dd, EDD_GET_DEVICE_INTERFACE_NAME) }.as_bool() {
            break;
        }
        let found = (wide_text(&dd.DeviceID), wide_text(&dd.DeviceString));
        if found.0.is_empty() {
            continue;
        }
        if (dd.StateFlags & DISPLAY_DEVICE_ACTIVE).0 != 0 {
            return found;
        }
        first.get_or_insert(found);
    }
    first.unwrap_or_default()
}

fn read_monitor(handle: HMONITOR, targets: &[ConfiguredTarget]) -> Option<Monitor> {
    let mut info = MONITORINFOEXW { monitorInfo: MONITORINFO { cbSize: size_of::<MONITORINFOEXW>() as u32, ..Default::default() }, ..Default::default() };
    if !unsafe { GetMonitorInfoW(handle, (&raw mut info).cast()) }.as_bool() {
        return None;
    }
    let (mut dpi, mut dpi_y) = (BASE_DPI, BASE_DPI);
    let _ = unsafe { GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) };
    let device = wide_text(&info.szDevice);
    let (interface, description) = attached_display(&info.szDevice);
    let target = targets
        .iter()
        .find(|t| !interface.is_empty() && t.path.eq_ignore_ascii_case(&interface))
        .or_else(|| targets.iter().find(|t| t.device.eq_ignore_ascii_case(&device)));
    let name = pick_name(target.map(|t| t.friendly.as_str()), &description, &device);
    let id = if interface.is_empty() { target.map_or_else(String::new, |t| t.path.clone()) } else { interface };
    Some(Monitor { id, device, name, rect: info.monitorInfo.rcMonitor, dpi, primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0, refresh_hz: target.and_then(|t| t.refresh_hz) })
}

unsafe extern "system" fn collect_handle(handle: HMONITOR, _: HDC, _: *mut RECT, handles: LPARAM) -> BOOL {
    (*(handles.0 as *mut Vec<HMONITOR>)).push(handle);
    true.into()
}

pub fn enumerate() -> Vec<Monitor> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(collect_handle), LPARAM(&raw mut handles as isize)) };
    let targets = configured_targets();
    let mut monitors: Vec<Monitor> = handles.into_iter().filter_map(|h| read_monitor(h, &targets)).collect();
    sort_monitors(&mut monitors);
    monitors
}

pub fn handle_rect(handle: HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool().then_some(info.rcMonitor)
}

pub fn under_cursor(monitors: &[Monitor]) -> Option<&Monitor> {
    let mut at = POINT::default();
    unsafe { GetCursorPos(&mut at) }.ok()?;
    let rect = handle_rect(unsafe { MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST) })?;
    monitors.iter().find(|m| m.rect == rect)
}

pub fn under_window(monitors: &[Monitor], hwnd: HWND) -> Option<&Monitor> {
    let rect = handle_rect(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })?;
    monitors.iter().find(|m| m.rect == rect)
}

pub fn primary_fallback() -> Monitor {
    let handle = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    read_monitor(handle, &[]).unwrap_or_else(|| Monitor { id: String::new(), device: String::new(), name: String::new(), rect: RECT::default(), dpi: BASE_DPI, primary: true, refresh_hz: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT_ID: &str = r"\\?\DISPLAY#ACR0B0E#5&1a2b3c&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
    const MAIN_ID: &str = r"\\?\DISPLAY#DELA1B2#5&9f8e7d&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    fn main_monitor() -> Monitor {
        Monitor { id: MAIN_ID.into(), device: r"\\.\DISPLAY1".into(), name: "AW3225QF".into(), rect: rect(0, 0, 3840, 2160), dpi: 144, primary: true, refresh_hz: Some(240.0) }
    }

    fn left_monitor() -> Monitor {
        Monitor { id: LEFT_ID.into(), device: r"\\.\DISPLAY5".into(), name: "XF273U W2".into(), rect: rect(-2560, 313, 0, 1753), dpi: 96, primary: false, refresh_hz: None }
    }

    fn selected(ids: &[&str]) -> Choice {
        Choice::Selected(ids.iter().map(|id| id.to_string()).collect())
    }

    #[test]
    fn a_choice_is_primary_unless_it_says_all_or_names_monitors() {
        assert_eq!(Choice::default(), Choice::Primary);
        for raw in ["", "  ", "primary", " PRIMARY ", "|", " | | "] {
            assert_eq!(Choice::parse(raw), Choice::Primary, "{raw:?}");
        }
        for raw in ["all", " ALL ", "All"] {
            assert_eq!(Choice::parse(raw), Choice::All, "{raw:?}");
        }
        assert!(!Choice::Primary.contains(MAIN_ID) && !Choice::All.contains(MAIN_ID), "only picked monitors are ticked");
    }

    #[test]
    fn one_saved_monitor_reads_and_writes_as_it_did_before_several_could_be_picked() {
        assert_eq!(Choice::parse(&format!(" {LEFT_ID} ")), selected(&[LEFT_ID]));
        assert_eq!(selected(&[LEFT_ID]).as_setting().as_deref(), Some(LEFT_ID));
    }

    #[test]
    fn several_saved_monitors_keep_their_order_and_lose_blanks_and_repeats() {
        let raw = format!("{LEFT_ID} || {MAIN_ID}|{}| ", LEFT_ID.to_ascii_lowercase());
        assert_eq!(Choice::parse(&raw), selected(&[LEFT_ID, MAIN_ID]));
        assert_eq!(selected(&[LEFT_ID, MAIN_ID]).as_setting(), Some(format!("{LEFT_ID}|{MAIN_ID}")));
    }

    #[test]
    fn listed_ids_lose_blanks_and_repeats_but_are_never_split() {
        let lower = LEFT_ID.to_ascii_lowercase();
        assert_eq!(Choice::from_ids([" ", LEFT_ID, "", MAIN_ID, &lower].into_iter()), selected(&[LEFT_ID, MAIN_ID]));
        assert_eq!(Choice::from_ids([" a|b ", "all"].into_iter()), selected(&["a|b", "all"]));
        assert_eq!(Choice::from_ids(["", "  "].into_iter()), Choice::Primary);
        assert_eq!(Choice::from_ids(std::iter::empty()), Choice::Primary);
    }

    #[test]
    fn a_written_choice_stays_on_one_line_and_never_splits_an_id() {
        assert_eq!((Choice::Primary.as_setting(), Choice::All.as_setting()), (None, Some("all".to_string())));
        assert_eq!(selected(&["a\r\nglass=0", " b|c ", "BC", "\r\n", ""]).as_setting().as_deref(), Some("aglass=0|bc"));
        assert_eq!(selected(&["", " | "]).as_setting(), None);
        for choice in [Choice::Primary, Choice::All, selected(&[MAIN_ID]), selected(&[MAIN_ID, LEFT_ID])] {
            assert_eq!(Choice::parse(&choice.as_setting().unwrap_or_default()), choice);
        }
    }

    #[test]
    fn the_same_choice_is_recognised_whatever_the_case_and_order_of_its_ids() {
        let (main, both) = (selected(&[MAIN_ID]), selected(&[MAIN_ID, LEFT_ID]));
        assert!(Choice::Primary.same(&Choice::Primary) && Choice::All.same(&Choice::All));
        assert!(main.same(&selected(&[&MAIN_ID.to_ascii_lowercase()])));
        assert!(both.same(&selected(&[LEFT_ID, &MAIN_ID.to_ascii_uppercase()])));
        let all = [Choice::Primary, Choice::All, main, selected(&[LEFT_ID]), both];
        for (i, a) in all.iter().enumerate() {
            for (j, b) in all.iter().enumerate() {
                assert_eq!(a.same(b), i == j, "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn ticking_monitors_adds_and_removes_them_but_the_last_one_stays() {
        for start in [Choice::Primary, Choice::All] {
            assert_eq!(toggled(&start, LEFT_ID), selected(&[LEFT_ID]), "{start:?}");
        }
        let both = toggled(&selected(&[LEFT_ID]), MAIN_ID);
        assert_eq!(both, selected(&[LEFT_ID, MAIN_ID]));
        let one = toggled(&both, &LEFT_ID.to_ascii_lowercase());
        assert_eq!(one, selected(&[MAIN_ID]));
        assert_eq!(toggled(&one, MAIN_ID), one, "at least one monitor is always picked");
    }

    #[test]
    fn an_unknown_sdr_white_level_leaves_the_colours_alone() {
        assert_eq!([None, Some(0), Some(1000), Some(2500)].map(white_scale), [1.0, 1.0, 1.0, 2.5]);
        assert_eq!(size_of::<ccd::SdrWhiteLevel>(), 24);
    }

    fn shown<'a>(set: &ResolvedSet<'a>) -> Vec<&'a str> {
        set.monitors.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn without_a_choice_the_notch_follows_the_primary_wherever_it_is_listed() {
        let monitors = [left_monitor(), main_monitor()];
        assert_eq!(resolve_many(&monitors, &Choice::Primary), ResolvedSet { monitors: vec![&monitors[1]], missing: 0, fallback: false });
        let none_primary = [left_monitor()];
        assert_eq!(resolve_many(&none_primary, &Choice::Primary), ResolvedSet { monitors: vec![&none_primary[0]], missing: 0, fallback: false }, "no primary reported: the first one");
    }

    #[test]
    fn with_no_monitor_at_all_nothing_is_shown_and_every_saved_one_is_missing() {
        for (choice, missing) in [(Choice::Primary, 0), (Choice::All, 0), (selected(&[LEFT_ID, MAIN_ID]), 2)] {
            assert_eq!(resolve_many(&[], &choice), ResolvedSet { monitors: Vec::new(), missing, fallback: false }, "{choice:?}");
        }
    }

    #[test]
    fn all_displays_shows_on_every_monitor_also_left_of_the_primary() {
        let monitors = [main_monitor(), left_monitor()];
        let set = resolve_many(&monitors, &Choice::All);
        assert_eq!((shown(&set), set.missing, set.fallback), (vec![MAIN_ID, LEFT_ID], 0, false));
        assert_eq!(set.monitors[1].rect.left, -2560);
    }

    #[test]
    fn picked_monitors_are_found_whatever_the_letter_case_in_the_order_they_are_listed() {
        let monitors = [main_monitor(), left_monitor()];
        for id in [LEFT_ID.to_string(), LEFT_ID.to_ascii_lowercase(), LEFT_ID.to_ascii_uppercase()] {
            assert_eq!(resolve_many(&monitors, &selected(&[&id])), ResolvedSet { monitors: vec![&monitors[1]], missing: 0, fallback: false });
        }
        assert_eq!(shown(&resolve_many(&monitors, &selected(&[LEFT_ID, MAIN_ID]))), [MAIN_ID, LEFT_ID]);
    }

    #[test]
    fn an_unplugged_monitor_among_several_is_counted_while_the_others_stay() {
        let unplugged = [main_monitor()];
        let set = resolve_many(&unplugged, &selected(&[LEFT_ID, MAIN_ID]));
        assert_eq!((shown(&set), set.missing, set.fallback), (vec![MAIN_ID], 1, false));
    }

    #[test]
    fn with_every_picked_monitor_unplugged_the_primary_is_used_until_one_returns() {
        let choice = selected(&[LEFT_ID, "gone"]);
        let unplugged = [main_monitor()];
        let set = resolve_many(&unplugged, &choice);
        assert_eq!((shown(&set), set.missing, set.fallback), (vec![MAIN_ID], 2, true));
        let mut returned = left_monitor();
        returned.device = r"\\.\DISPLAY9".into();
        let monitors = [main_monitor(), returned];
        let set = resolve_many(&monitors, &choice);
        assert_eq!((shown(&set), set.missing, set.fallback), (vec![LEFT_ID], 1, false), "back under another display number");
    }

    #[test]
    fn open_windows_are_kept_for_monitors_that_stay_and_each_is_used_once() {
        assert_eq!(reuse_plan(&["a", "b"], &["B", "c", "A"]), [Some(1), None, Some(0)]);
        assert_eq!(reuse_plan(&["a", "b"], &["b"]), [Some(1)], "the window of a is left over");
        assert_eq!(reuse_plan(&[], &["a"]), [None]);
        assert_eq!(reuse_plan(&["", ""], &["", "", ""]), [Some(0), Some(1), None], "monitors without an id never share a window");
    }

    #[test]
    fn the_window_is_centred_at_the_top_of_a_monitor_left_of_or_above_the_primary() {
        assert_eq!(window_bounds(rect(0, 0, 1920, 1080), 96, 640.0, 300.0), (1.0, (640, 0, 640, 300)));
        assert_eq!(window_bounds(rect(-2560, 313, 0, 1753), 96, 640.0, 300.0), (1.0, (-1600, 313, 640, 300)));
        assert_eq!(window_bounds(rect(-3200, 391, 0, 2191), 120, 640.0, 300.0), (1.25, (-2000, 391, 800, 375)));
        assert_eq!(window_bounds(rect(0, -1080, 1920, 0), 144, 640.0, 300.0), (1.5, (480, -1080, 960, 450)));
        assert_eq!(window_bounds(rect(0, 0, 1920, 1080), 0, 640.0, 300.0).0, 1.0, "unknown DPI");
        assert_eq!(window_bounds(rect(0, 0, 1920, 1080), 120, 640.1, 300.1).1, (559, 0, 801, 376), "sizes round up");
    }

    #[test]
    fn a_larger_hud_grows_the_window_and_keeps_it_centred_at_the_top() {
        let primary = |hud: f32| window_bounds_scaled(rect(0, 0, 1920, 1080), 96, hud, 820.0, 330.0);
        assert_eq!(primary(1.0), (1.0, (550, 0, 820, 330)));
        assert_eq!(primary(1.25), (1.25, (447, 0, 1025, 413)));
        assert_eq!(primary(1.5), (1.5, (345, 0, 1230, 495)));
        let left = |hud: f32| window_bounds_scaled(rect(-2560, 313, 0, 1753), 144, hud, 820.0, 330.0);
        assert_eq!(left(1.0), (1.5, (-1895, 313, 1230, 495)));
        assert_eq!(left(1.25), (1.875, (-2049, 313, 1538, 619)), "on top of the scale of the monitor");
        assert_eq!(left(1.5), (2.25, (-2203, 313, 1845, 743)));
        assert_eq!(primary(1.0), window_bounds(rect(0, 0, 1920, 1080), 96, 820.0, 330.0));
    }

    #[test]
    fn monitors_are_listed_primary_first_then_left_to_right_and_top_to_bottom() {
        let at = |id: &str, left: i32, top: i32, primary: bool| Monitor { id: id.into(), rect: rect(left, top, left + 100, top + 100), primary, ..left_monitor() };
        let mut monitors = vec![at("right", 1920, 0, false), at("b", -100, 50, false), at("main", 0, 0, true), at("a", -100, 50, false), at("above", -100, -50, false)];
        sort_monitors(&mut monitors);
        assert_eq!(monitors.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["main", "above", "a", "b", "right"]);
    }

    #[test]
    fn a_label_tells_the_name_the_size_and_which_one_is_primary() {
        assert_eq!(main_monitor().label(), "AW3225QF · 3840×2160 (chính)");
        assert_eq!(left_monitor().label(), "XF273U W2 · 2560×1440");
        assert_eq!(Monitor { name: "  ".into(), ..left_monitor() }.label(), "Màn hình · 2560×1440");
        assert_eq!((main_monitor().scale_percent(), left_monitor().scale_percent()), (150, 100));
        assert_eq!(Monitor { dpi: 0, ..left_monitor() }.scale(), 1.0);
    }

    #[test]
    fn the_name_from_the_monitor_itself_wins_over_generic_driver_names() {
        let device = r"\\.\DISPLAY5";
        assert_eq!(pick_name(Some(" XF273U W2 "), "Generic PnP Monitor", device), "XF273U W2");
        assert_eq!(pick_name(Some(" "), "Dell U2720Q", device), "Dell U2720Q");
        assert_eq!(pick_name(None, " Generic PnP Monitor ", device), "Generic PnP Monitor", "better than a display number");
        assert_eq!(pick_name(None, "Generic Non-PnP Monitor", device), "Generic Non-PnP Monitor");
        assert_eq!(pick_name(None, "", device), "DISPLAY5");
        assert_eq!(pick_name(None, "", ""), "Màn hình");
    }

    #[test]
    fn the_refresh_rate_is_read_only_when_it_is_a_real_one() {
        assert_eq!(refresh_hz([240, 1]), Some(240.0));
        assert!(refresh_hz([239_760, 1000]).is_some_and(|hz| (hz - 239.76).abs() < 1e-3));
        assert_eq!((refresh_hz([24, 1]), refresh_hz([1000, 1])), (Some(24.0), Some(1000.0)));
        for unusable in [[0, 1], [60, 0], [0, 0], [23, 1], [1001, 1]] {
            assert_eq!(refresh_hz(unusable), None, "{unusable:?}");
        }
        assert_eq!(main_monitor().refresh_period_s(), Some(1.0 / 240.0));
        assert_eq!(left_monitor().refresh_period_s(), None);
    }

    #[test]
    fn display_config_structs_have_the_sizes_windows_expects() {
        assert_eq!(size_of::<ccd::PathSourceInfo>(), 20);
        assert_eq!(size_of::<ccd::PathTargetInfo>(), 48);
        assert_eq!(size_of::<ccd::PathInfo>(), 72);
        assert_eq!((size_of::<ccd::ModeInfo>(), align_of::<ccd::ModeInfo>()), (64, 8));
        assert_eq!(size_of::<ccd::DeviceInfoHeader>(), 20);
        assert_eq!(size_of::<ccd::SourceDeviceName>(), 84);
        assert_eq!(size_of::<ccd::TargetDeviceName>(), 420);
        assert_eq!(std::mem::offset_of!(ccd::TargetDeviceName, friendly_name), 36);
        assert_eq!(std::mem::offset_of!(ccd::TargetDeviceName, device_path), 164);
    }

    #[test]
    fn this_pc_lists_its_monitors_with_ids_that_last() {
        let monitors = enumerate();
        assert!(!monitors.is_empty());
        for m in &monitors {
            println!("{} | {} | {} | {}% | {:?}", m.label(), m.device, m.id, m.scale_percent(), m.rect);
            assert!(!m.id.is_empty() && !m.id.starts_with(r"\\.\"), "{m:?}");
            assert!(m.width() > 0 && m.height() > 0 && m.dpi > 0, "{m:?}");
            assert!(m.refresh_hz.is_none_or(|hz| (24.0..=1000.0).contains(&hz)), "{m:?}");
        }
        assert!(monitors[0].primary);
        assert_eq!(primary_fallback().rect, monitors[0].rect);
        assert_eq!(enumerate(), monitors, "asking again gives the same ids");
    }
}
