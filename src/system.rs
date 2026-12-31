use std::path::{Path, PathBuf};
use crate::jsonedit::{self, J};
use crate::weather::Place;
use windows::core::{s, w, GUID, PCWSTR};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::*;
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};

const WEEKDAYS_EN: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

pub fn now_stamp() -> u64 {
    let t = unsafe { GetLocalTime() };
    crate::todo::stamp(t.wYear as u32 * 10_000 + t.wMonth as u32 * 100 + t.wDay as u32, t.wHour as u32, t.wMinute as u32)
}

pub fn utc_offset_min() -> i64 {
    let (local, utc) = unsafe { (GetLocalTime(), GetSystemTime()) };
    let total = |t: SYSTEMTIME| crate::todo::minutes(crate::todo::stamp(t.wYear as u32 * 10_000 + t.wMonth as u32 * 100 + t.wDay as u32, t.wHour as u32, t.wMinute as u32));
    total(local) - total(utc)
}

pub fn today() -> u32 {
    let t = unsafe { GetLocalTime() };
    t.wYear as u32 * 10_000 + t.wMonth as u32 * 100 + t.wDay as u32
}

fn date_text(sunday_first: u32, day: u32, month: u32) -> String {
    use crate::i18n::{day_month, fill, lang, tr, Lang};
    let name = if lang() == Lang::En { WEEKDAYS_EN[sunday_first as usize % 7] } else { crate::calendar::weekday_short(sunday_first + 6) };
    fill(tr("{0}, {1}", "{0}, {1}"), &[&name, &day_month(day, month)])
}

pub fn clock() -> (String, String) {
    let t = unsafe { GetLocalTime() };
    (format!("{:02}:{:02}", t.wHour, t.wMinute), date_text(t.wDayOfWeek as u32, t.wDay as u32, t.wMonth as u32))
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
    pub saver: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PowerEvent {
    Plugged,
    Unplugged,
    SaverOn,
    SaverOff,
    Low,
    Critical,
    Full,
}

const LOW: u8 = 20;
const CRITICAL: u8 = 10;

pub fn power_events(old: Battery, new: Battery) -> Vec<PowerEvent> {
    let mut out = Vec::new();
    if old.charging != new.charging {
        out.push(if new.charging { PowerEvent::Plugged } else { PowerEvent::Unplugged });
    }
    if old.saver != new.saver {
        out.push(if new.saver { PowerEvent::SaverOn } else { PowerEvent::SaverOff });
    }
    if !new.charging {
        if old.percent > CRITICAL && new.percent <= CRITICAL {
            out.push(PowerEvent::Critical);
        } else if old.percent > LOW && new.percent <= LOW {
            out.push(PowerEvent::Low);
        }
    }
    if new.charging && new.percent == 100 && old.percent < 100 {
        out.push(PowerEvent::Full);
    }
    out
}

fn effective_overlay() -> Option<GUID> {
    type Get = unsafe extern "system" fn(*mut GUID) -> i32;
    static GET: std::sync::OnceLock<Option<Get>> = std::sync::OnceLock::new();
    let get = (*GET.get_or_init(|| unsafe {
        let lib = LoadLibraryW(w!("powrprof.dll")).ok()?;
        GetProcAddress(lib, s!("PowerGetEffectiveOverlayScheme")).map(|p| std::mem::transmute::<_, Get>(p))
    }))?;
    let mut guid = GUID::zeroed();
    (unsafe { get(&mut guid) } == 0).then_some(guid)
}

/// Sets one `WINDOWCOMPOSITIONATTRIB` value on a window through user32's `SetWindowCompositionAttribute`; true when Windows took it.
pub fn set_composition_attribute<T>(hwnd: windows::Win32::Foundation::HWND, attr: u32, value: &mut T) -> bool {
    #[repr(C)]
    struct Data { attr: u32, data: *mut core::ffi::c_void, size: usize }
    type Set = unsafe extern "system" fn(windows::Win32::Foundation::HWND, *mut Data) -> i32;
    static SET: std::sync::OnceLock<Option<Set>> = std::sync::OnceLock::new();
    let Some(set) = *SET.get_or_init(|| unsafe {
        let lib = windows::Win32::System::LibraryLoader::GetModuleHandleW(w!("user32.dll")).ok()?;
        GetProcAddress(lib, s!("SetWindowCompositionAttribute")).map(|p| std::mem::transmute::<_, Set>(p))
    }) else {
        return false;
    };
    unsafe { set(hwnd, &mut Data { attr, data: value as *mut T as _, size: size_of::<T>() }) != 0 }
}

const BEST_EFFICIENCY: GUID = GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a);

fn saver_on(status_flag: u8, overlay: Option<GUID>) -> bool {
    status_flag == 1 || overlay == Some(BEST_EFFICIENCY)
}

pub fn battery() -> Option<Battery> {
    let mut s = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut s) }.is_err() || s.BatteryLifePercent == 255 || s.BatteryFlag & 128 != 0 {
        return None;
    }
    Some(Battery { percent: s.BatteryLifePercent.min(100), charging: s.ACLineStatus == 1, saver: saver_on(s.SystemStatusFlag, effective_overlay()) })
}

pub fn spawn<T: Send + 'static>(name: &str, f: impl FnOnce() -> T + Send + 'static) -> std::thread::JoinHandle<T> {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("a thread")
}

const BATTERY_REFRESH: std::time::Duration = std::time::Duration::from_secs(30);

type BatteryCache =(std::sync::Arc<std::sync::Mutex<Option<Battery>>>, std::thread::Thread);
static BATTERY: std::sync::OnceLock<BatteryCache> = std::sync::OnceLock::new();

pub fn battery_cached() -> Option<Battery> {
    let (cell, _) = BATTERY.get_or_init(|| {
        let cell = std::sync::Arc::new(std::sync::Mutex::new(battery()));
        let mine = cell.clone();
        let thread = crate::system::spawn("battery", move || loop {
            std::thread::park_timeout(BATTERY_REFRESH);
            let now = battery();
            if let Ok(mut b) = mine.lock() {
                *b = now;
            }
        })
        .thread()
        .clone();
        (cell, thread)
    });
    cell.lock().map_or(None, |b| *b)
}

pub fn battery_changed() {
    if let Some((_, thread)) = BATTERY.get() {
        thread.unpark();
    }
}

const SETTINGS_FILE: &str = "settings.json";
const LEGACY_SETTINGS_FILE: &str = "settings.txt";
const SETTINGS_VERSION: u32 = 1;

fn settings_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("APPDATA")?).join("PuwNotch").join(SETTINGS_FILE))
}

const LOG_MAX: u64 = 64 * 1024;

fn log_path() -> Option<PathBuf> {
    settings_path().map(|p| p.with_file_name("notch.log"))
}

fn log_header() -> String {
    format!("PUW Notch v{}", env!("CARGO_PKG_VERSION"))
}

pub fn log_open() {
    if let Some(p) = log_path() {
        let _ = std::fs::remove_file(p);
    }
}

pub fn log(line: &str) {
    use std::io::Write;
    if cfg!(test) {
        return;
    }
    let Some(p) = log_path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let fresh = std::fs::metadata(&p).map_or(true, |m| m.len() > LOG_MAX);
    let file = std::fs::OpenOptions::new().create(true).write(true).append(!fresh).truncate(fresh).open(&p);
    let t = unsafe { GetLocalTime() };
    if let Ok(mut f) = file {
        if fresh {
            let _ = writeln!(f, "{}", log_header());
        }
        let _ = writeln!(f, "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {line}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds);
    }
}

pub fn us_measurement() -> bool {
    let mut value = [0u16; 8];
    let mut bytes = std::mem::size_of_val(&value) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Control Panel\\International"), w!("iMeasure"), RRF_RT_REG_SZ, None, Some(value.as_mut_ptr().cast()), Some(&mut bytes))
    };
    r == ERROR_SUCCESS && value[0] == u16::from(b'1')
}

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub minimal: bool,
    pub lang: crate::i18n::Lang,
    pub robot: bool,
    pub volume_keys: bool,
    pub style: crate::notch::Style,
    pub hud_size: crate::notch::HudSize,
    pub approve: bool,
    pub place: Option<Place>,
    pub unit: Option<crate::weather::Unit>,
    pub notes_cleared: i64,
    pub pages: u16,
    pub nav_always: bool,
    pub nav_labels: bool,
    pub sun_view: bool,
    pub activity: bool,
    pub open_apps: bool,
    pub share_localsend: bool,
    pub share_wireferry: bool,
    pub glass: bool,
    pub glass_style: crate::notch::GlassStyle,
    pub theme: crate::notch::Theme,
    pub glass_tint: u8,
    pub glass_blur: u8,
    pub monitor: crate::monitor::Choice,
    pub stay_over: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { minimal: false, lang: crate::i18n::Lang::Vi, robot: true, volume_keys: false, style: crate::notch::Style::Ears, hud_size: crate::notch::HudSize::Normal, approve: true, place: None, unit: None, notes_cleared: 0, pages: ALL_PAGES, nav_always: false, nav_labels: true, sun_view: false, activity: false, open_apps: false, share_localsend: true, share_wireferry: true, glass: true, glass_style: crate::notch::GlassStyle::Raised, theme: crate::notch::Theme::System, glass_tint: crate::render::DEFAULT_GLASS_TINT, glass_blur: crate::render::DEFAULT_GLASS_BLUR, monitor: crate::monitor::Choice::Primary, stay_over: Vec::new() }
    }
}

const ALL_PAGES: u16 = 0x3FF;
const TASK_PAGE: u16 = 1 << 8;
const LOCALSEND_PAGE: u16 = 1 << 9;

fn parse_settings(text: &str) -> Settings {
    let mut s = Settings::default();
    let mut knows_task_page = false;
    let mut knows_localsend_page = false;
    for line in text.lines() {
        match line.trim() {
            "minimal=1" => s.minimal = true,
            "robot=0" => s.robot = false,
            "volkeys=1" => s.volume_keys = true,
            "approve=0" => s.approve = false,
            "activity=1" => s.activity = true,
            "glass=0" => s.glass = false,
            "flatglass=1" => s.glass_style = crate::notch::GlassStyle::Flat,
            "pages9=1" => knows_task_page = true,
            "pages10=1" => {
                knows_task_page = true;
                knows_localsend_page = true;
            }
            other => {
                if let Some(tag) = other.strip_prefix("lang=") {
                    s.lang = crate::i18n::Lang::from_tag(tag.trim()).unwrap_or_default();
                } else if let Some(gs) = other.strip_prefix("glassstyle=") {
                    s.glass_style = crate::notch::GlassStyle::from_tag(gs.trim()).unwrap_or_default();
                } else if let Some(theme) = other.strip_prefix("theme=") {
                    s.theme = crate::notch::Theme::from_tag(theme).unwrap_or_default();
                } else if let Some(tint) = other.strip_prefix("glasstint=") {
                    if let Ok(v) = tint.trim().parse::<u8>() {
                        s.glass_tint = v.min(100);
                    }
                } else if let Some(blur) = other.strip_prefix("glassblur=") {
                    if let Ok(v) = blur.trim().parse::<u8>() {
                        s.glass_blur = v.min(100);
                    }
                } else if let Some(style) = other.strip_prefix("style=") {
                    s.style = crate::notch::Style::from_tag(style).unwrap_or_default();
                } else if let Some(place) = other.strip_prefix("city=") {
                    s.place = crate::weather::parse_place(place);
                } else if let Some(on) = other.strip_prefix("sunview=") {
                    s.sun_view = on.trim() == "1";
                } else if let Some(unit) = other.strip_prefix("unit=") {
                    s.unit = crate::weather::Unit::from_tag(unit);
                } else if let Some(mask) = other.strip_prefix("pages=") {
                    s.pages = mask.parse().ok().filter(|m: &u16| *m != 0).map_or(s.pages, |m| if m == 0b11_1111 || m == 0b111_1111 { 0b1111_1111 } else { m });
                } else if let Some(id) = other.strip_prefix("notes_cleared=") {
                    s.notes_cleared = id.parse().unwrap_or(0);
                } else if let Some(id) = other.strip_prefix("monitor=") {
                    s.monitor = crate::monitor::Choice::parse(id);
                }
            }
        }
    }
    if !knows_task_page {
        s.pages |= TASK_PAGE;
    }
    if !knows_localsend_page {
        s.pages |= LOCALSEND_PAGE;
    }
    s.pages &= ALL_PAGES;
    s
}

fn parse_settings_json(text: &str) -> Result<Settings, String> {
    let root = jsonedit::parse(text)?;
    if !matches!(root, J::Obj(_)) {
        return Err("expected an object at the top level".to_string());
    }
    let base = Settings::default();
    let flag = |key: &str, fallback: bool| root.get(key).and_then(J::bool).unwrap_or(fallback);
    let text = |key: &str| root.get(key).and_then(J::str).map(str::trim);
    let number = |key: &str| root.get(key).and_then(J::num).and_then(|n| n.parse::<i64>().ok());
    let percent = |key: &str, fallback: u8| number(key).map_or(fallback, |n| n.clamp(0, 100) as u8);
    Ok(Settings {
        minimal: flag("minimal", base.minimal),
        lang: text("lang").and_then(crate::i18n::Lang::from_tag).unwrap_or(base.lang),
        robot: flag("robot", base.robot),
        volume_keys: flag("volume_keys", base.volume_keys),
        style: text("style").and_then(crate::notch::Style::from_tag).unwrap_or(base.style),
        hud_size: text("hud_size").and_then(crate::notch::HudSize::from_tag).unwrap_or(base.hud_size),
        approve: flag("approve", base.approve),
        place: text("city").and_then(crate::weather::parse_place),
        unit: text("unit").and_then(crate::weather::Unit::from_tag),
        notes_cleared: number("notes_cleared").filter(|id| *id > 0).unwrap_or(base.notes_cleared),
        pages: number("pages").and_then(|n| u16::try_from(n).ok()).map(|mask| mask & ALL_PAGES).filter(|mask| *mask != 0).unwrap_or(base.pages),
        nav_always: flag("nav_always", base.nav_always),
        nav_labels: flag("nav_labels", base.nav_labels),
        sun_view: flag("sun_view", base.sun_view),
        activity: flag("activity", base.activity),
        open_apps: flag("open_apps", base.open_apps),
        share_localsend: flag("share_localsend", base.share_localsend),
        share_wireferry: flag("share_wireferry", base.share_wireferry),
        glass: flag("glass", base.glass),
        glass_style: text("glass_style").and_then(crate::notch::GlassStyle::from_tag).unwrap_or(base.glass_style),
        theme: text("theme").and_then(crate::notch::Theme::from_tag).unwrap_or(base.theme),
        glass_tint: percent("glass_tint", base.glass_tint),
        glass_blur: percent("glass_blur", base.glass_blur),
        monitor: if let Some(raw) = text("monitor") {
            crate::monitor::Choice::parse(raw)
        } else if let Some(items) = root.get("monitor").and_then(J::arr) {
            crate::monitor::Choice::from_ids(items.iter().filter_map(J::str))
        } else {
            base.monitor
        },
        stay_over: match root.get("stay_over") {
            Some(J::Arr(items)) => crate::screen::normalize_app_list(items.iter().filter_map(J::str)),
            Some(J::Str(raw)) => crate::screen::normalize_app_list(raw.split('|')),
            _ => base.stay_over,
        },
    })
}

fn load_legacy_settings(path: &Path) -> Settings {
    let legacy = path.with_file_name(LEGACY_SETTINGS_FILE);
    if legacy == path {
        return Settings::default();
    }
    std::fs::read_to_string(legacy).map_or_else(|_| Settings::default(), |text| parse_settings(&text))
}

fn load_settings_from(path: &Path) -> Settings {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                log(&format!("{SETTINGS_FILE} unreadable: {e}"));
            }
            return load_legacy_settings(path);
        }
    };
    match parse_settings_json(&text) {
        Ok(s) => s,
        Err(e) if text.trim_start_matches('\u{feff}').trim_start().starts_with('{') => {
            log(&format!("{SETTINGS_FILE} invalid: {e}"));
            load_legacy_settings(path)
        }
        Err(_) => parse_settings(&text),
    }
}

pub fn load_settings() -> Settings {
    settings_path().map_or_else(Settings::default, |p| load_settings_from(&p))
}

fn monitor_json(choice: &crate::monitor::Choice) -> J {
    use crate::monitor::Choice;
    let clean = match choice {
        Choice::Selected(ids) => {
            let bare: Vec<String> = ids.iter().map(|id| id.replace(['\r', '\n'], "")).collect();
            Choice::from_ids(bare.iter().map(String::as_str))
        }
        other => other.clone(),
    };
    match clean {
        Choice::Primary => J::Str("primary".into()),
        Choice::All => J::Str("all".into()),
        Choice::Selected(ids) => J::Arr(ids.into_iter().map(J::Str).collect()),
    }
}

fn format_settings_json(s: &Settings) -> String {
    let text = |value: &str| J::Str(value.to_string());
    let mut root = J::Obj(Vec::new());
    root.set("version", J::Num(SETTINGS_VERSION.to_string()));
    root.set("minimal", J::Bool(s.minimal));
    root.set("lang", text(s.lang.tag()));
    root.set("robot", J::Bool(s.robot));
    root.set("volume_keys", J::Bool(s.volume_keys));
    root.set("style", text(s.style.tag()));
    root.set("hud_size", text(s.hud_size.tag()));
    root.set("approve", J::Bool(s.approve));
    root.set("pages", J::Num(s.pages.to_string()));
    root.set("nav_always", J::Bool(s.nav_always));
    root.set("nav_labels", J::Bool(s.nav_labels));
    root.set("activity", J::Bool(s.activity));
    root.set("open_apps", J::Bool(s.open_apps));
    root.set("share_localsend", J::Bool(s.share_localsend));
    root.set("share_wireferry", J::Bool(s.share_wireferry));
    root.set("sun_view", J::Bool(s.sun_view));
    root.set("glass", J::Bool(s.glass));
    root.set("glass_style", text(s.glass_style.tag()));
    root.set("theme", text(s.theme.tag()));
    root.set("glass_tint", J::Num(s.glass_tint.min(100).to_string()));
    root.set("glass_blur", J::Num(s.glass_blur.min(100).to_string()));
    root.set("monitor", monitor_json(&s.monitor));
    if let Some(place) = &s.place {
        root.set("city", J::Str(crate::weather::place_line(place)));
    }
    if let Some(unit) = s.unit {
        root.set("unit", text(unit.tag()));
    }
    if s.notes_cleared > 0 {
        root.set("notes_cleared", J::Num(s.notes_cleared.to_string()));
    }
    let stay_over = crate::screen::normalize_app_list(s.stay_over.iter().map(String::as_str));
    if !stay_over.is_empty() {
        root.set("stay_over", J::Arr(stay_over.into_iter().map(J::Str).collect()));
    }
    jsonedit::pretty(&root)
}

fn save_settings_to(path: &Path, s: &Settings) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let content = format_settings_json(s);
    let temp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&temp, &content) {
        log(&format!("{SETTINGS_FILE} not saved: {e}"));
        let _ = std::fs::remove_file(&temp);
        return;
    }
    if std::fs::rename(&temp, path).is_err() {
        let _ = std::fs::remove_file(&temp);
        if let Err(e) = std::fs::write(path, &content) {
            log(&format!("{SETTINGS_FILE} not saved: {e}"));
        }
    }
}

pub fn save_settings(s: Settings) {
    if let Some(p) = settings_path() {
        save_settings_to(&p, &s);
    }
}

pub fn windows_light() -> bool {
    let mut value = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    let read = unsafe { RegGetValueW(HKEY_CURRENT_USER, w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"), w!("AppsUseLightTheme"), RRF_RT_REG_DWORD, None, Some((&mut value as *mut u32).cast()), Some(&mut bytes)) };
    read == ERROR_SUCCESS && value != 0
}

const RUN_KEY: PCWSTR =w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_NAME: PCWSTR = w!("PuwNotch");

fn autostart_command(exe: &std::path::Path) -> String {
    format!("\"{}\"", exe.display())
}

fn autostart_value() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut bytes = (buf.len() * 2) as u32;
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes)) };
    (r == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&buf[..(bytes as usize / 2).saturating_sub(1)]))
}

const TASK_NAME: &str = "PuwNotch";

fn task_file() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("System32\\Tasks").join(TASK_NAME)
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn is_uiaccess() -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::{GetTokenInformation, TokenUIAccess, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut value = 0u32;
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenUIAccess, Some((&mut value as *mut u32).cast()), size_of::<u32>() as u32, &mut len).is_ok();
        let _ = CloseHandle(token);
        ok && value != 0
    }
}

fn task_xml(exe: &std::path::Path, user: &str, uiaccess: bool) -> String {
    let user = xml_escape(user);
    let dir = xml_escape(&exe.parent().map_or(String::new(), |d| d.display().to_string()));
    let quoted = xml_escape(&autostart_command(exe));
    let exec = if uiaccess {
        let explorer = PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("explorer.exe");
        let command = xml_escape(&explorer.display().to_string());
        format!("<Command>{command}</Command><Arguments>{quoted}</Arguments><WorkingDirectory>{dir}</WorkingDirectory>")
    } else {
        format!("<Command>{quoted}</Command><WorkingDirectory>{dir}</WorkingDirectory>")
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId><Delay>PT15S</Delay></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author"><Exec>{exec}</Exec></Actions>
</Task>
"#
    )
}

fn schtasks_as_admin(args: &str) -> bool {
    let params: Vec<u16> = args.encode_utf16().chain([0]).collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: w!("schtasks.exe"),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    unsafe {
        if ShellExecuteExW(&mut info).is_err() || info.hProcess.is_invalid() {
            return false;
        }
        WaitForSingleObject(info.hProcess, 30_000);
        let mut code = 1;
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
        code == 0
    }
}

pub fn autostart_enabled() -> bool {
    if task_file().exists() {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    autostart_value().is_some_and(|v| v.eq_ignore_ascii_case(&autostart_command(&exe)))
}

pub fn refresh_autostart() {
    if autostart_value().is_some() && !autostart_enabled() {
        set_run_entry(true);
    }
}

fn set_run_entry(on: bool) {
    unsafe {
        if !on {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME);
            return;
        }
        let Ok(exe) = std::env::current_exe() else { return };
        let value: Vec<u16> = autostart_command(&exe).encode_utf16().chain([0]).collect();
        let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, REG_SZ.0, Some(value.as_ptr().cast()), (value.len() * 2) as u32);
    }
}

pub fn set_autostart(on: bool, on_done: impl FnOnce() + Send + 'static) {
    if !on {
        set_run_entry(false);
        if task_file().exists() {
            spawn("autostart", move || {
                let _ = schtasks_as_admin(&format!("/delete /tn {TASK_NAME} /f"));
                on_done();
            });
        } else {
            on_done();
        }
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        on_done();
        return;
    };
    spawn("autostart", move || {
        let user = format!("{}\\{}", std::env::var("USERDOMAIN").unwrap_or_default(), std::env::var("USERNAME").unwrap_or_default());
        let file = std::env::temp_dir().join("puw_notch_task.xml");
        let utf16: Vec<u8> = [0xFEFFu16].into_iter().chain(task_xml(&exe, &user, is_uiaccess()).encode_utf16()).flat_map(u16::to_le_bytes).collect();
        let made = std::fs::write(&file, utf16).is_ok() && schtasks_as_admin(&format!("/create /tn {TASK_NAME} /xml \"{}\" /f", file.display()));
        let _ = std::fs::remove_file(&file);
        log(&format!("autostart task {}", if made { "created" } else { "not created" }));
        if made {
            set_run_entry(false);
        }
        on_done();
    });
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "timing: prints how long the power status calls take (they run on the UI thread)"]
    fn power_call_times() {
        let t = |name: &str, f: &dyn Fn()| {
            let (n, t0) = (200, std::time::Instant::now());
            let mut worst = 0.0f64;
            for _ in 0..n {
                let t1 = std::time::Instant::now();
                f();
                worst = worst.max(t1.elapsed().as_secs_f64() * 1000.0);
            }
            println!("{name}: avg {:.2} ms, worst {worst:.2} ms", t0.elapsed().as_secs_f64() * 1000.0 / n as f64);
        };
        t("GetSystemPowerStatus", &|| { let mut s = SYSTEM_POWER_STATUS::default(); let _ = unsafe { GetSystemPowerStatus(&mut s) }; });
        t("effective_overlay", &|| { let _ = effective_overlay(); });
        t("battery()", &|| { let _ = battery(); });
    }

    use super::*;

    fn b(percent: u8, charging: bool, saver: bool) -> Battery {
        Battery { percent, charging, saver }
    }

    #[test]
    fn autostart_command_quotes_the_path() {
        assert_eq!(autostart_command(std::path::Path::new(r"C:\Users\A B\Telegram Desktop\puw_notch.exe")), r#""C:\Users\A B\Telegram Desktop\puw_notch.exe""#);
    }

    #[test]
    fn task_opens_uiaccess_apps_through_the_shell() {
        let xml = task_xml(std::path::Path::new(r"C:\Apps & Co\O'Brien $HOME `\puw_notch.exe"), r"PC\A", true);
        let explorer = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into())).join("explorer.exe");
        assert!(xml.contains(&format!("<Command>{}</Command>", xml_escape(&explorer.display().to_string()))));
        assert!(xml.contains(r"<Arguments>&quot;C:\Apps &amp; Co\O'Brien $HOME `\puw_notch.exe&quot;</Arguments>"));
        assert!(xml.contains(r"<WorkingDirectory>C:\Apps &amp; Co\O'Brien $HOME `</WorkingDirectory>"));
    }

    #[test]
    fn task_runs_at_logon_with_highest_rights_and_survives_battery() {
        let xml = task_xml(std::path::Path::new(r"C:\Apps & Co\puw_notch.exe"), r"PC\A <b>", false);
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>") && xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<Delay>PT15S</Delay>"), "not before the startup apps have loaded");
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>") && xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains(r"<Command>&quot;C:\Apps &amp; Co\puw_notch.exe&quot;</Command>"), "normal builds launch exe directly with zero wrapper");
        assert!(!xml.contains("<Arguments>"));
        assert!(xml.contains(r"<UserId>PC\A &lt;b&gt;</UserId>"), "user escaped");
    }

    #[test]
    fn saver_is_the_old_flag_or_the_best_efficiency_power_mode() {
        let other = GUID::from_u128(0x3af9b8d9_7c97_431d_ad78_34a8bfea439f);
        assert!(!saver_on(0, None));
        assert!(!saver_on(0, Some(GUID::zeroed())), "default mode");
        assert!(!saver_on(0, Some(other)));
        assert!(saver_on(1, None), "classic battery saver flag");
        assert!(saver_on(1, Some(other)));
        assert!(saver_on(0, Some(BEST_EFFICIENCY)));
        assert_eq!(BEST_EFFICIENCY, GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a));
    }

    #[test]
    fn settings_file() {
        assert_eq!(parse_settings("minimal=1\nlang=en\nrobot=0\nvolkeys=1\n"), Settings { minimal: true, lang: crate::i18n::Lang::En, robot: false, volume_keys: true, style: crate::notch::Style::Ears, hud_size: crate::notch::HudSize::Normal, approve: true, place: None, unit: None, notes_cleared: 0, pages: 0x3FF, nav_always: false, nav_labels: true, sun_view: false, activity: false, open_apps: false, share_localsend: true, share_wireferry: true, glass: true, glass_style: crate::notch::GlassStyle::Raised, theme: crate::notch::Theme::System, glass_tint: crate::render::DEFAULT_GLASS_TINT, glass_blur: crate::render::DEFAULT_GLASS_BLUR, monitor: crate::monitor::Choice::Primary, stay_over: Vec::new() });
        assert!(!parse_settings("glass=0\n").glass && parse_settings("minimal=0\n").glass, "glass on unless turned off");
        assert_eq!(parse_settings("theme=light\n").theme, crate::notch::Theme::Light);
        assert_eq!(parse_settings("theme=nonsense\n").theme, crate::notch::Theme::System, "an unknown tone falls back to following Windows");
        assert_eq!(parse_settings("glasstint=80\n").glass_tint, 80);
        assert_eq!(parse_settings("glasstint=150\n").glass_tint, 100);
        assert_eq!(parse_settings("glassblur=75\n").glass_blur, 75);
        assert_eq!(parse_settings("glassblur=200\n").glass_blur, 100);
        assert_eq!(parse_settings("flatglass=1\n").glass_style, crate::notch::GlassStyle::Flat, "legacy flatglass=1 maps to Flat");
        assert_eq!(parse_settings("glassstyle=liquid\n").glass_style, crate::notch::GlassStyle::Liquid);
        assert_eq!(parse_settings("minimal=0\n").glass_style, crate::notch::GlassStyle::Raised, "raised glass by default");
        assert_eq!(parse_settings("pages=5\n").pages, 5 | TASK_PAGE | LOCALSEND_PAGE, "an old file shows the new Task and LocalSend pages");
        assert_eq!(parse_settings("pages=0\n").pages, 0x3FF, "never none");
        assert_eq!(parse_settings("pages=63\n").pages, 0x3FF, "a mask saved before the Focus page gets it too");
        assert_eq!(parse_settings("pages=127\n").pages, 0x3FF, "a mask with every page saved before the Calendar page gets it too");
        assert_eq!(parse_settings("pages=255\n").pages, 0x3FF);
        assert_eq!(parse_settings("pages=255\npages9=1\n").pages, 0xFF | LOCALSEND_PAGE, "a file saved after Task keeps Task off and adds LocalSend");
        assert_eq!(parse_settings("pages9=1\npages=5\n").pages, 5 | LOCALSEND_PAGE);
        assert_eq!(parse_settings("pages10=1\npages=5\n").pages, 5);
        assert!(!parse_settings("approve=0\n").approve && parse_settings("minimal=0\n").approve, "on unless turned off");
        assert_eq!(parse_settings("style=pill\n").style, crate::notch::Style::Pill);
        assert_eq!(parse_settings("style=x\n").style, crate::notch::Style::Ears, "unknown: the original look");
        assert_eq!(parse_settings("notes_cleared=42\n").notes_cleared, 42);
        assert_eq!(parse_settings("notes_cleared=x\n").notes_cleared, 0);
        assert!(parse_settings("sunview=1\n").sun_view && !parse_settings("sunview=0\n").sun_view && !parse_settings("minimal=0\n").sun_view, "off unless turned on");
        assert_eq!(parse_settings("unit=f\n").unit, Some(crate::weather::Unit::F));
        assert_eq!(parse_settings("unit=c\n").unit, Some(crate::weather::Unit::C));
        assert_eq!(parse_settings("unit=x\n").unit, None, "unknown: follow the region");
        assert_eq!(parse_settings("minimal=0\n").unit, None, "old files: follow the region");
        let hue = crate::weather::Place { name: "Huế".into(), lat: 16.4619, lon: 107.59546 };
        assert_eq!(parse_settings("robot=1\ncity=16.46190,107.59546,Huế\n").place, Some(hue));
        for l in crate::i18n::Lang::ALL {
            assert_eq!(parse_settings(&format!("lang={}\n", l.tag())).lang, l);
        }
        assert_eq!(parse_settings("lang=xx\n").lang, crate::i18n::Lang::Vi);
        assert_eq!(parse_settings("minimal=0\n"), Settings::default(), "old files: Vietnamese, idle robot on, volume keys left to Windows");
        assert!(Settings::default().robot && !Settings::default().volume_keys);
    }

    const MAIN_MONITOR: &str = r"\\?\DISPLAY#DELA1B2#5&9f8e7d&0&UID256#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
    const SIDE_MONITOR: &str = r"\\?\DISPLAY#ACR0B0E#5&1a2b3c&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";

    fn changed_settings() -> Settings {
        Settings {
            minimal: true,
            lang: crate::i18n::Lang::Ja,
            robot: false,
            volume_keys: true,
            style: crate::notch::Style::Pill,
            hud_size: crate::notch::HudSize::ExtraLarge,
            approve: false,
            place: Some(crate::weather::Place { name: "Huế".into(), lat: 16.4619, lon: 107.59546 }),
            unit: Some(crate::weather::Unit::F),
            notes_cleared: 42,
            pages: 5,
            nav_always: true,
            nav_labels: false,
            sun_view: true,
            activity: true,
            open_apps: true,
            share_localsend: false,
            share_wireferry: false,
            glass: false,
            glass_style: crate::notch::GlassStyle::Liquid,
            theme: crate::notch::Theme::Dark,
            glass_tint: 80,
            glass_blur: 75,
            monitor: crate::monitor::Choice::Selected(vec![SIDE_MONITOR.into()]),
            stay_over: vec!["code.exe".into(), "applicationframehost.exe".into()],
        }
    }

    #[test]
    fn the_chosen_monitor_is_read_and_an_old_file_follows_the_primary() {
        use crate::monitor::Choice;
        for text in ["", "minimal=1\nlang=en\n", "monitor=\n", "monitor=primary\n", "monitor= Primary \n"] {
            assert_eq!(parse_settings(text).monitor, Choice::Primary, "{text:?}");
        }
        assert_eq!(parse_settings(&format!("robot=1\r\nmonitor={SIDE_MONITOR}\r\nglass=0\r\n")).monitor, Choice::Selected(vec![SIDE_MONITOR.into()]), "a file from before several monitors could be picked");
        assert_eq!(parse_settings("monitor=all\n").monitor, Choice::All);
        assert_eq!(parse_settings(&format!("monitor={SIDE_MONITOR}|{MAIN_MONITOR}\n")).monitor, Choice::Selected(vec![SIDE_MONITOR.into(), MAIN_MONITOR.into()]));
    }

    fn every_monitor_choice() -> [crate::monitor::Choice; 4] {
        use crate::monitor::Choice;
        [Choice::Primary, Choice::All, Choice::Selected(vec![SIDE_MONITOR.into()]), Choice::Selected(vec![SIDE_MONITOR.into(), MAIN_MONITOR.into()])]
    }

    fn json_of(s: &Settings) -> J {
        jsonedit::parse(&format_settings_json(s)).unwrap()
    }

    #[test]
    fn written_settings_read_back_the_same() {
        for s in [Settings::default(), changed_settings()] {
            assert_eq!(parse_settings_json(&format_settings_json(&s)), Ok(s));
        }
        for monitor in every_monitor_choice() {
            let s = Settings { monitor, ..changed_settings() };
            assert_eq!(parse_settings_json(&format_settings_json(&s)), Ok(s));
        }
    }

    #[test]
    fn the_page_icon_labels_are_on_until_turned_off() {
        assert!(Settings::default().nav_labels);
        assert!(parse_settings("minimal=1\nlang=en\n").nav_labels, "an old text file never had it");
        for nav_labels in [true, false] {
            let s = Settings { nav_labels, ..Settings::default() };
            assert_eq!(json_of(&s).get("nav_labels").and_then(J::bool), Some(nav_labels));
            assert_eq!(parse_settings_json(&format_settings_json(&s)), Ok(s));
        }
        for raw in ["0", "\"false\"", "null", "[false]", "{}"] {
            assert!(parse_settings_json(&format!(r#"{{"nav_labels": {raw}}}"#)).unwrap().nav_labels, "{raw}");
        }
        assert!(parse_settings_json("{}").unwrap().nav_labels);
    }

    #[test]
    fn both_ways_to_share_are_on_until_turned_off_one_by_one() {
        let shared = |s: &Settings| (s.share_localsend, s.share_wireferry);
        assert_eq!(shared(&Settings::default()), (true, true));
        assert_eq!(shared(&parse_settings("minimal=1\nlang=en\n")), (true, true), "an old text file never had them");
        assert_eq!(shared(&parse_settings_json("{}").unwrap()), (true, true));
        for (share_localsend, share_wireferry) in [(true, true), (true, false), (false, true), (false, false)] {
            let s = Settings { share_localsend, share_wireferry, ..Settings::default() };
            let json = json_of(&s);
            let written = ["share_localsend", "share_wireferry"].map(|key| json.get(key).and_then(J::bool));
            assert_eq!(written, [Some(share_localsend), Some(share_wireferry)]);
            assert_eq!(parse_settings_json(&format_settings_json(&s)), Ok(s));
        }
        for raw in ["0", "\"false\"", "null", "[false]", "{}"] {
            let read = parse_settings_json(&format!(r#"{{"share_localsend": {raw}, "share_wireferry": {raw}}}"#)).unwrap();
            assert_eq!(shared(&read), (true, true), "{raw}");
        }
    }

    #[test]
    fn the_monitor_is_written_as_a_word_or_a_list_of_ids() {
        use crate::monitor::Choice;
        let shown = |monitor| json_of(&Settings { monitor, ..Settings::default() }).get("monitor").cloned().unwrap();
        let list = |ids: &[&str]| J::Arr(ids.iter().map(|id| J::Str(id.to_string())).collect());
        let written = every_monitor_choice().map(shown);
        assert_eq!(written, [J::Str("primary".into()), J::Str("all".into()), list(&[SIDE_MONITOR]), list(&[SIDE_MONITOR, MAIN_MONITOR])]);
        let messy = Choice::Selected(vec!["a\r\nb".into(), " ".into(), "AB".into(), "c|d".into()]);
        assert_eq!(shown(messy), list(&["ab", "c|d"]), "ids lose line breaks and repeats but are never split");
        for empty in [vec![], vec!["\r\n".to_string(), " ".to_string()]] {
            assert_eq!(shown(Choice::Selected(empty)), J::Str("primary".into()));
        }
    }

    #[test]
    fn the_json_file_names_every_setting_and_leaves_out_unset_ones() {
        let always = ["version", "minimal", "lang", "robot", "volume_keys", "style", "hud_size", "approve", "pages", "nav_always", "nav_labels", "activity", "open_apps", "share_localsend", "share_wireferry", "sun_view", "glass", "glass_style", "theme", "glass_tint", "glass_blur", "monitor"];
        let keys = |s: &Settings| {
            let J::Obj(items) = json_of(s) else { panic!() };
            items.into_iter().map(|(key, _)| key).collect::<Vec<_>>()
        };
        assert_eq!(keys(&Settings::default()), always);
        assert_eq!(keys(&changed_settings()), [&always[..], &["city", "unit", "notes_cleared", "stay_over"]].concat());
        let json = json_of(&Settings { glass_tint: 250, glass_blur: 101, ..changed_settings() });
        assert_eq!(json.get("version").and_then(J::num), Some("1"));
        assert_eq!(json.get("lang").and_then(J::str), Some("ja"));
        assert_eq!(json.get("hud_size").and_then(J::str), Some("xl"));
        assert_eq!(json.get("nav_always").and_then(J::bool), Some(true));
        assert_eq!(json.get("nav_labels").and_then(J::bool), Some(false));
        assert_eq!(json.get("volume_keys").and_then(J::bool), Some(true));
        assert_eq!(json.get("open_apps").and_then(J::bool), Some(true));
        assert_eq!(json.get("glass_tint").and_then(J::num), Some("100"));
        assert_eq!(json.get("glass_blur").and_then(J::num), Some("100"));
    }

    #[test]
    fn the_apps_the_notch_stays_over_are_written_as_clean_names_and_left_out_when_there_are_none() {
        let shown = |apps: &[&str]| json_of(&Settings { stay_over: apps.iter().map(|app| app.to_string()).collect(), ..Settings::default() }).get("stay_over").cloned();
        assert_eq!(shown(&[]), None);
        assert_eq!(shown(&[" ", ""]), None);
        assert_eq!(shown(&["Zed.exe", r"C:\Apps\Code.exe", " ", "ZED.EXE"]), Some(J::Arr(vec![J::Str("zed.exe".into()), J::Str("code.exe".into())])));
    }

    #[test]
    fn the_apps_the_notch_stays_over_are_read_from_a_list_or_one_line() {
        for (raw, apps) in [
            (r#"["Zed.exe", 1, "C:\\Apps\\Code.exe", " ", "zed.EXE", null]"#, &["zed.exe", "code.exe"][..]),
            (r#""Zed.exe | C:/Apps/Code.exe||zed.exe""#, &["zed.exe", "code.exe"]),
            (r#""code.exe""#, &["code.exe"]),
            ("[]", &[]),
            (r#""""#, &[]),
            ("true", &[]),
        ] {
            assert_eq!(parse_settings_json(&format!(r#"{{"stay_over": {raw}}}"#)).unwrap().stay_over, apps, "{raw}");
        }
        assert!(parse_settings("stay_over=code.exe\n").stay_over.is_empty(), "the old text file never had it");
    }

    #[test]
    fn missing_or_wrong_json_fields_keep_their_defaults() {
        use crate::monitor::Choice;
        let read = |text: &str| parse_settings_json(text).unwrap();
        assert_eq!(read("{}"), Settings::default());
        assert!(!read("{}").open_apps && !read(r#"{"open_apps": 1}"#).open_apps && read(r#"{"open_apps": true}"#).open_apps, "off unless turned on");
        assert_eq!(read(r#"{"minimal": true, "theme": "light", "later": [1]}"#), Settings { minimal: true, theme: crate::notch::Theme::Light, ..Settings::default() });
        let wrong = r#"{"minimal": 1, "lang": "xx", "robot": "no", "style": "x", "hud_size": "huge", "approve": null, "pages": "5", "nav_always": "yes", "nav_labels": 0, "glass_style": 2, "theme": "x", "glass_tint": true, "glass_blur": "9", "monitor": 3, "city": "nowhere", "unit": "k", "notes_cleared": -4, "stay_over": {"code.exe": true}}"#;
        assert_eq!(read(wrong), Settings::default());
        let far = read(r#"{"glass_tint": 250, "glass_blur": 99999, "pages": 0}"#);
        assert_eq!((far.glass_tint, far.glass_blur, far.pages), (100, 100, ALL_PAGES));
        for (raw, pages) in [("5", 5), ("65535", ALL_PAGES), ("1024", ALL_PAGES), ("70000", ALL_PAGES), ("-1", ALL_PAGES)] {
            assert_eq!(read(&format!(r#"{{"pages": {raw}}}"#)).pages, pages, "{raw}");
        }
        for (raw, hud_size) in [("large", crate::notch::HudSize::Large), (" XL ", crate::notch::HudSize::ExtraLarge), ("125", crate::notch::HudSize::Large)] {
            assert_eq!(read(&format!(r#"{{"hud_size": "{raw}"}}"#)).hud_size, hud_size, "{raw}");
        }
        for (raw, monitor) in [
            (r#"" ALL ""#, Choice::All),
            (r#""a|b""#, Choice::Selected(vec!["a".into(), "b".into()])),
            (r#"["a|b", 1, " ", "A|B"]"#, Choice::Selected(vec!["a|b".into()])),
            ("[]", Choice::Primary),
        ] {
            assert_eq!(read(&format!(r#"{{"monitor": {raw}}}"#)).monitor, monitor, "{raw}");
        }
        for text in ["", "[]", "true", "minimal=1\n", "{\"minimal\": true"] {
            assert!(parse_settings_json(text).is_err(), "{text:?}");
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("puw_notch_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn settings_survive_a_trip_through_a_file() {
        let dir = TempDir::new("settings_trip");
        let path = dir.0.join("nested").join(SETTINGS_FILE);
        assert_eq!(load_settings_from(&path), Settings::default(), "no file yet");
        assert!(dir.files().is_empty(), "loading writes nothing");
        for monitor in every_monitor_choice() {
            let s = Settings { monitor, ..changed_settings() };
            save_settings_to(&path, &s);
            assert_eq!(load_settings_from(&path), s);
        }
    }

    #[test]
    fn an_old_settings_file_is_read_until_the_json_one_exists() {
        let dir = TempDir::new("settings_legacy");
        let (path, legacy) = (dir.0.join(SETTINGS_FILE), dir.0.join(LEGACY_SETTINGS_FILE));
        let old = format!("minimal=1\nlang=en\npages=5\npages9=1\npages10=1\nmonitor={SIDE_MONITOR}|{MAIN_MONITOR}\n");
        std::fs::write(&legacy, &old).unwrap();
        let migrated = load_settings_from(&path);
        assert_eq!(migrated, Settings { minimal: true, lang: crate::i18n::Lang::En, pages: 5, monitor: every_monitor_choice()[3].clone(), ..Settings::default() });
        assert_eq!(load_settings_from(&legacy), migrated, "an old file opened directly is read too");
        assert_eq!(dir.files(), [LEGACY_SETTINGS_FILE], "loading neither writes nor deletes");
        save_settings_to(&path, &migrated);
        assert_eq!(load_settings_from(&path), migrated);
        save_settings_to(&path, &changed_settings());
        assert_eq!(load_settings_from(&path), changed_settings(), "the json file wins");
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), old, "the old file is left alone");
    }

    #[test]
    fn a_broken_json_file_falls_back_to_the_old_file_or_the_defaults() {
        let dir = TempDir::new("settings_broken");
        let (path, legacy) = (dir.0.join(SETTINGS_FILE), dir.0.join(LEGACY_SETTINGS_FILE));
        let broken: [&[u8]; 4] = [b"{\"minimal\": true,", b" \r\n{]", b"\xef\xbb\xbf{\"a\"", b"{\"lang\": \"\xff\"}"];
        for bytes in broken {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(load_settings_from(&path), Settings::default(), "{bytes:?}");
        }
        std::fs::write(&path, "").unwrap();
        assert_eq!(load_settings_from(&path), Settings::default());
        std::fs::write(&legacy, "minimal=1\n").unwrap();
        for bytes in broken {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(load_settings_from(&path), Settings { minimal: true, ..Settings::default() }, "{bytes:?}");
            assert_eq!(std::fs::read(&path).unwrap(), bytes, "loading never rewrites the file");
        }
        std::fs::write(&legacy, "{").unwrap();
        assert_eq!(load_settings_from(&legacy), Settings::default());
    }

    #[test]
    fn saving_over_a_file_replaces_it_and_leaves_no_temporary_one() {
        let dir = TempDir::new("settings_replace");
        let path = dir.0.join(SETTINGS_FILE);
        std::fs::write(&path, "x".repeat(10_000)).unwrap();
        for s in [changed_settings(), Settings::default()] {
            save_settings_to(&path, &s);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), format_settings_json(&s));
            assert_eq!(dir.files(), [SETTINGS_FILE]);
        }
    }

    #[test]
    fn power_changes() {
        assert!(power_events(b(50, false, false), b(49, false, false)).is_empty());
        assert_eq!(power_events(b(50, false, false), b(50, true, false)), vec![PowerEvent::Plugged]);
        assert_eq!(power_events(b(50, true, false), b(50, false, false)), vec![PowerEvent::Unplugged]);
        assert_eq!(power_events(b(50, false, false), b(50, false, true)), vec![PowerEvent::SaverOn]);
        assert_eq!(power_events(b(21, false, false), b(20, false, false)), vec![PowerEvent::Low]);
        assert!(power_events(b(20, false, false), b(19, false, false)).is_empty(), "only when crossing");
        assert_eq!(power_events(b(11, false, false), b(10, false, false)), vec![PowerEvent::Critical]);
        assert!(power_events(b(21, true, false), b(20, true, false)).is_empty(), "charging: not low");
        assert_eq!(power_events(b(99, true, false), b(100, true, false)), vec![PowerEvent::Full]);
    }
}
