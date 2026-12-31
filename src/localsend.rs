use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{s, w, Interface, HSTRING, PCWSTR};
use windows::Data::Json::{IJsonValue, JsonObject};
use windows::Win32::Foundation::{GetLastError, HANDLE, HGLOBAL, HWND, LPARAM, WPARAM};
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetStatusCallback, WinHttpSetTimeouts, WinHttpWriteData, WINHTTP_ACCESS_TYPE_NO_PROXY,
    WINHTTP_CALLBACK_FLAG_SECURE_FAILURE, WINHTTP_CALLBACK_STATUS_SECURE_FAILURE,
    WINHTTP_FLAG_SECURE, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_CLIENT_CERT_CONTEXT,
    WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_OPTION_SECURITY_FLAGS, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_STATUS_CODE,
};
use windows_collections::{IIterable, IKeyValuePair};
use windows::Win32::Security::Cryptography::{
    CertCreateSelfSignCertificate, CertFreeCertificateContext, CertStrToNameW, CryptAcquireContextW,
    CryptDestroyKey, CryptGenKey, CryptReleaseContext, ALG_ID, AT_KEYEXCHANGE, CERT_CONTEXT,
    CERT_CREATE_SELFSIGN_FLAGS, CERT_X500_NAME_STR, CRYPT_ALGORITHM_IDENTIFIER,
    CRYPT_DELETEKEYSET, CRYPT_EXPORTABLE, CRYPT_INTEGER_BLOB, CRYPT_KEY_FLAGS, CRYPT_KEY_PROV_INFO,
    CRYPT_NEWKEYSET, CRYPT_SILENT, HCRYPTPROV_OR_NCRYPT_KEY_HANDLE, PROV_RSA_AES,
    X509_ASN_ENCODING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::i18n::{fill, tr};
use crate::system;
use crate::wireferry;

pub const WM_LOCALSEND: u32 = WM_APP + 17;

const MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 167);
const DEFAULT_PORT: u16 = 53317;
const PROTOCOL_VER: &str = "2.1";
const CHUNK_SIZE: usize = 64 * 1024;
const INCOMING_TIMEOUT: Duration = Duration::from_secs(60);
const DEVICE_TTL: Duration = Duration::from_secs(45);
const MAX_ADDRESSES: usize = 16;

type Credentials = (Arc<wireferry::Identity>, Arc<wireferry::Trust>);
type DoneBanner = (String, String, Option<PathBuf>);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Protocol {
    LocalSend,
    WireFerry,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::LocalSend => "LocalSend",
            Self::WireFerry => "WireFerry",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeviceType {
    Mobile,
    Desktop,
    Web,
    Headless,
}

impl DeviceType {
    fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "mobile" => Self::Mobile,
            "web" => Self::Web,
            "headless" => Self::Headless,
            _ => Self::Desktop,
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Mobile => "\u{E8EA}",
            Self::Desktop => "\u{E7F8}",
            Self::Web => "\u{E774}",
            Self::Headless => "\u{E977}",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Mobile => "Mobile",
            Self::Desktop => "Desktop",
            Self::Web => "Web",
            Self::Headless => "Server",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: String,
    pub alias: String,
    pub model: String,
    pub device_type: DeviceType,
    pub ip: String,
    pub port: u16,
    pub https: bool,
    pub last_seen: Instant,
    pub protocol: Protocol,
    pub version: String,
    pub addrs: Vec<SocketAddr>,
}

#[derive(Clone, Debug)]
pub struct QueuedItem {
    pub name: String,
    pub size: u64,
    pub path: Option<PathBuf>,
    pub text: Option<String>,
    pub is_dir: bool,
}

#[derive(Clone, Debug)]
pub struct Incoming {
    pub protocol: Protocol,
    pub from_alias: String,
    pub from_type: DeviceType,
    pub file_count: usize,
    pub total_bytes: u64,
    pub text_preview: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Transfer {
    pub sending: bool,
    pub progress: f32,
    pub done: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub devices: Vec<Device>,
    pub queued: Vec<QueuedItem>,
    pub incoming: Option<Incoming>,
    pub transfer: Option<Transfer>,
    pub localsend_on: bool,
    pub wireferry_on: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            devices: Vec::new(),
            queued: Vec::new(),
            incoming: None,
            transfer: None,
            localsend_on: true,
            wireferry_on: true,
        }
    }
}

impl Snapshot {
    pub fn button_mask(&self) -> usize {
        (!self.queued.is_empty() as usize)
            | ((self.transfer.is_some() as usize) << 1)
            | ((self.incoming.is_some() as usize) << 2)
            | ((self.localsend_on as usize) << 3)
            | ((self.wireferry_on as usize) << 4)
    }
}

struct PendingSession {
    files: HashMap<String, (String, String, u64)>, // file_id -> (token, file_name, size)
    total_bytes: u64,
    received_bytes: u64,
    completed_files: usize,
    peer_alias: String,
    saved_dir: Option<PathBuf>,
    cancelled: bool,
}

struct Inner {
    page_open: bool,
    share_localsend: bool,
    share_wireferry: bool,
    ls_active: bool,
    wf_active: bool,
    alias: String,
    fingerprint: String,
    port: u16,
    devices: Vec<Device>,
    queued: Vec<QueuedItem>,
    incoming: Option<Incoming>,
    incoming_tx: Option<Sender<bool>>,
    asked: u64,
    transfer: Option<Transfer>,
    transfer_protocol: Option<Protocol>,
    wf_incoming_id: Option<String>,
    wf_active_id: Option<String>,
    sessions: HashMap<String, PendingSession>,
    cancel_flag: Arc<AtomicBool>,
    client_cert: Option<Arc<ClientCert>>,
    picked_ready: bool,
    done_banner: Option<DoneBanner>,
}

impl Inner {
    fn transferring(&self) -> bool {
        self.transfer.as_ref().is_some_and(|t| !t.done && t.error.is_none())
    }

    fn busy(&self, protocol: Protocol) -> bool {
        self.incoming.as_ref().is_some_and(|i| i.protocol == protocol)
            || (self.transferring() && self.transfer_protocol == Some(protocol))
    }

    fn wanted(&self, protocol: Protocol) -> bool {
        let shared = match protocol {
            Protocol::LocalSend => self.share_localsend,
            Protocol::WireFerry => self.share_wireferry,
        };
        (self.page_open && shared) || self.busy(protocol)
    }

    fn active(&self, protocol: Protocol) -> bool {
        match protocol {
            Protocol::LocalSend => self.ls_active,
            Protocol::WireFerry => self.wf_active,
        }
    }

    fn begin(&mut self, protocol: Protocol, sending: bool) -> Arc<AtomicBool> {
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        self.transfer = Some(Transfer { sending, progress: 0.0, done: false, error: None });
        self.transfer_protocol = Some(protocol);
        self.cancel_flag.clone()
    }

    fn is_current(&self, cancel: &AtomicBool) -> bool {
        std::ptr::eq(&*self.cancel_flag, cancel)
    }

    fn advance(&mut self, progress: f32) {
        if let Some(t) = &mut self.transfer {
            t.progress = t.progress.max(progress.clamp(0.0, 1.0));
        }
    }

    fn complete(&mut self, sending: bool) {
        self.transfer = Some(Transfer { sending, progress: 1.0, done: true, error: None });
    }

    fn fail(&mut self, sending: bool, error: String) {
        self.transfer = Some(Transfer { sending, progress: 0.0, done: false, error: Some(error) });
    }

    fn clear_transfer(&mut self) {
        self.transfer = None;
        self.transfer_protocol = None;
    }

    fn drop_incoming(&mut self) {
        self.incoming = None;
        self.incoming_tx = None;
        self.wf_incoming_id = None;
    }

    fn ask(&mut self, incoming: Incoming, answer: Sender<bool>) -> u64 {
        self.incoming = Some(incoming);
        self.incoming_tx = Some(answer);
        self.asked += 1;
        self.asked
    }

    fn reset_protocol(&mut self, protocol: Protocol, active: bool) {
        match protocol {
            Protocol::LocalSend => self.ls_active = active,
            Protocol::WireFerry => self.wf_active = active,
        }
        self.devices.retain(|d| d.protocol != protocol);
    }

    fn enqueue(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if !meta.is_file() && !meta.is_dir() {
                continue;
            }
            let name = path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy()).into_owned();
            self.queued.push(QueuedItem {
                name,
                size: if meta.is_dir() { 0 } else { meta.len() },
                path: Some(path),
                text: None,
                is_dir: meta.is_dir(),
            });
        }
        if !self.transferring() {
            self.clear_transfer();
        }
    }

    fn sort_devices(&mut self) {
        self.devices.sort_by_cached_key(|d| (d.alias.to_ascii_lowercase(), d.protocol, d.id.clone()));
    }
}

pub struct LocalSend {
    hwnd: isize,
    inner: Arc<Mutex<Inner>>,
    ls_stop: Option<Arc<AtomicBool>>,
    wf_stop: Option<Arc<AtomicBool>>,
    wf_server: Arc<Mutex<Option<wireferry::Server>>>,
    wf_cred: Arc<Mutex<Option<Credentials>>>,
}

impl Drop for LocalSend {
    fn drop(&mut self) {
        self.stop_localsend();
        self.stop_wireferry();
    }
}

impl LocalSend {
    /// Initializes LocalSend strictly idle (no sockets opened, 0% CPU until page opens).
    pub fn new(hwnd: HWND) -> Self {
        let alias = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PUW-PC".into());
        let fingerprint = format!(
            "puw-{:x}-{}",
            std::process::id(),
            alias.bytes().fold(0u64, |a, b| a.wrapping_mul(131).wrapping_add(b as u64))
        );
        Self {
            hwnd: hwnd.0 as isize,
            inner: Arc::new(Mutex::new(Inner {
                page_open: false,
                share_localsend: true,
                share_wireferry: true,
                ls_active: false,
                wf_active: false,
                alias,
                fingerprint,
                port: DEFAULT_PORT,
                devices: Vec::new(),
                queued: Vec::new(),
                incoming: None,
                incoming_tx: None,
                asked: 0,
                transfer: None,
                transfer_protocol: None,
                wf_incoming_id: None,
                wf_active_id: None,
                sessions: HashMap::new(),
                cancel_flag: Arc::new(AtomicBool::new(false)),
                client_cert: None,
                picked_ready: false,
                done_banner: None,
            })),
            ls_stop: None,
            wf_stop: None,
            wf_server: Arc::default(),
            wf_cred: Arc::default(),
        }
    }

    pub fn set_page_open(&mut self, open: bool) {
        self.inner.lock().unwrap().page_open = open;
        self.sync_workers();
    }

    pub fn set_protocols(&mut self, localsend: bool, wireferry: bool) {
        {
            let mut g = self.inner.lock().unwrap();
            g.share_localsend = localsend;
            g.share_wireferry = wireferry;
        }
        self.sync_workers();
    }

    pub fn recheck_idle(&mut self) {
        self.sync_workers();
    }

    fn sync_workers(&mut self) {
        let (localsend, wireferry) = {
            let g = self.inner.lock().unwrap();
            (g.wanted(Protocol::LocalSend), g.wanted(Protocol::WireFerry))
        };
        match (localsend, self.ls_stop.is_some()) {
            (true, false) => self.start_localsend(),
            (false, true) => self.stop_localsend(),
            _ => {}
        }
        match (wireferry, self.wf_stop.is_some()) {
            (true, false) => self.start_wireferry(),
            (false, true) => self.stop_wireferry(),
            _ => {}
        }
    }

    fn start_localsend(&mut self) {
        let stop = Arc::new(AtomicBool::new(false));
        self.ls_stop = Some(stop.clone());
        let inner = self.inner.clone();
        let hwnd = self.hwnd;
        inner.lock().unwrap().reset_protocol(Protocol::LocalSend, true);
        system::spawn("localsend", move || run_worker(hwnd, inner, stop));
        notify_ui(hwnd);
    }

    fn stop_localsend(&mut self) {
        let Some(stop) = self.ls_stop.take() else { return };
        stop.store(true, Ordering::Relaxed);
        let mut g = self.inner.lock().unwrap();
        g.reset_protocol(Protocol::LocalSend, false);
        if g.incoming.as_ref().is_some_and(|i| i.protocol == Protocol::LocalSend) {
            g.drop_incoming();
        }
        g.sessions.clear();
        g.client_cert = None;
    }

    fn start_wireferry(&mut self) {
        let stop = Arc::new(AtomicBool::new(false));
        self.wf_stop = Some(stop.clone());
        let alias = {
            let mut g = self.inner.lock().unwrap();
            g.reset_protocol(Protocol::WireFerry, true);
            g.alias.clone()
        };
        let bridge = Arc::new(WireFerryBridge { inner: self.inner.clone(), hwnd: self.hwnd });
        let (cred, slot) = (self.wf_cred.clone(), self.wf_server.clone());
        system::spawn("wireferry-start", move || {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let started = credentials(&cred)
                .and_then(|(identity, trust)| wireferry::Server::start(identity, trust, alias, downloads_dir(), bridge));
            match started {
                Ok(server) => {
                    let mut running = slot.lock().unwrap();
                    let unwanted = if stop.load(Ordering::Relaxed) { Some(server) } else { running.replace(server) };
                    drop(running);
                    drop(unwanted);
                }
                Err(e) => system::log(&format!("wireferry: could not start: {e}")),
            }
        });
        notify_ui(self.hwnd);
    }

    fn stop_wireferry(&mut self) {
        let Some(stop) = self.wf_stop.take() else { return };
        stop.store(true, Ordering::Relaxed);
        let server = self.wf_server.lock().unwrap().take();
        if let Some(server) = server {
            system::spawn("wireferry-stop", move || drop(server));
        }
        let mut g = self.inner.lock().unwrap();
        g.reset_protocol(Protocol::WireFerry, false);
        if g.incoming.as_ref().is_some_and(|i| i.protocol == Protocol::WireFerry) {
            g.drop_incoming();
        }
    }

    pub fn refresh(&mut self) {
        if self.ls_stop.is_some() {
            let (alias, fp, port) = {
                let g = self.inner.lock().unwrap();
                (g.alias.clone(), g.fingerprint.clone(), g.port)
            };
            system::spawn("localsend-ping", move || {
                send_multicast_announce(&alias, &fp, port, true);
            });
        }
        if let Some(server) = self.wf_server.lock().unwrap().as_ref() {
            server.refresh();
        }
    }

    pub fn queue_files(&mut self, paths: Vec<PathBuf>) {
        self.inner.lock().unwrap().enqueue(paths);
        notify_ui(self.hwnd);
    }

    pub fn queue_text(&mut self, text: String) {
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let bytes = trimmed.len() as u64;
        g.queued.clear();
        g.queued.push(QueuedItem {
            name: tr("Chữ từ Clipboard", "Clipboard text").into(),
            size: bytes,
            path: None,
            text: Some(trimmed),
            is_dir: false,
        });
        if !g.transferring() {
            g.clear_transfer();
        }
        notify_ui(self.hwnd);
    }

    pub fn clear_queue(&mut self) {
        let mut g = self.inner.lock().unwrap();
        g.queued.clear();
        if !g.transferring() {
            g.clear_transfer();
        }
        notify_ui(self.hwnd);
    }

    pub fn pick_files_async(&mut self) {
        let inner = self.inner.clone();
        let hwnd = self.hwnd;
        system::spawn("localsend-pick", move || {
            let paths = open_file_dialog();
            if !paths.is_empty() {
                let mut g = inner.lock().unwrap();
                g.enqueue(paths);
                g.picked_ready = true;
                notify_ui(hwnd);
            }
        });
    }

    pub fn take_picked_ready(&mut self) -> bool {
        let mut g = self.inner.lock().unwrap();
        let v = g.picked_ready;
        g.picked_ready = false;
        v
    }

    pub fn respond_incoming(&mut self, accept: bool) {
        {
            let mut g = self.inner.lock().unwrap();
            let Some(answer) = g.incoming_tx.take() else { return };
            let wf_id = g.wf_incoming_id.take();
            if wf_id.is_some() || !accept {
                g.incoming = None;
            }
            if accept && wf_id.is_some() {
                g.wf_active_id = wf_id;
                g.begin(Protocol::WireFerry, false);
            }
            let _ = answer.send(accept);
        }
        if !accept {
            self.sync_workers();
        }
        notify_ui(self.hwnd);
    }

    pub fn send_to(&mut self, protocol: Protocol, id: &str) {
        let (device, items, alias, fp, port, cancel, cert) = {
            let mut g = self.inner.lock().unwrap();
            let Some(dev) = g.devices.iter().find(|d| d.protocol == protocol && d.id == id).cloned() else { return };
            if g.queued.is_empty() || g.transferring() {
                return;
            }
            let cancel = g.begin(protocol, true);
            (dev, g.queued.clone(), g.alias.clone(), g.fingerprint.clone(), g.port, cancel, g.client_cert.clone())
        };
        let inner = self.inner.clone();
        let hwnd = self.hwnd;
        notify_ui(hwnd);
        match protocol {
            Protocol::LocalSend => {
                system::spawn("localsend-send", move || {
                    let sent = expand_folders(&items, &cancel).map_err(|e| wireferry_error(&e)).and_then(|files| {
                        perform_send(&device, &files, &alias, &fp, port, cert.as_deref(), &cancel, |p| {
                            show_send_progress(&inner, &cancel, p, hwnd);
                        })
                    });
                    finish_send(&inner, &cancel, &device, items.len(), sent, hwnd);
                });
            }
            Protocol::WireFerry => {
                let (cred, slot) = (self.wf_cred.clone(), self.wf_server.clone());
                system::spawn("wireferry-send", move || {
                    let port = slot.lock().unwrap().as_ref().map_or(0, wireferry::Server::port);
                    let sent = send_over_wireferry(&device, &items, &alias, port, &cred, &cancel, |p| {
                        show_send_progress(&inner, &cancel, p, hwnd);
                    });
                    finish_send(&inner, &cancel, &device, items.len(), sent.map_err(|e| wireferry_error(&e)), hwnd);
                });
            }
        }
    }

    pub fn cancel_transfer(&mut self) {
        let wf_id = {
            let mut g = self.inner.lock().unwrap();
            g.cancel_flag.store(true, Ordering::Relaxed);
            if g.transfer_protocol == Some(Protocol::LocalSend) {
                g.sessions.values_mut().for_each(|session| session.cancelled = true);
            }
            g.clear_transfer();
            g.wf_active_id.take()
        };
        if let (Some(id), Some(server)) = (wf_id, self.wf_server.lock().unwrap().as_ref()) {
            server.cancel(&id);
        }
        self.sync_workers();
        notify_ui(self.hwnd);
    }

    pub fn take_done_banner(&mut self) -> Option<DoneBanner> {
        self.inner.lock().unwrap().done_banner.take()
    }

    pub fn bubble_progress(&self) -> Option<f32> {
        let g = self.inner.lock().unwrap();
        if g.page_open {
            return None;
        }
        g.transfer
            .as_ref()
            .filter(|t| !t.done && t.error.is_none())
            .map(|t| t.progress)
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut g = self.inner.lock().unwrap();
        let now = Instant::now();
        g.devices.retain(|d| now.duration_since(d.last_seen) < DEVICE_TTL);
        g.sort_devices();
        Snapshot {
            devices: g.devices.clone(),
            queued: g.queued.clone(),
            incoming: g.incoming.clone(),
            transfer: g.transfer.clone(),
            localsend_on: g.share_localsend,
            wireferry_on: g.share_wireferry,
        }
    }

    #[cfg(test)]
    fn is_active(&self) -> bool {
        let g = self.inner.lock().unwrap();
        self.ls_stop.is_some() || self.wf_stop.is_some() || g.ls_active || g.wf_active
    }
}

struct WireFerryBridge {
    inner: Arc<Mutex<Inner>>,
    hwnd: isize,
}

impl wireferry::IncomingHandler for WireFerryBridge {
    fn discovered(&self, peer: wireferry::PeerInfo) {
        let Some(first) = peer.addrs.first().copied() else { return };
        let ip = first.ip().to_string();
        let device = Device {
            id: peer.uuid,
            alias: if peer.name.is_empty() { ip.clone() } else { peer.name },
            model: os_label(&peer.os).to_string(),
            device_type: os_device_type(&peer.os),
            ip,
            port: first.port(),
            https: false,
            last_seen: Instant::now(),
            protocol: Protocol::WireFerry,
            version: peer.version,
            addrs: peer.addrs,
        };
        upsert_device(&self.inner, device, self.hwnd);
    }

    fn ask(&self, id: &str, request: wireferry::Incoming, decision: Sender<bool>) {
        let mut g = self.inner.lock().unwrap();
        if !g.wf_active || g.incoming.is_some() || g.transferring() {
            let _ = decision.send(false);
            return;
        }
        let incoming = Incoming {
            protocol: Protocol::WireFerry,
            from_alias: request.from_alias,
            from_type: os_device_type(&request.os),
            file_count: request.file_count,
            total_bytes: request.total_bytes,
            text_preview: request.text_preview,
        };
        g.ask(incoming, decision);
        g.wf_incoming_id = Some(id.to_string());
        notify_ui(self.hwnd);
    }

    fn progress(&self, id: &str, progress: f32) {
        let mut g = self.inner.lock().unwrap();
        if g.wf_active_id.as_deref() == Some(id) {
            g.advance(progress);
            notify_ui(self.hwnd);
        }
    }

    fn finished(&self, id: &str, outcome: Result<wireferry::Received, String>) {
        let accepted = self.inner.lock().unwrap().wf_active_id.as_deref() == Some(id);
        if let (true, Ok(wireferry::Received { text: Some(text), .. })) = (accepted, &outcome) {
            set_clipboard_text(text);
        }
        let mut g = self.inner.lock().unwrap();
        if g.wf_incoming_id.as_deref() == Some(id) {
            g.drop_incoming();
        } else if g.wf_active_id.as_deref() == Some(id) {
            g.wf_active_id = None;
            match outcome {
                Ok(received) => {
                    let peer = received.peer_name;
                    let body = if received.text.is_some() {
                        fill(tr("Đã chép chữ từ {0}", "Copied text from {0}"), &[&peer])
                    } else {
                        fill(tr("Đã nhận {0} tệp vào Downloads ({1})", "Received {0} files to Downloads ({1})"), &[&received.file_count, &peer])
                    };
                    g.complete(false);
                    g.done_banner = Some((Protocol::WireFerry.name().into(), body, received.saved_dir));
                }
                Err(reason) if g.transfer.is_some() => g.fail(false, wireferry_error(&reason)),
                Err(_) => {}
            }
        } else {
            return;
        }
        notify_ui(self.hwnd);
    }
}

fn os_device_type(os: &str) -> DeviceType {
    match os.to_ascii_lowercase().as_str() {
        "android" | "ios" => DeviceType::Mobile,
        _ => DeviceType::Desktop,
    }
}

fn os_label(os: &str) -> &str {
    match os.to_ascii_lowercase().as_str() {
        "windows" => "Windows",
        "macos" | "darwin" => "macOS",
        "linux" => "Linux",
        "android" => "Android",
        "ios" => "iOS",
        _ => os,
    }
}

fn wireferry_error(raw: &str) -> String {
    let text = raw.trim().to_ascii_lowercase();
    let code = text.rsplit_once("(os error ").and_then(|(_, rest)| rest.trim_end_matches(')').parse::<u32>().ok());
    match text.as_str() {
        "declined" => tr("Thiết bị từ chối", "Declined"),
        "no response" => tr("Không phản hồi", "No response"),
        "cancelled" | "cancelled by the receiver" => tr("Đã hủy", "Cancelled"),
        "stopped" | "the sender stopped the transfer" | "the receiver stopped the transfer" => tr("Đã dừng truyền", "Transfer stopped"),
        "timed out" => tr("Hết thời gian chờ", "Timed out"),
        "wireferry couldn't confirm this pc" => tr("Danh tính thiết bị đã đổi", "Device identity changed"),
        "transfer incomplete" => tr("Truyền chưa trọn vẹn", "Transfer incomplete"),
        "nothing to send" => tr("Không có gì để gửi", "Nothing to send"),
        "invalid message" => tr("Chữ quá dài", "Text is too long"),
        "the device has no address" | "connection timed out" => tr("Không kết nối được", "Connection failed"),
        "failed to fill whole buffer" | "failed to write whole buffer" | "unexpected end of file" => tr("Mất kết nối", "Connection lost"),
        other if other.starts_with("lanshare version mismatch") => tr("Phiên bản không hỗ trợ", "Unsupported version"),
        _ => match code {
            Some(10049..=10051 | 10060 | 10061 | 10064 | 10065) => tr("Không kết nối được", "Connection failed"),
            Some(10052..=10054 | 10057 | 10058) => tr("Mất kết nối", "Connection lost"),
            _ => raw,
        },
    }
    .to_string()
}

fn credentials(cache: &Mutex<Option<Credentials>>) -> std::io::Result<Credentials> {
    let mut cached = cache.lock().unwrap();
    if let Some(known) = cached.as_ref() {
        return Ok(known.clone());
    }
    let (identity, trust) = wireferry::load_or_create()?;
    Ok(cached.insert((Arc::new(identity), Arc::new(trust))).clone())
}

fn expand_folders(items: &[QueuedItem], cancel: &AtomicBool) -> Result<Vec<QueuedItem>, String> {
    let mut out = Vec::new();
    for item in items {
        match &item.path {
            Some(dir) if item.is_dir => out.extend(wireferry::files_in(dir, cancel)?.into_iter().map(|(path, name, size)| QueuedItem {
                name,
                size,
                path: Some(path),
                text: None,
                is_dir: false,
            })),
            _ => out.push(item.clone()),
        }
    }
    if out.is_empty() { Err("nothing to send".into()) } else { Ok(out) }
}

fn send_over_wireferry(
    device: &Device,
    items: &[QueuedItem],
    alias: &str,
    port: u16,
    cred: &Mutex<Option<Credentials>>,
    cancel: &AtomicBool,
    on_progress: impl Fn(f32),
) -> Result<(), String> {
    let (identity, trust) = credentials(cred).map_err(|e| e.to_string())?;
    for text in items.iter().filter_map(|item| item.text.as_deref()) {
        wireferry::send_text(&device.addrs, &device.id, &identity, &trust, alias, port, text, cancel)?;
    }
    let paths: Vec<PathBuf> = items.iter().filter_map(|item| item.path.clone()).collect();
    if paths.is_empty() {
        return Ok(());
    }
    wireferry::send_paths(&device.addrs, &device.id, &identity, &trust, alias, port, &paths, cancel, on_progress)
}

fn show_send_progress(inner: &Mutex<Inner>, cancel: &AtomicBool, progress: f32, hwnd: isize) {
    let mut g = inner.lock().unwrap();
    if g.is_current(cancel) {
        g.advance(progress);
        notify_ui(hwnd);
    }
}

fn finish_send(inner: &Mutex<Inner>, cancel: &AtomicBool, device: &Device, count: usize, sent: Result<(), String>, hwnd: isize) {
    let mut g = inner.lock().unwrap();
    let current = g.is_current(cancel);
    match sent {
        Ok(()) => {
            if current {
                let count = count.min(g.queued.len());
                g.queued.drain(..count);
                g.complete(true);
            }
            let body = fill(tr("Đã gửi xong sang {0}", "Sent to {0}"), &[&device.alias]);
            g.done_banner = Some((device.protocol.name().into(), body, None));
        }
        Err(reason) if current && g.transfer.is_some() => g.fail(true, reason),
        Err(_) => {}
    }
    notify_ui(hwnd);
}

fn notify_ui(hwnd: isize) {
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as _)), WM_LOCALSEND, WPARAM(0), LPARAM(0));
        }
    }
}

fn detect_lan_ip() -> Ipv4Addr {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(SocketAddr::V4(addr)) = sock.local_addr() {
                let ip = *addr.ip();
                if !ip.is_loopback() && !ip.is_unspecified() {
                    return ip;
                }
            }
        }
    }
    Ipv4Addr::UNSPECIFIED
}

fn device_info_json(alias: &str, fp: &str, port: u16, announce: Option<bool>) -> String {
    let ann = match announce {
        Some(v) => format!(",\"announce\":{v}"),
        None => String::new(),
    };
    format!(
        "{{\"alias\":\"{}\",\"version\":\"{}\",\"deviceModel\":\"Windows\",\"deviceType\":\"desktop\",\"fingerprint\":\"{}\",\"port\":{},\"protocol\":\"http\",\"download\":false{}}}",
        json_escape(alias),
        PROTOCOL_VER,
        json_escape(fp),
        port,
        ann
    )
}

fn send_multicast_announce(alias: &str, fp: &str, port: u16, announce: bool) {
    let lan_ip = detect_lan_ip();
    let bind_addr = SocketAddrV4::new(lan_ip, 0);
    let sock = UdpSocket::bind(bind_addr).or_else(|_| UdpSocket::bind("0.0.0.0:0"));
    if let Ok(sock) = sock {
        let payload = device_info_json(alias, fp, port, Some(announce));
        let _ = sock.send_to(payload.as_bytes(), SocketAddrV4::new(MULTICAST_ADDR, DEFAULT_PORT));
    }
}

/// Making the RSA key takes 50 ms or more, so it happens here and never on the thread that draws.
fn ensure_client_cert(inner: &Mutex<Inner>, stop: &AtomicBool) {
    if inner.lock().unwrap().client_cert.is_some() {
        return;
    }
    let Some(cert) = ClientCert::create() else { return };
    let mut g = inner.lock().unwrap();
    if !stop.load(Ordering::Relaxed) && g.client_cert.is_none() {
        g.fingerprint = cert.fingerprint.clone();
        g.client_cert = Some(Arc::new(cert));
    }
}

fn run_worker(hwnd: isize, inner: Arc<Mutex<Inner>>, stop: Arc<AtomicBool>) {
    ensure_client_cert(&inner, &stop);
    let lan_ip = detect_lan_ip();
    let listener = TcpListener::bind(("0.0.0.0", DEFAULT_PORT))
        .or_else(|_| TcpListener::bind(("0.0.0.0", 0)));
    let Ok(listener) = listener else {
        system::log("localsend: could not listen");
        return;
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(DEFAULT_PORT);
    let _ = listener.set_nonblocking(true);

    let udp = UdpSocket::bind(("0.0.0.0", DEFAULT_PORT))
        .or_else(|_| UdpSocket::bind(("0.0.0.0", 0)));
    if let Ok(ref sock) = udp {
        let _ = sock.set_read_timeout(Some(Duration::from_millis(60)));
        if sock.join_multicast_v4(&MULTICAST_ADDR, &lan_ip).is_err() {
            let _ = sock.join_multicast_v4(&MULTICAST_ADDR, &Ipv4Addr::UNSPECIFIED);
        }
    }

    let (alias, fp) = {
        let mut g = inner.lock().unwrap();
        g.port = port;
        (g.alias.clone(), g.fingerprint.clone())
    };
    send_multicast_announce(&alias, &fp, port, true);

    let mut buf = [0u8; 4096];
    let mut last_announce = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        // Accept pending HTTP connections
        while let Ok((stream, addr)) = listener.accept() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let inner_c = inner.clone();
            let peer_ip = match addr.ip() {
                std::net::IpAddr::V4(v4) => v4.to_string(),
                std::net::IpAddr::V6(v6) => v6.to_string(),
            };
            system::spawn("localsend-http", move || {
                handle_http(stream, &peer_ip, hwnd, &inner_c);
            });
        }

        // Poll UDP multicast discovery
        if let Ok(ref sock) = udp {
            if let Ok((n, src)) = sock.recv_from(&mut buf) {
                if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                    if let Some((dev, want_reply)) = parse_peer_json(text, &src.ip().to_string(), &fp) {
                        upsert_device(&inner, dev, hwnd);
                        if want_reply {
                            let reply = device_info_json(&alias, &fp, port, Some(false));
                            let _ = sock.send_to(reply.as_bytes(), src);
                        }
                    }
                }
            }
        }

        if last_announce.elapsed() >= Duration::from_secs(6) {
            send_multicast_announce(&alias, &fp, port, true);
            last_announce = Instant::now();
        }

        std::thread::sleep(Duration::from_millis(35));
    }
}

fn upsert_device(inner: &Mutex<Inner>, mut dev: Device, hwnd: isize) {
    let mut g = inner.lock().unwrap();
    if !g.active(dev.protocol) {
        return;
    }
    let same = |d: &Device| d.protocol == dev.protocol && (d.id == dev.id || (dev.protocol == Protocol::LocalSend && d.ip == dev.ip));
    let known = g.devices.iter().position(same).map(|at| g.devices[at].clone());
    g.devices.retain(|d| !same(d));
    if let Some(known) = known.filter(|_| dev.protocol == Protocol::WireFerry) {
        if dev.version.is_empty() || dev.addrs.len() < known.addrs.len() {
            dev.addrs = merge_addrs(&known.addrs, &dev.addrs);
        }
        if dev.version.is_empty() {
            dev.version = known.version;
        }
        if let Some(first) = dev.addrs.first() {
            (dev.ip, dev.port) = (first.ip().to_string(), first.port());
        }
    }
    g.devices.push(dev);
    g.sort_devices();
    notify_ui(hwnd);
}

fn merge_addrs(known: &[SocketAddr], heard: &[SocketAddr]) -> Vec<SocketAddr> {
    let fresh: Vec<SocketAddr> = heard.iter().filter(|addr| !known.contains(addr)).copied().collect();
    let kept = known.iter().filter(|addr| !fresh.iter().any(|new| new.ip() == addr.ip()));
    fresh.iter().chain(kept).take(MAX_ADDRESSES).copied().collect()
}

fn parse_peer_json(text: &str, ip: &str, self_fp: &str) -> Option<(Device, bool)> {
    let obj = JsonObject::Parse(&HSTRING::from(text)).ok()?;
    let fp = json_str(&obj, "fingerprint").unwrap_or_default();
    if fp.is_empty() || fp == self_fp {
        return None;
    }
    let alias = json_str(&obj, "alias").unwrap_or_else(|| ip.to_string());
    let model = json_str(&obj, "deviceModel").unwrap_or_default();
    let dtype = DeviceType::from_str(&json_str(&obj, "deviceType").unwrap_or_default());
    let port = obj.GetNamedNumber(&HSTRING::from("port")).ok().map(|v| v as u16).unwrap_or(DEFAULT_PORT);
    let https = json_str(&obj, "protocol").as_deref() == Some("https");
    let announce = obj.GetNamedBoolean(&HSTRING::from("announce")).unwrap_or(false);
    Some((
        Device {
            id: fp,
            alias,
            model,
            device_type: dtype,
            ip: ip.to_string(),
            port,
            https,
            last_seen: Instant::now(),
            protocol: Protocol::LocalSend,
            version: json_str(&obj, "version").unwrap_or_default(),
            addrs: Vec::new(),
        },
        announce,
    ))
}

fn handle_http(stream: TcpStream, peer_ip: &str, hwnd: isize, inner: &Arc<Mutex<Inner>>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let Ok(write_stream) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let mut content_len: usize = 0;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut writer = write_stream;

    if method == "GET" && path == "/api/localsend/v2/info" {
        let (alias, fp, port) = {
            let g = inner.lock().unwrap();
            (g.alias.clone(), g.fingerprint.clone(), g.port)
        };
        send_http_json(&mut writer, 200, &device_info_json(&alias, &fp, port, None));
        return;
    }

    if method == "POST" && path == "/api/localsend/v2/register" {
        let body = read_body_string(&mut reader, content_len, chunked, 64 * 1024);
        let self_fp = inner.lock().unwrap().fingerprint.clone();
        if let Some((dev, _)) = parse_peer_json(&body, peer_ip, &self_fp) {
            upsert_device(inner, dev, hwnd);
        }
        let (alias, fp, port) = {
            let g = inner.lock().unwrap();
            (g.alias.clone(), g.fingerprint.clone(), g.port)
        };
        send_http_json(&mut writer, 200, &device_info_json(&alias, &fp, port, None));
        return;
    }

    if method == "POST" && path == "/api/localsend/v2/prepare-upload" {
        let body = read_body_string(&mut reader, content_len, chunked, 512 * 1024);
        let Ok(root) = JsonObject::Parse(&HSTRING::from(&body)) else {
            send_http_status(&mut writer, 400, "Bad Request");
            return;
        };
        let (from_alias, from_type) = match root.GetNamedObject(&HSTRING::from("info")) {
            Ok(info) => (
                json_str(&info, "alias").unwrap_or_else(|| peer_ip.to_string()),
                DeviceType::from_str(&json_str(&info, "deviceType").unwrap_or_default()),
            ),
            Err(_) => (peer_ip.to_string(), DeviceType::Mobile),
        };
        let Ok(files_obj) = root.GetNamedObject(&HSTRING::from("files")) else {
            send_http_status(&mut writer, 400, "Bad Request");
            return;
        };

        let mut parsed_files: Vec<(String, String, u64, Option<String>)> = Vec::new();
        let mut total_bytes: u64 = 0;
        let mut text_only: Option<String> = None;

        if let Ok(iter) = files_obj.cast::<IIterable<IKeyValuePair<HSTRING, IJsonValue>>>() {
            for pair in iter {
                let Ok(k) = pair.Key() else { continue };
                let fid = k.to_string();
                if let Ok(fobj) = files_obj.GetNamedObject(&k) {
                    let fname = json_str(&fobj, "fileName").unwrap_or_else(|| "file".into());
                    let size = fobj.GetNamedNumber(&HSTRING::from("size")).unwrap_or(0.0) as u64;
                    let ftype = json_str(&fobj, "fileType").unwrap_or_default();
                    let preview = json_str(&fobj, "preview");
                    if parsed_files.is_empty() && ftype.starts_with("text/") {
                        text_only = preview.clone();
                    } else {
                        text_only = None;
                    }
                    total_bytes += size;
                    parsed_files.push((fid, sanitize_filename(&fname), size, preview));
                }
            }
        }

        if parsed_files.is_empty() {
            send_http_status(&mut writer, 400, "No files");
            return;
        }

        let session_id = format!("s-{}", Instant::now().elapsed().as_nanos() ^ (total_bytes as u128));
        let (tx, rx) = mpsc::channel::<bool>();
        let asked = {
            let mut g = inner.lock().unwrap();
            if !g.ls_active || g.incoming.is_some() || g.busy(Protocol::WireFerry) {
                drop(g);
                send_http_status(&mut writer, 409, "Busy");
                return;
            }
            let incoming = Incoming {
                protocol: Protocol::LocalSend,
                from_alias: from_alias.clone(),
                from_type,
                file_count: parsed_files.len(),
                total_bytes,
                text_preview: text_only.clone(),
            };
            g.ask(incoming, tx)
        };
        notify_ui(hwnd);

        let accepted = rx.recv_timeout(INCOMING_TIMEOUT).unwrap_or(false);
        {
            let mut g = inner.lock().unwrap();
            if g.asked == asked {
                g.drop_incoming();
            }
            if accepted {
                g.begin(Protocol::LocalSend, false);
            }
        }
        if !accepted {
            notify_ui(hwnd);
            send_http_status(&mut writer, 403, "Declined");
            return;
        }

        // Text-only transfer: copy to clipboard and respond 204 No Content (LocalSend v2 spec)
        if let Some(txt) = text_only {
            set_clipboard_text(&txt);
            {
                let mut g = inner.lock().unwrap();
                g.complete(false);
                g.done_banner = Some((
                    "LocalSend".into(),
                    fill(tr("Đã chép chữ từ {0}", "Copied text from {0}"), &[&from_alias]),
                    None,
                ));
            }
            notify_ui(hwnd);
            send_http_status(&mut writer, 204, "No Content");
            return;
        }

        let mut token_map = HashMap::new();
        let mut resp_files = Vec::new();
        for (idx, (fid, fname, size, _)) in parsed_files.into_iter().enumerate() {
            let tok = format!("tok-{idx}-{}", session_id);
            resp_files.push(format!("\"{}\":\"{}\"", json_escape(&fid), json_escape(&tok)));
            token_map.insert(fid, (tok, fname, size));
        }

        {
            let mut g = inner.lock().unwrap();
            g.sessions.insert(
                session_id.clone(),
                PendingSession {
                    files: token_map,
                    total_bytes,
                    received_bytes: 0,
                    completed_files: 0,
                    peer_alias: from_alias.clone(),
                    saved_dir: None,
                    cancelled: false,
                },
            );
        }
        notify_ui(hwnd);

        let json = format!(
            "{{\"sessionId\":\"{}\",\"files\":{{{}}}}}",
            json_escape(&session_id),
            resp_files.join(",")
        );
        send_http_json(&mut writer, 200, &json);
        return;
    }

    if method == "POST" && path == "/api/localsend/v2/upload" {
        let sid = query_param(query, "sessionId").unwrap_or_default();
        let fid = query_param(query, "fileId").unwrap_or_default();
        let tok = query_param(query, "token").unwrap_or_default();

        let (fname, cancel_flag) = {
            let g = inner.lock().unwrap();
            let Some(sess) = g.sessions.get(&sid) else {
                send_http_status(&mut writer, 403, "Invalid session");
                return;
            };
            if sess.cancelled {
                send_http_status(&mut writer, 409, "Cancelled");
                return;
            }
            let Some((expected_tok, fname, _)) = sess.files.get(&fid) else {
                send_http_status(&mut writer, 403, "Invalid file");
                return;
            };
            if expected_tok != &tok {
                send_http_status(&mut writer, 403, "Invalid token");
                return;
            }
            (fname.clone(), g.cancel_flag.clone())
        };

        let dir = downloads_dir();
        let _ = fs::create_dir_all(&dir);
        let dest = unique_path(&dir, &fname);
        let Ok(mut file) = File::create(&dest) else {
            send_http_status(&mut writer, 500, "Cannot create file");
            return;
        };

        let ok = stream_body_to_file(&mut reader, content_len, chunked, &mut file, &cancel_flag, |delta| {
            let mut g = inner.lock().unwrap();
            if let Some(sess) = g.sessions.get_mut(&sid) {
                sess.received_bytes += delta as u64;
                let prog = if sess.total_bytes > 0 {
                    (sess.received_bytes as f32 / sess.total_bytes as f32).clamp(0.0, 1.0)
                } else {
                    0.5
                };
                if g.is_current(&cancel_flag) {
                    g.advance(prog);
                }
            }
            notify_ui(hwnd);
        });

        drop(file);
        if !ok {
            let _ = fs::remove_file(&dest);
            {
                let mut g = inner.lock().unwrap();
                if g.is_current(&cancel_flag) && g.transferring() {
                    g.fail(false, tr("Mất kết nối", "Connection lost").into());
                }
            }
            notify_ui(hwnd);
            send_http_status(&mut writer, 499, "Cancelled");
            return;
        }

        {
            let mut g = inner.lock().unwrap();
            if let Some(sess) = g.sessions.get_mut(&sid) {
                sess.completed_files += 1;
                sess.saved_dir = Some(dir.clone());
                if sess.completed_files >= sess.files.len() {
                    let peer = sess.peer_alias.clone();
                    let count = sess.files.len();
                    g.sessions.remove(&sid);
                    g.complete(false);
                    g.done_banner = Some((
                        "LocalSend".into(),
                        fill(tr("Đã nhận {0} tệp vào Downloads ({1})", "Received {0} files to Downloads ({1})"), &[&count, &peer]),
                        Some(dir),
                    ));
                }
            }
        }
        notify_ui(hwnd);
        send_http_status(&mut writer, 200, "OK");
        return;
    }

    if method == "POST" && path == "/api/localsend/v2/cancel" {
        let sid = query_param(query, "sessionId").unwrap_or_default();
        let mut g = inner.lock().unwrap();
        if let Some(sess) = g.sessions.get_mut(&sid) {
            sess.cancelled = true;
        }
        if g.transfer_protocol == Some(Protocol::LocalSend) {
            g.cancel_flag.store(true, Ordering::Relaxed);
            g.clear_transfer();
        }
        notify_ui(hwnd);
        send_http_status(&mut writer, 200, "OK");
        return;
    }

    send_http_status(&mut writer, 404, "Not Found");
}

fn send_http_status(w: &mut TcpStream, code: u16, msg: &str) {
    let resp = format!("HTTP/1.1 {code} {msg}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = w.write_all(resp.as_bytes());
}

fn send_http_json(w: &mut TcpStream, code: u16, json: &str) {
    let resp = format!(
        "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    let _ = w.write_all(resp.as_bytes());
}

fn read_body_string(reader: &mut BufReader<TcpStream>, content_len: usize, chunked: bool, max_bytes: usize) -> String {
    let mut out = Vec::new();
    let _ = stream_body(reader, content_len, chunked, &AtomicBool::new(false), |chunk| {
        let take = chunk.len().min(max_bytes.saturating_sub(out.len()));
        out.extend_from_slice(&chunk[..take]);
    });
    String::from_utf8_lossy(&out).into_owned()
}

fn stream_body_to_file(
    reader: &mut BufReader<TcpStream>,
    content_len: usize,
    chunked: bool,
    file: &mut File,
    cancel: &AtomicBool,
    mut on_bytes: impl FnMut(usize),
) -> bool {
    let mut write_err = false;
    let ok = stream_body(reader, content_len, chunked, cancel, |chunk| {
        if file.write_all(chunk).is_err() {
            write_err = true;
        } else {
            on_bytes(chunk.len());
        }
    });
    ok && !write_err
}

fn stream_body(
    reader: &mut BufReader<TcpStream>,
    content_len: usize,
    chunked: bool,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]),
) -> bool {
    let mut buf = [0u8; CHUNK_SIZE];
    if chunked {
        loop {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).unwrap_or(0) == 0 {
                return false;
            }
            let hex = size_line.trim().split(';').next().unwrap_or("");
            let Ok(mut rem) = usize::from_str_radix(hex, 16) else { return false };
            if rem == 0 {
                let mut end = String::new();
                let _ = reader.read_line(&mut end);
                return true;
            }
            while rem > 0 {
                if cancel.load(Ordering::Relaxed) {
                    return false;
                }
                let want = rem.min(buf.len());
                let Ok(n) = reader.read(&mut buf[..want]) else { return false };
                if n == 0 {
                    return false;
                }
                on_chunk(&buf[..n]);
                rem -= n;
            }
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else {
        let mut rem = content_len;
        while rem > 0 {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let want = rem.min(buf.len());
            let Ok(n) = reader.read(&mut buf[..want]) else { return false };
            if n == 0 {
                return false;
            }
            on_chunk(&buf[..n]);
            rem -= n;
        }
        true
    }
}

fn perform_send(
    device: &Device,
    items: &[QueuedItem],
    alias: &str,
    fp: &str,
    port: u16,
    cert: Option<&ClientCert>,
    cancel: &AtomicBool,
    on_progress: impl Fn(f32),
) -> Result<(), String> {
    let mut file_entries = Vec::new();
    let mut total_bytes: u64 = 0;

    for (idx, item) in items.iter().enumerate() {
        let fid = format!("f{idx}");
        if let Some(ref txt) = item.text {
            let size = txt.len() as u64;
            total_bytes += size;
            file_entries.push(format!(
                "\"{}\":{{\"id\":\"{}\",\"fileName\":\"message.txt\",\"size\":{},\"fileType\":\"text/plain\",\"preview\":\"{}\"}}",
                fid, fid, size, json_escape(txt)
            ));
        } else {
            total_bytes += item.size;
            file_entries.push(format!(
                "\"{}\":{{\"id\":\"{}\",\"fileName\":\"{}\",\"size\":{},\"fileType\":\"application/octet-stream\"}}",
                fid, fid, json_escape(&item.name), item.size
            ));
        }
    }

    let prep_body = format!(
        "{{\"info\":{},\"files\":{{{}}}}}",
        device_info_json(alias, fp, port, None),
        file_entries.join(",")
    );

    let (status, resp_body) = http_post_bytes(
        &device.ip,
        device.port,
        device.https,
        "/api/localsend/v2/prepare-upload",
        "application/json",
        prep_body.as_bytes(),
        cert,
    )?;

    if status == 204 {
        return Ok(());
    }
    if status == 403 {
        return Err(tr("Thiết bị từ chối", "Declined").into());
    }
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }

    let Ok(root) = JsonObject::Parse(&HSTRING::from(&resp_body)) else {
        return Err("Invalid response".into());
    };
    let sid = json_str(&root, "sessionId").ok_or_else(|| "Missing sessionId".to_string())?;
    let files_map = root.GetNamedObject(&HSTRING::from("files")).map_err(|_| "Missing files".to_string())?;

    let mut sent_bytes: u64 = 0;
    for (idx, item) in items.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(tr("Đã hủy", "Cancelled").into());
        }
        let fid = format!("f{idx}");
        let Some(tok) = json_str(&files_map, &fid) else { continue };
        let path_query = format!(
            "/api/localsend/v2/upload?sessionId={}&fileId={}&token={}",
            url_encode(&sid),
            url_encode(&fid),
            url_encode(&tok)
        );

        if let Some(ref txt) = item.text {
            let (st, _) = http_post_bytes(
                &device.ip,
                device.port,
                device.https,
                &path_query,
                "text/plain",
                txt.as_bytes(),
                cert,
            )?;
            if st != 200 {
                return Err(format!("Upload HTTP {st}"));
            }
            sent_bytes += txt.len() as u64;
        } else if let Some(ref p) = item.path {
            http_upload_file(
                &device.ip,
                device.port,
                device.https,
                &path_query,
                p,
                item.size,
                cert,
                cancel,
                |delta| {
                    sent_bytes += delta as u64;
                    on_progress(if total_bytes > 0 { sent_bytes as f32 / total_bytes as f32 } else { 1.0 });
                },
            )?;
        }
    }
    Ok(())
}

struct ClientCert {
    ctx_addr: usize,
    hprov: usize,
    container: Vec<u16>,
    fingerprint: String,
}

impl Drop for ClientCert {
    fn drop(&mut self) {
        unsafe {
            if self.ctx_addr != 0 {
                let _ = CertFreeCertificateContext(Some(self.ctx_addr as *const CERT_CONTEXT));
            }
            if self.hprov != 0 {
                let _ = CryptReleaseContext(self.hprov, 0);
            }
            let mut tmp: usize = 0;
            let _ = CryptAcquireContextW(
                &mut tmp,
                PCWSTR(self.container.as_ptr()),
                None,
                PROV_RSA_AES,
                CRYPT_DELETEKEYSET | CRYPT_SILENT,
            );
        }
    }
}

impl ClientCert {
    fn create() -> Option<Self> {
        let name = format!("puw-notch-ls-{}", std::process::id());
        let mut container: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut hprov: usize = 0;
            let mut ok = CryptAcquireContextW(
                &mut hprov,
                PCWSTR(container.as_ptr()),
                None,
                PROV_RSA_AES,
                CRYPT_NEWKEYSET | CRYPT_SILENT,
            );
            if ok.is_err() {
                ok = CryptAcquireContextW(
                    &mut hprov,
                    PCWSTR(container.as_ptr()),
                    None,
                    PROV_RSA_AES,
                    CRYPT_SILENT,
                );
            }
            if ok.is_err() || hprov == 0 {
                return None;
            }
            let mut hkey = 0usize;
            if CryptGenKey(
                hprov,
                ALG_ID(AT_KEYEXCHANGE.0),
                CRYPT_KEY_FLAGS((2048 << 16) | CRYPT_EXPORTABLE.0),
                &mut hkey,
            )
            .is_err()
            {
                let _ = CryptReleaseContext(hprov, 0);
                return None;
            }
            let _ = CryptDestroyKey(hkey);

            let mut encoded_len = 0u32;
            let dn = w!("CN=LocalSend User");
            if CertStrToNameW(X509_ASN_ENCODING, dn, CERT_X500_NAME_STR, None, None, &mut encoded_len, None).is_err() || encoded_len == 0 {
                let _ = CryptReleaseContext(hprov, 0);
                return None;
            }
            let mut dn_buf = vec![0u8; encoded_len as usize];
            if CertStrToNameW(X509_ASN_ENCODING, dn, CERT_X500_NAME_STR, None, Some(dn_buf.as_mut_ptr()), &mut encoded_len, None).is_err() {
                let _ = CryptReleaseContext(hprov, 0);
                return None;
            }
            let subject = CRYPT_INTEGER_BLOB {
                cbData: encoded_len,
                pbData: dn_buf.as_mut_ptr(),
            };
            let kpi = CRYPT_KEY_PROV_INFO {
                pwszContainerName: windows::core::PWSTR(container.as_mut_ptr()),
                pwszProvName: windows::core::PWSTR::null(),
                dwProvType: PROV_RSA_AES,
                dwFlags: CRYPT_KEY_FLAGS(CRYPT_SILENT),
                cProvParam: 0,
                rgProvParam: std::ptr::null_mut(),
                dwKeySpec: AT_KEYEXCHANGE.0,
            };
            let sig_alg = CRYPT_ALGORITHM_IDENTIFIER {
                pszObjId: windows::core::PSTR(s!("1.2.840.113549.1.1.11").as_ptr() as _),
                Parameters: CRYPT_INTEGER_BLOB::default(),
            };
            let ctx = CertCreateSelfSignCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(hprov)),
                &subject,
                CERT_CREATE_SELFSIGN_FLAGS(0),
                Some(&kpi),
                Some(&sig_alg),
                None,
                None,
                None,
            );
            if ctx.is_null() {
                let _ = CryptReleaseContext(hprov, 0);
                return None;
            }
            let der = std::slice::from_raw_parts((*ctx).pbCertEncoded, (*ctx).cbCertEncoded as usize);
            let fingerprint = sha256_hex(der);
            Some(Self {
                ctx_addr: ctx as usize,
                hprov,
                container,
                fingerprint,
            })
        }
    }

    unsafe fn set_on_request(&self, req: *mut std::ffi::c_void) {
        let bytes = std::slice::from_raw_parts(self.ctx_addr as *const u8, size_of::<CERT_CONTEXT>());
        let _ = WinHttpSetOption(Some(req), WINHTTP_OPTION_CLIENT_CERT_CONTEXT, Some(bytes));
    }
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (dst, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(v);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

unsafe extern "system" fn winhttp_status_cb(
    _h: *mut std::ffi::c_void,
    _ctx: usize,
    status: u32,
    info: *mut std::ffi::c_void,
    info_len: u32,
) {
    if status == WINHTTP_CALLBACK_STATUS_SECURE_FAILURE && !info.is_null() && info_len >= 4 {
        let flags = *(info as *const u32);
        system::log(&format!("localsend: tls secure_failure flags=0x{flags:08x}"));
    }
}

struct WinHttpHandle(*mut std::ffi::c_void);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpSetStatusCallback(self.0, None, 0, 0);
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

unsafe fn winhttp_open_session(tls12_only: bool) -> Result<WinHttpHandle, String> {
    let session = WinHttpHandle(WinHttpOpen(
        w!("PUW-Notch/1.0"),
        WINHTTP_ACCESS_TYPE_NO_PROXY,
        PCWSTR::null(),
        PCWSTR::null(),
        0,
    ));
    if session.0.is_null() {
        return Err("WinHttpOpen failed".into());
    }
    let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 30_000, 65_000);
    let protos = if tls12_only {
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2
    } else {
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3
    };
    if WinHttpSetOption(
        Some(session.0),
        WINHTTP_OPTION_SECURE_PROTOCOLS,
        Some(&protos.to_ne_bytes()),
    )
    .is_err()
        && !tls12_only
    {
        let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2;
        let _ = WinHttpSetOption(
            Some(session.0),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            Some(&tls12.to_ne_bytes()),
        );
    }
    Ok(session)
}

unsafe fn winhttp_open_post(
    session: *mut std::ffi::c_void,
    host: &str,
    port: u16,
    https: bool,
    path: &str,
    cert: Option<&ClientCert>,
) -> Result<(WinHttpHandle, WinHttpHandle), String> {
    let host_w: Vec<u16> = host.encode_utf16().chain(Some(0)).collect();
    let conn = WinHttpHandle(WinHttpConnect(session, PCWSTR(host_w.as_ptr()), port, 0));
    if conn.0.is_null() {
        return Err("WinHttpConnect failed".into());
    }
    let path_w: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let flags = if https {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    let req = WinHttpHandle(WinHttpOpenRequest(
        conn.0,
        w!("POST"),
        PCWSTR(path_w.as_ptr()),
        PCWSTR::null(),
        PCWSTR::null(),
        std::ptr::null(),
        flags,
    ));
    if req.0.is_null() {
        return Err("WinHttpOpenRequest failed".into());
    }
    if https {
        let _ = WinHttpSetStatusCallback(
            req.0,
            Some(winhttp_status_cb),
            WINHTTP_CALLBACK_FLAG_SECURE_FAILURE,
            0,
        );
        // SECURITY_FLAG_IGNORE_ALL_CERT_ERRORS: UNKNOWN_CA (0x100) | WRONG_USAGE (0x200) | CN_INVALID (0x1000) | DATE_INVALID (0x2000)
        let sec_flags: u32 = 0x0000_3300;
        let _ = WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_SECURITY_FLAGS,
            Some(&sec_flags.to_ne_bytes()),
        );
        if let Some(c) = cert {
            c.set_on_request(req.0);
        } else {
            let _ = WinHttpSetOption(Some(req.0), WINHTTP_OPTION_CLIENT_CERT_CONTEXT, None);
        }
    }
    Ok((conn, req))
}

fn http_post_bytes(
    host: &str,
    port: u16,
    https: bool,
    path: &str,
    content_type: &str,
    body: &[u8],
    cert: Option<&ClientCert>,
) -> Result<(u32, String), String> {
    for tls12_only in [false, true] {
        let res = unsafe { http_post_bytes_once(host, port, https, path, content_type, body, cert, tls12_only) };
        match res {
            Ok(v) => return Ok(v),
            Err((12175, _)) if https && !tls12_only => continue,
            Err((_, msg)) => return Err(msg),
        }
    }
    unreachable!()
}

unsafe fn http_post_bytes_once(
    host: &str,
    port: u16,
    https: bool,
    path: &str,
    content_type: &str,
    body: &[u8],
    cert: Option<&ClientCert>,
    tls12_only: bool,
) -> Result<(u32, String), (u32, String)> {
    let session = winhttp_open_session(tls12_only).map_err(|m| (0, m))?;
    let (_conn, req) = winhttp_open_post(session.0, host, port, https, path, cert).map_err(|m| (0, m))?;
    let hdr = format!("Content-Type: {content_type}\r\n");
    let hdr_w: Vec<u16> = hdr.encode_utf16().collect();
    let mut send_ok = WinHttpSendRequest(
        req.0,
        Some(&hdr_w),
        Some(body.as_ptr().cast()),
        body.len() as u32,
        body.len() as u32,
        0,
    );
    if send_ok.is_err() && https && GetLastError().0 == 12044 {
        if let Some(c) = cert {
            c.set_on_request(req.0);
        } else {
            let _ = WinHttpSetOption(Some(req.0), WINHTTP_OPTION_CLIENT_CERT_CONTEXT, None);
        }
        send_ok = WinHttpSendRequest(
            req.0,
            Some(&hdr_w),
            Some(body.as_ptr().cast()),
            body.len() as u32,
            body.len() as u32,
            0,
        );
    }
    if send_ok.is_err() {
        let err = GetLastError().0;
        system::log(&format!("localsend: winhttp failed err={err} tls12={tls12_only} host={host}:{port} https={https} path={path}"));
        return Err((err, format!("{} ({err})", tr("Không kết nối được", "Connection failed"))));
    }
    if WinHttpReceiveResponse(req.0, std::ptr::null_mut()).is_err() {
        let err = GetLastError().0;
        system::log(&format!("localsend: winhttp recv failed err={err} tls12={tls12_only} host={host}:{port} https={https} path={path}"));
        return Err((err, format!("{} ({err})", tr("Không kết nối được", "Connection failed"))));
    }
    let status = query_winhttp_status(req.0);
    let text = read_winhttp_response(req.0);
    Ok((status, text))
}

fn http_upload_file(
    host: &str,
    port: u16,
    https: bool,
    path: &str,
    file_path: &Path,
    size: u64,
    cert: Option<&ClientCert>,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(usize),
) -> Result<(), String> {
    let mut file = File::open(file_path).map_err(|_| tr("Không mở được tệp", "Cannot open file").to_string())?;
    unsafe {
        let session = winhttp_open_session(false)?;
        let (_conn, req) = winhttp_open_post(session.0, host, port, https, path, cert)?;
        let hdr: Vec<u16> = "Content-Type: application/octet-stream\r\n".encode_utf16().collect();
        let total_len = size.min(u32::MAX as u64) as u32;
        let mut send_ok = WinHttpSendRequest(req.0, Some(&hdr), None, 0, total_len, 0);
        if send_ok.is_err() && https && GetLastError().0 == 12044 {
            if let Some(c) = cert {
                c.set_on_request(req.0);
            } else {
                let _ = WinHttpSetOption(Some(req.0), WINHTTP_OPTION_CLIENT_CERT_CONTEXT, None);
            }
            send_ok = WinHttpSendRequest(req.0, Some(&hdr), None, 0, total_len, 0);
        }
        if send_ok.is_err() {
            let err = GetLastError().0;
            system::log(&format!("localsend: winhttp upload start err={err} host={host}:{port} https={https} path={path}"));
            return Err(format!("{} ({err})", tr("Gửi thất bại", "Send failed")));
        }

        let mut buf = [0u8; CHUNK_SIZE];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(tr("Đã hủy", "Cancelled").into());
            }
            let n = file.read(&mut buf).map_err(|_| "Read error".to_string())?;
            if n == 0 {
                break;
            }
            let mut written = 0u32;
            if WinHttpWriteData(req.0, Some(buf.as_ptr().cast()), n as u32, &mut written).is_err() {
                let err = GetLastError().0;
                system::log(&format!("localsend: winhttp write err={err} host={host}:{port}"));
                return Err(format!("{} ({err})", tr("Mất kết nối", "Connection lost")));
            }
            on_chunk(written as usize);
        }
        if WinHttpReceiveResponse(req.0, std::ptr::null_mut()).is_err() {
            let err = GetLastError().0;
            system::log(&format!("localsend: winhttp upload end err={err} host={host}:{port}"));
            return Err(format!("{} ({err})", tr("Gửi thất bại", "Send failed")));
        }
        let status = query_winhttp_status(req.0);
        if status != 200 {
            return Err(format!("Upload HTTP {status}"));
        }
        Ok(())
    }
}

unsafe fn query_winhttp_status(req: *mut std::ffi::c_void) -> u32 {
    let mut code = 0u32;
    let mut len = size_of::<u32>() as u32;
    let ok = WinHttpQueryHeaders(
        req,
        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
        PCWSTR::null(),
        Some((&mut code as *mut u32).cast()),
        &mut len,
        std::ptr::null_mut(),
    );
    if ok.is_ok() { code } else { 0 }
}

unsafe fn read_winhttp_response(req: *mut std::ffi::c_void) -> String {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let mut read = 0u32;
        if WinHttpReadData(req, buf.as_mut_ptr().cast(), buf.len() as u32, &mut read).is_err() || read == 0 {
            break;
        }
        out.extend_from_slice(&buf[..read as usize]);
        if out.len() > 256 * 1024 {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn open_file_dialog() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        if let Ok(dialog) = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER) {
            if let Ok(opts) = dialog.GetOptions() {
                let _ = dialog.SetOptions(opts | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST);
            }
            if dialog.Show(None).is_ok() {
                if let Ok(results) = dialog.GetResults() {
                    let count = results.GetCount().unwrap_or(0);
                    for i in 0..count {
                        if let Ok(item) = results.GetItemAt(i) {
                            if let Ok(pw) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                                if let Ok(s) = pw.to_string() {
                                    paths.push(PathBuf::from(s));
                                }
                                CoTaskMemFree(Some(pw.0 as _));
                            }
                        }
                    }
                }
            }
        }
        if com {
            CoUninitialize();
        }
    }
    paths
}

pub fn read_clipboard_text() -> Option<String> {
    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let mut out = None;
        if let Ok(h) = GetClipboardData(CF_UNICODETEXT.0 as u32) {
            let ptr = GlobalLock(HGLOBAL(h.0));
            if !ptr.is_null() {
                let wptr = ptr as *const u16;
                let mut len = 0usize;
                while *wptr.add(len) != 0 && len < 65536 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(wptr, len);
                out = Some(String::from_utf16_lossy(slice));
                let _ = GlobalUnlock(HGLOBAL(h.0));
            }
        }
        let _ = CloseClipboard();
        out
    }
}

fn set_clipboard_text(text: &str) {
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let bytes = wide.len() * size_of::<u16>();
    unsafe {
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
            let ptr = GlobalLock(hmem);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr as *mut u16, wide.len());
                let _ = GlobalUnlock(hmem);
                let _ = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

fn json_str(obj: &JsonObject, key: &str) -> Option<String> {
    obj.GetNamedString(&HSTRING::from(key)).ok().map(|s| s.to_string())
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn sanitize_filename(raw: &str) -> String {
    let cleaned = raw.replace('\\', "/");
    let base = Path::new(&cleaned)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base: String = base
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    if base.is_empty() || base == "." || base == ".." {
        "file".into()
    } else {
        base
    }
}

fn downloads_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads"))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(name).file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    for i in 1..1000 {
        let next = match ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let p = dir.join(next);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}-{}", Instant::now().elapsed().as_millis()))
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{} KB", (bytes / 1024).max(1))
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_strictly_idle_when_created() {
        let ls = LocalSend::new(HWND::default());
        let snap = ls.snapshot();
        assert!(!ls.is_active(), "neither protocol may run when page is closed");
        assert!(snap.localsend_on && snap.wireferry_on);
        assert!(snap.devices.is_empty());
        assert!(ls.bubble_progress().is_none());
    }

    const PHONE: &str = "192.168.1.20:41818";

    fn both_running() -> LocalSend {
        let ls = LocalSend::new(HWND::default());
        {
            let mut g = ls.inner.lock().unwrap();
            (g.ls_active, g.wf_active) = (true, true);
        }
        ls
    }

    fn bridge(ls: &LocalSend) -> WireFerryBridge {
        WireFerryBridge { inner: ls.inner.clone(), hwnd: 0 }
    }

    fn peer(uuid: &str, name: &str, version: &str, addrs: &[&str]) -> wireferry::PeerInfo {
        wireferry::PeerInfo {
            uuid: uuid.into(),
            name: name.into(),
            os: "android".into(),
            version: version.into(),
            addrs: addrs.iter().map(|addr| addr.parse().unwrap()).collect(),
        }
    }

    fn localsend_device(id: &str, alias: &str, ip: &str) -> Device {
        let json = format!(r#"{{"alias":"{alias}","fingerprint":"{id}","port":53317,"version":"2.1"}}"#);
        parse_peer_json(&json, ip, "me").unwrap().0
    }

    fn rows(ls: &LocalSend) -> Vec<(String, Protocol)> {
        ls.snapshot().devices.into_iter().map(|d| (d.alias, d.protocol)).collect()
    }

    fn offer() -> wireferry::Incoming {
        wireferry::Incoming { from_alias: "Phone".into(), os: "ios".into(), file_count: 2, total_bytes: 9, text_preview: None }
    }

    fn received() -> wireferry::Received {
        wireferry::Received { peer_name: "Phone".into(), file_count: 2, text: None, saved_dir: Some("in".into()) }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("puw-share-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("album/deep")).unwrap();
            fs::write(dir.join("a.txt"), b"abc").unwrap();
            fs::write(dir.join("album/deep/b.txt"), b"four").unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn one_machine_shows_a_row_for_each_protocol_in_a_stable_order() {
        let ls = both_running();
        let wf = bridge(&ls);
        wireferry::IncomingHandler::discovered(&wf, peer("wf-1", "phone", "0.2.1", &[PHONE]));
        upsert_device(&ls.inner, localsend_device("ls-2", "Zed", "192.168.1.9"), 0);
        upsert_device(&ls.inner, localsend_device("ls-1", "Phone", "192.168.1.20"), 0);
        let expected = [("Phone".to_string(), Protocol::LocalSend), ("phone".to_string(), Protocol::WireFerry), ("Zed".to_string(), Protocol::LocalSend)];
        assert_eq!(rows(&ls), expected);
        wireferry::IncomingHandler::discovered(&wf, peer("wf-1", "phone", "0.2.1", &[PHONE]));
        upsert_device(&ls.inner, localsend_device("ls-new", "Phone", "192.168.1.20"), 0);
        assert_eq!(rows(&ls), expected, "hearing a device again moves and repeats nothing");
        let phone = ls.snapshot().devices.remove(1);
        assert_eq!((phone.model.as_str(), phone.device_type, phone.ip.as_str(), phone.port), ("Android", DeviceType::Mobile, "192.168.1.20", 41818));
    }

    #[test]
    fn a_direct_connection_never_loses_the_addresses_heard_over_udp() {
        let ls = both_running();
        let wf = bridge(&ls);
        let shown = || {
            let d = ls.snapshot().devices.remove(0);
            (d.version, d.ip, d.addrs.iter().map(SocketAddr::to_string).collect::<Vec<_>>())
        };
        let hear = |version: &str, addrs: &[&str]| wireferry::IncomingHandler::discovered(&wf, peer("wf-1", "Phone", version, addrs));
        hear("0.2.1", &[PHONE, "10.0.0.2:41818"]);
        hear("", &["10.0.0.2:41818"]);
        assert_eq!(shown(), ("0.2.1".into(), "192.168.1.20".into(), vec![PHONE.into(), "10.0.0.2:41818".into()]));
        hear("", &["10.0.0.9:41818"]);
        assert_eq!(shown(), ("0.2.1".into(), "10.0.0.9".into(), vec!["10.0.0.9:41818".into(), PHONE.into(), "10.0.0.2:41818".into()]));
        hear("0.2.1", &["10.0.0.2:5000"]);
        assert_eq!(shown().2, ["10.0.0.2:5000", "10.0.0.9:41818", PHONE], "a new port replaces the old one");
    }

    #[test]
    fn protocols_turned_off_stay_off_when_the_page_opens() {
        let mut ls = LocalSend::new(HWND::default());
        ls.set_protocols(false, false);
        ls.set_page_open(true);
        assert!(!ls.is_active());
        ls.recheck_idle();
        assert!(!ls.is_active());
        let snap = ls.snapshot();
        assert!(!snap.localsend_on && !snap.wireferry_on);
        let mut g = ls.inner.lock().unwrap();
        let wanted = |g: &Inner| (g.wanted(Protocol::LocalSend), g.wanted(Protocol::WireFerry));
        g.share_wireferry = true;
        assert_eq!(wanted(&g), (false, true));
        (g.share_localsend, g.share_wireferry) = (true, false);
        assert_eq!(wanted(&g), (true, false));
    }

    #[test]
    fn a_closed_page_keeps_only_the_protocol_that_is_still_transferring() {
        let ls = LocalSend::new(HWND::default());
        let mut g = ls.inner.lock().unwrap();
        for (protocol, wanted) in [(Protocol::LocalSend, [true, false]), (Protocol::WireFerry, [false, true])] {
            let both = |g: &Inner| [Protocol::LocalSend, Protocol::WireFerry].map(|p| g.wanted(p));
            g.begin(protocol, true);
            assert_eq!(both(&g), wanted);
            g.complete(true);
            assert_eq!(both(&g), [false; 2]);
            g.fail(true, "x".into());
            assert_eq!(both(&g), [false; 2]);
        }
    }

    #[test]
    fn stopping_one_protocol_forgets_only_its_devices() {
        let mut ls = both_running();
        wireferry::IncomingHandler::discovered(&bridge(&ls), peer("wf-1", "Phone", "1", &[PHONE]));
        upsert_device(&ls.inner, localsend_device("ls-1", "Phone", "192.168.1.20"), 0);
        let stop = Arc::new(AtomicBool::new(false));
        ls.wf_stop = Some(stop.clone());
        ls.stop_wireferry();
        assert!(stop.load(Ordering::Relaxed) && ls.wf_stop.is_none());
        assert_eq!(rows(&ls), [("Phone".to_string(), Protocol::LocalSend)]);
        wireferry::IncomingHandler::discovered(&bridge(&ls), peer("wf-1", "Phone", "1", &[PHONE]));
        assert_eq!(ls.snapshot().devices.len(), 1, "a late packet does not bring it back");
        ls.ls_stop = Some(stop);
        ls.stop_localsend();
        assert!(ls.snapshot().devices.is_empty());
    }

    #[test]
    fn files_and_folders_can_be_queued_and_a_folder_is_read_only_when_sending() {
        let dir = TempDir::new("queue");
        let mut ls = LocalSend::new(HWND::default());
        ls.queue_files(vec![dir.0.join("a.txt"), dir.0.join("album"), dir.0.join("missing")]);
        let queued = ls.snapshot().queued;
        let shown: Vec<(&str, u64, bool)> = queued.iter().map(|q| (q.name.as_str(), q.size, q.is_dir)).collect();
        assert_eq!(shown, [("a.txt", 3, false), ("album", 0, true)]);
        let never = AtomicBool::new(false);
        let sent = expand_folders(&queued, &never).unwrap();
        let sent: Vec<(&str, u64, bool)> = sent.iter().map(|q| (q.name.as_str(), q.size, q.is_dir)).collect();
        assert_eq!(sent, [("a.txt", 3, false), ("album/deep/b.txt", 4, false)]);
        fs::remove_file(dir.0.join("album/deep/b.txt")).unwrap();
        assert_eq!(expand_folders(&queued[1..], &never).map(|q| q.len()).map_err(|e| wireferry_error(&e)), Err("Không có gì để gửi".into()));
    }

    #[test]
    fn files_dropped_during_a_transfer_wait_for_the_next_one() {
        let dir = TempDir::new("during");
        let mut ls = LocalSend::new(HWND::default());
        ls.queue_files(vec![dir.0.join("a.txt")]);
        let cancel = ls.inner.lock().unwrap().begin(Protocol::WireFerry, true);
        ls.queue_files(vec![dir.0.join("album")]);
        show_send_progress(&ls.inner, &cancel, 0.6, 0);
        show_send_progress(&ls.inner, &cancel, 0.2, 0);
        assert_eq!(ls.snapshot().transfer.unwrap().progress, 0.6);
        let phone = localsend_device("x", "Phone", "192.168.1.20");
        finish_send(&ls.inner, &cancel, &phone, 1, Ok(()), 0);
        let snap = ls.snapshot();
        assert!(snap.transfer.unwrap().done);
        assert_eq!(snap.queued.iter().map(|q| q.name.as_str()).collect::<Vec<_>>(), ["album"]);
        assert_eq!(ls.take_done_banner(), Some(("LocalSend".into(), "Đã gửi xong sang Phone".into(), None)));
    }

    #[test]
    fn a_cancelled_send_never_touches_the_transfer_after_it() {
        let mut ls = LocalSend::new(HWND::default());
        let old = ls.inner.lock().unwrap().begin(Protocol::WireFerry, true);
        ls.cancel_transfer();
        assert!(old.load(Ordering::Relaxed));
        let phone = localsend_device("x", "Phone", "192.168.1.20");
        finish_send(&ls.inner, &old, &phone, 1, Err("late".into()), 0);
        assert!(ls.snapshot().transfer.is_none());
        ls.inner.lock().unwrap().begin(Protocol::LocalSend, false);
        show_send_progress(&ls.inner, &old, 0.9, 0);
        finish_send(&ls.inner, &old, &phone, 1, Err("late".into()), 0);
        let now = ls.snapshot().transfer.unwrap();
        assert!(!now.sending && now.progress == 0.0 && now.error.is_none());
    }

    #[test]
    fn the_button_mask_has_a_bit_for_each_part() {
        let off = Snapshot { localsend_on: false, wireferry_on: false, ..Snapshot::default() };
        assert_eq!(off.button_mask(), 0);
        assert_eq!(Snapshot::default().button_mask(), 8 | 16);
        assert_eq!(Snapshot { localsend_on: true, ..off.clone() }.button_mask(), 8);
        assert_eq!(Snapshot { wireferry_on: true, ..off.clone() }.button_mask(), 16);
        let item = QueuedItem { name: "a".into(), size: 1, path: None, text: None, is_dir: false };
        assert_eq!(Snapshot { queued: vec![item], ..off.clone() }.button_mask(), 1);
        let transfer = Transfer { sending: true, progress: 0.0, done: false, error: None };
        assert_eq!(Snapshot { transfer: Some(transfer), ..off.clone() }.button_mask(), 2);
        let incoming = Incoming { protocol: Protocol::WireFerry, from_alias: "a".into(), from_type: DeviceType::Mobile, file_count: 1, total_bytes: 1, text_preview: None };
        assert_eq!(Snapshot { incoming: Some(incoming), ..off }.button_mask(), 4);
    }

    #[test]
    fn an_accepted_wireferry_offer_runs_to_its_banner() {
        use wireferry::IncomingHandler;
        let mut ls = both_running();
        let wf = bridge(&ls);
        let (tx, answer) = mpsc::channel();
        wf.ask("p/1", offer(), tx);
        let asked = ls.snapshot().incoming.unwrap();
        assert_eq!((asked.protocol, asked.from_type, asked.file_count), (Protocol::WireFerry, DeviceType::Mobile, 2));
        let (tx, second) = mpsc::channel();
        wf.ask("p/2", offer(), tx);
        assert_eq!(second.recv(), Ok(false), "one question at a time");
        ls.respond_incoming(true);
        ls.respond_incoming(false);
        assert_eq!(answer.recv(), Ok(true));
        let (tx, third) = mpsc::channel();
        wf.ask("p/3", offer(), tx);
        assert_eq!(third.recv(), Ok(false), "busy receiving");
        wf.progress("p/1", 0.5);
        wf.progress("p/1", 0.4);
        wf.progress("p/2", 0.9);
        let snap = ls.snapshot();
        assert!(snap.incoming.is_none());
        assert_eq!(snap.transfer.unwrap().progress, 0.5);
        wf.finished("p/2", Err("declined".into()));
        assert!(ls.snapshot().transfer.unwrap().error.is_none());
        wf.finished("p/1", Ok(received()));
        assert!(ls.snapshot().transfer.unwrap().done);
        assert_eq!(ls.take_done_banner(), Some(("WireFerry".into(), "Đã nhận 2 tệp vào Downloads (Phone)".into(), Some("in".into()))));
    }

    #[test]
    fn a_wireferry_offer_that_goes_away_leaves_no_error_and_a_broken_one_does() {
        use wireferry::IncomingHandler;
        let mut ls = both_running();
        let wf = bridge(&ls);
        let ask = |id: &str| {
            let (tx, answer) = mpsc::channel();
            wf.ask(id, offer(), tx);
            answer
        };
        let _held = ask("p/1");
        wf.finished("p/1", Err("stopped".into()));
        let snap = ls.snapshot();
        assert!(snap.incoming.is_none() && snap.transfer.is_none());

        let answer = ask("p/2");
        ls.respond_incoming(false);
        wf.finished("p/2", Err("declined".into()));
        assert_eq!(answer.recv(), Ok(false));
        assert!(ls.snapshot().transfer.is_none());

        let _held = ask("p/3");
        ls.respond_incoming(true);
        wf.finished("p/3", Err("the sender stopped the transfer".into()));
        assert_eq!(ls.snapshot().transfer.unwrap().error.as_deref(), Some("Đã dừng truyền"));

        let _held = ask("p/4");
        ls.respond_incoming(true);
        ls.cancel_transfer();
        wf.finished("p/4", Err("Cancelled by the receiver".into()));
        assert!(ls.snapshot().transfer.is_none(), "our own cancel is not an error");
        assert!(ls.take_done_banner().is_none());
    }

    #[test]
    fn wireferry_errors_are_told_in_the_language_of_the_app() {
        crate::i18n::set_lang(crate::i18n::Lang::En);
        for (raw, shown) in [
            ("declined", "Declined"),
            ("no response", "No response"),
            ("cancelled", "Cancelled"),
            ("Cancelled by the receiver", "Cancelled"),
            ("stopped", "Transfer stopped"),
            ("timed out", "Timed out"),
            ("WireFerry couldn't confirm this PC", "Device identity changed"),
            ("Transfer incomplete", "Transfer incomplete"),
            ("nothing to send", "Nothing to send"),
            ("invalid message", "Text is too long"),
            ("LANShare version mismatch: this PC has 0.1", "Unsupported version"),
            ("connection timed out", "Connection failed"),
            ("failed to fill whole buffer", "Connection lost"),
            ("a.txt: denied (os error 5)", "a.txt: denied (os error 5)"),
        ] {
            assert_eq!(wireferry_error(raw), shown, "{raw}");
        }
        for (code, shown) in [(10061, "Connection failed"), (10054, "Connection lost")] {
            assert_eq!(wireferry_error(&std::io::Error::from_raw_os_error(code).to_string()), shown);
        }
    }

    #[test]
    fn sanitizes_traversal_and_illegal_chars() {
        assert_eq!(sanitize_filename("../../evil/secret.txt"), "secret.txt");
        assert_eq!(sanitize_filename("C:\\Users\\a\\photo:1.jpg"), "photo_1.jpg");
        assert_eq!(sanitize_filename(".."), "file");
    }

    #[test]
    fn parses_query_params_and_json_escape() {
        let q = "sessionId=abc&fileId=f%201&token=xyz";
        assert_eq!(query_param(q, "sessionId").as_deref(), Some("abc"));
        assert_eq!(query_param(q, "fileId").as_deref(), Some("f 1"));
        assert_eq!(query_param(q, "token").as_deref(), Some("xyz"));
        assert_eq!(json_escape("a\"b\\c\n"), "a\\\"b\\\\c\\n");
    }

    #[test]
    fn parses_peer_announcement_and_ignores_self() {
        let json = r#"{"alias":"iPhone","deviceModel":"iPhone 15","deviceType":"mobile","fingerprint":"peer-1","port":53317,"protocol":"https","announce":true}"#;
        let (dev, reply) = parse_peer_json(json, "192.168.1.20", "self-fp").unwrap();
        assert_eq!(dev.alias, "iPhone");
        assert_eq!(dev.device_type, DeviceType::Mobile);
        assert!(dev.https);
        assert!(reply);
        assert!(parse_peer_json(json, "192.168.1.20", "peer-1").is_none());
    }

    #[test]
    fn computes_sha256_hex_and_creates_self_signed_cert() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let cert = ClientCert::create().expect("CryptoAPI self-signed cert should succeed");
        assert_eq!(cert.fingerprint.len(), 64);
    }
}
