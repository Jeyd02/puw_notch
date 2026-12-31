use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket};
use std::os::windows::io::{AsRawSocket, FromRawSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use snow::params::DHChoice;
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::{Builder, HandshakeState, TransportState};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{GetIpAddrTable, MIB_IPADDRROW_XP, MIB_IPADDRTABLE};
use windows::Win32::Networking::WinSock::{
    bind, setsockopt, WSAPoll, WSASocketW, AF_INET, IN_ADDR, IPPROTO_UDP, POLLRDNORM, POLLWRNORM,
    SOCKADDR_IN, SOCKET, SOCK_DGRAM, SOL_SOCKET, SO_BROADCAST, SO_REUSEADDR, WSAPOLLFD,
    WSAPOLL_EVENT_FLAGS, WSA_FLAG_NO_HANDLE_INHERIT, WSA_FLAG_OVERLAPPED,
};
use windows::Win32::Security::Cryptography::{
    BCryptGenRandom, CryptProtectData, CryptUnprotectData, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

use crate::jsonedit::{compact, parse, pretty, J};
use crate::localsend::unique_path;
use crate::system;

pub const DISCOVERY_PORT: u16 = 41816;
pub const TRANSFER_PORT: u16 = 41818;

const MAGIC: [u8; 4] = *b"LANS";
const PROTOCOL: u32 = 1;
const APP: &str = "lanshare";
const OS: &str = "windows";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const NOISE_PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const DPAPI_ENTROPY: &[u8] = b"PuwNotch WireFerry identity";

const KIND_TRANSFER: u8 = 1;
const KIND_MESSAGE: u8 = 2;
const KIND_COWORK: u8 = 4;
const KIND_CHANGE: u8 = 5;
const KIND_RESUME: u8 = 6;
const KIND_PAIR: u8 = 7;
const KIND_CONTACT: u8 = 8;

const CHUNK_SIZE: usize = 1024 * 1024;
const MAX_CHUNK: u32 = 16 << 20;
const FRAME_LEN: usize = 16;
const END_ITEM: u32 = u32::MAX;
const MAX_STREAMS: u32 = 16;
const MAX_ITEMS: usize = 2_000_000;
const MAX_HEADER: usize = 64 << 20;
const MAX_TEXT: usize = 64 * 1024;
const MAX_TEXT_REQUEST: usize = 6 * MAX_TEXT + 4096;
const MAX_SMALL_REQUEST: usize = 4096;
const MAX_PATH_BYTES: usize = 4096;
const MAX_COMPONENT_BYTES: usize = 255;
const MAX_RECORD: usize = 65535;
const TAG: usize = 16;
const MAX_PLAIN: usize = MAX_RECORD - TAG;
const MAX_NAME_CHARS: usize = 64;
const MAX_ADDRESSES: usize = 16;
const MAX_PEERS: usize = 4096;
const MAX_CONNECTIONS: usize = 64;
const MAX_RECENT_TEXTS: usize = 64;
const PREVIEW_CHARS: usize = 200;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(110);
const STALL_TIMEOUT: Duration = Duration::from_secs(120);
const LINGER_TIMEOUT: Duration = Duration::from_secs(2);
const FINISHED_TTL: Duration = Duration::from_secs(30);
const ANNOUNCE_EVERY: Duration = Duration::from_secs(5);
const GREET_AGAIN_AFTER: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

const UNCONFIRMED: &str = "WireFerry couldn't confirm this PC";
const DECLINED: &str = "declined";
const NO_RESPONSE: &str = "no response";
const CANCELLED: &str = "cancelled";
const CANCELLED_BY_RECEIVER: &str = "Cancelled by the receiver";
const STOPPED: &str = "stopped";
const TIMED_OUT: &str = "timed out";
const INVALID_REQUEST: &str = "invalid request";

type Interface = (Ipv4Addr, Ipv4Addr);
type Key = [u8; 32];

#[derive(Clone, Debug, PartialEq)]
pub struct PeerInfo {
    pub uuid: String,
    pub name: String,
    pub os: String,
    pub version: String,
    pub addrs: Vec<SocketAddr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Incoming {
    pub from_alias: String,
    pub os: String,
    pub file_count: usize,
    pub total_bytes: u64,
    pub text_preview: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Received {
    pub peer_name: String,
    pub file_count: usize,
    pub text: Option<String>,
    pub saved_dir: Option<PathBuf>,
}

pub trait IncomingHandler: Send + Sync {
    fn discovered(&self, peer: PeerInfo);
    fn ask(&self, id: &str, request: Incoming, decision: Sender<bool>);
    fn progress(&self, id: &str, progress: f32);
    fn finished(&self, id: &str, outcome: Result<Received, String>);
}

fn bad_data(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn noise_error(error: snow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn text_of(error: io::Error) -> String {
    error.to_string()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok()).collect()
}

fn text_value(value: &str) -> J {
    J::Str(value.to_string())
}

fn number(value: impl ToString) -> J {
    J::Num(value.to_string())
}

fn object(fields: Vec<(&str, J)>) -> J {
    J::Obj(fields.into_iter().map(|(key, value)| (key.to_string(), value)).collect())
}

fn text_field(root: &J, key: &str) -> Option<String> {
    root.get(key)?.str().map(str::to_string)
}

fn number_field<T: std::str::FromStr>(root: &J, key: &str) -> Option<T> {
    root.get(key)?.num()?.parse().ok()
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn display_name(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).take(MAX_NAME_CHARS).collect::<String>().trim().to_string()
}

fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.ok()?;
    Ok(bytes)
}

fn new_uuid() -> io::Result<String> {
    let mut bytes: [u8; 16] = random_bytes()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let digits = hex(&bytes);
    Ok(format!("{}-{}-{}-{}-{}", &digits[..8], &digits[8..12], &digits[12..16], &digits[16..20], &digits[20..]))
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr().cast_mut() }
}

fn dpapi(data: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    let input = blob(data);
    let entropy = blob(DPAPI_ENTROPY);
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if protect {
            CryptProtectData(&input, PCWSTR::null(), Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)?;
        } else {
            CryptUnprotectData(&input, None, Some(&entropy), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)?;
        }
        let buffer = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let bytes = buffer.to_vec();
        buffer.fill(0);
        std::hint::black_box(buffer);
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(bytes)
    }
}

fn public_key(private: &Key) -> Option<Key> {
    let mut dh = DefaultResolver.resolve_dh(&DHChoice::Curve25519)?;
    dh.set(private);
    dh.pubkey().try_into().ok()
}

fn builder<'a>() -> io::Result<Builder<'a>> {
    Ok(Builder::new(NOISE_PATTERN.parse().map_err(noise_error)?))
}

pub struct Identity {
    uuid: String,
    public: Key,
    private: Key,
}

impl Identity {
    fn generate() -> io::Result<Self> {
        let pair = builder()?.generate_keypair().map_err(noise_error)?;
        let key = |bytes: Vec<u8>| Key::try_from(bytes).map_err(|_| bad_data("unexpected key length"));
        Ok(Self { uuid: new_uuid()?, public: key(pair.public)?, private: key(pair.private)? })
    }

    fn restore(root: &J) -> Option<Self> {
        let uuid = text_field(root, "uuid").filter(|id| valid_id(id))?;
        let public: Key = unhex(root.get("public")?.str()?)?.try_into().ok()?;
        let private: Key = dpapi(&unhex(root.get("key_dpapi")?.str()?)?, false).ok()?.try_into().ok()?;
        (public_key(&private)? == public).then_some(Self { uuid, public, private })
    }

    fn handshake(&self, initiator: bool) -> io::Result<HandshakeState> {
        let prologue = prologue();
        let builder = builder()?.local_private_key(&self.private).and_then(|b| b.prologue(&prologue)).map_err(noise_error)?;
        if initiator { builder.build_initiator() } else { builder.build_responder() }.map_err(noise_error)
    }

    fn hello(&self) -> Vec<u8> {
        compact(&object(vec![("uuid", text_value(&self.uuid))])).into_bytes()
    }
}

pub struct Trust {
    path: PathBuf,
    root: Mutex<J>,
}

impl Trust {
    fn check(&self, uuid: &str, key: &Key) -> Result<(), String> {
        let mut root = lock(&self.root);
        let seen = hex(key);
        if let Some(known) = root.get("peers").and_then(|peers| peers.get(uuid)) {
            return if known.str() == Some(seen.as_str()) { Ok(()) } else { Err(UNCONFIRMED.into()) };
        }
        let mut next = root.clone();
        match next.get_mut("peers") {
            Some(J::Obj(peers)) if peers.len() < MAX_PEERS => peers.push((uuid.to_string(), J::Str(seen))),
            _ => return Err(UNCONFIRMED.into()),
        }
        write_atomic(&self.path, &pretty(&next)).map_err(text_of)?;
        *root = next;
        Ok(())
    }
}

fn write_atomic(path: &Path, content: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension("json.tmp");
    let written = File::create(&temp)
        .and_then(|mut file| file.write_all(content.as_bytes()).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

pub fn load_or_create() -> io::Result<(Identity, Trust)> {
    let base = std::env::var_os("APPDATA").ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "APPDATA is not set"))?;
    load_or_create_at(&PathBuf::from(base).join("PuwNotch").join("wireferry.json"))
}

fn load_or_create_at(path: &Path) -> io::Result<(Identity, Trust)> {
    let saved = match fs::read(path) {
        Ok(bytes) => Some(parse(&String::from_utf8_lossy(&bytes)).unwrap_or(J::Null)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let peers = saved.as_ref().and_then(|root| root.get("peers")).filter(|peers| matches!(peers, J::Obj(_)));
    if let (Some(root), Some(_)) = (&saved, peers) {
        if let Some(identity) = Identity::restore(root) {
            return Ok((identity, Trust { path: path.to_path_buf(), root: Mutex::new(root.clone()) }));
        }
    }
    if saved.is_some() {
        fs::rename(path, path.with_extension("json.bad"))?;
    }
    let identity = Identity::generate()?;
    let root = object(vec![
        ("uuid", text_value(&identity.uuid)),
        ("public", J::Str(hex(&identity.public))),
        ("key_dpapi", J::Str(hex(&dpapi(&identity.private, true)?))),
        ("peers", peers.cloned().unwrap_or(J::Obj(Vec::new()))),
    ]);
    write_atomic(path, &pretty(&root))?;
    Ok((identity, Trust { path: path.to_path_buf(), root: Mutex::new(root) }))
}

fn interfaces() -> Vec<Interface> {
    let mut size = 0u32;
    unsafe { GetIpAddrTable(None, &mut size, false) };
    for _ in 0..3 {
        let mut buffer = vec![0u32; (size as usize).div_ceil(size_of::<u32>()) + 1];
        size = size_of_val(buffer.as_slice()) as u32;
        let table = buffer.as_mut_ptr().cast::<MIB_IPADDRTABLE>();
        if unsafe { GetIpAddrTable(Some(table), &mut size, false) } != NO_ERROR.0 {
            continue;
        }
        let rows = unsafe {
            let first = std::ptr::addr_of!((*table).table).cast::<MIB_IPADDRROW_XP>();
            std::slice::from_raw_parts(first, (*table).dwNumEntries as usize)
        };
        let mut found: Vec<Interface> = rows
            .iter()
            .map(|row| (Ipv4Addr::from(row.dwAddr.to_ne_bytes()), Ipv4Addr::from(row.dwMask.to_ne_bytes())))
            .filter(|(ip, _)| !ip.is_loopback() && !ip.is_unspecified())
            .collect();
        found.sort();
        found.dedup();
        return found;
    }
    Vec::new()
}

fn broadcast_targets(mine: &[Interface]) -> Vec<Ipv4Addr> {
    let mut targets: Vec<Ipv4Addr> = mine
        .iter()
        .filter(|(_, mask)| *mask != Ipv4Addr::BROADCAST)
        .map(|(ip, mask)| Ipv4Addr::from(u32::from(*ip) | !u32::from(*mask)))
        .chain([Ipv4Addr::BROADCAST])
        .collect();
    targets.sort();
    targets.dedup();
    targets
}

fn rank_addresses(ips: &mut [Ipv4Addr], mine: &[Interface]) {
    let shares_subnet = |ip: Ipv4Addr| {
        mine.iter().any(|&(own, mask)| !mask.is_unspecified() && u32::from(own) & u32::from(mask) == u32::from(ip) & u32::from(mask))
    };
    ips.sort_by_key(|ip| !shares_subnet(*ip));
}

fn discovery_socket(ip: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    drop(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?);
    let raw = unsafe { WSASocketW(AF_INET.0.into(), SOCK_DGRAM.0, IPPROTO_UDP.0, None, 0, WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT) }?;
    let socket = unsafe { UdpSocket::from_raw_socket(raw.0 as _) };
    let mut address = SOCKADDR_IN { sin_family: AF_INET, sin_port: port.to_be(), sin_addr: IN_ADDR::default(), ..Default::default() };
    address.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());
    let on = 1i32.to_ne_bytes();
    let failed = unsafe {
        setsockopt(raw, SOL_SOCKET, SO_REUSEADDR, Some(&on)) != 0
            || setsockopt(raw, SOL_SOCKET, SO_BROADCAST, Some(&on)) != 0
            || bind(raw, std::ptr::from_ref(&address).cast(), size_of::<SOCKADDR_IN>() as i32) != 0
    };
    if failed { Err(io::Error::last_os_error()) } else { Ok(socket) }
}

fn open_discovery() -> io::Result<UdpSocket> {
    discovery_socket(Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT).or_else(|_| {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        Ok(socket)
    })
}

fn announcement(uuid: &str, name: &str, port: u16, mine: &[Interface]) -> Vec<u8> {
    let ips = mine.iter().take(MAX_ADDRESSES).map(|(ip, _)| J::Str(ip.to_string())).collect();
    compact(&object(vec![
        ("app", text_value(APP)),
        ("v", number(PROTOCOL)),
        ("uuid", text_value(uuid)),
        ("name", J::Str(display_name(name))),
        ("os", text_value(OS)),
        ("port", number(port)),
        ("ips", J::Arr(ips)),
        ("version", text_value(VERSION)),
    ]))
    .into_bytes()
}


fn parse_announcement(data: &[u8], from: IpAddr, mine: &[Interface], self_uuid: &str) -> Option<PeerInfo> {
    let root = parse(std::str::from_utf8(data).ok()?).ok()?;
    let port = number_field::<u16>(&root, "port").filter(|port| *port > 0)?;
    let version = text_field(&root, "version").filter(|version| !version.is_empty())?;
    let uuid = text_field(&root, "uuid").filter(|uuid| valid_id(uuid) && uuid != self_uuid)?;
    if root.get("app")?.str()? != APP || number_field::<u32>(&root, "v")? != PROTOCOL {
        return None;
    }
    let mut ips: Vec<Ipv4Addr> = Vec::new();
    let announced = root.get("ips").and_then(J::arr).unwrap_or_default().iter().filter_map(|ip| ip.str()?.parse().ok());
    for ip in announced.filter(|ip: &Ipv4Addr| !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast()) {
        if ips.len() < MAX_ADDRESSES && !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    if let IpAddr::V4(source) = from.to_canonical() {
        if !ips.contains(&source) {
            ips.push(source);
        }
    }
    rank_addresses(&mut ips, mine);
    Some(PeerInfo {
        uuid,
        name: display_name(&text_field(&root, "name")?),
        os: display_name(&text_field(&root, "os")?),
        version: display_name(&version),
        addrs: ips.into_iter().map(|ip| SocketAddr::from((ip, port))).collect(),
    })
}

fn greeting_address(peer: &PeerInfo, from: IpAddr, port: u16) -> SocketAddr {
    SocketAddr::new(peer.addrs.first().map_or(from, SocketAddr::ip), port)
}

fn prologue() -> [u8; 8] {
    let mut bytes = [0u8; 8];
    bytes[..4].copy_from_slice(&MAGIC);
    bytes[4..].copy_from_slice(&PROTOCOL.to_be_bytes());
    bytes
}

struct Deadline<'a> {
    tcp: &'a TcpStream,
    until: Instant,
}

impl Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left < Duration::from_millis(1) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, TIMED_OUT));
        }
        self.tcp.set_read_timeout(Some(left))?;
        let mut tcp = self.tcp;
        tcp.read(buf)
    }
}

fn push_record(out: &mut Vec<u8>, message: &[u8]) {
    out.extend_from_slice(&(message.len() as u16).to_be_bytes());
    out.extend_from_slice(message);
}

fn read_record(from: &mut impl Read, record: &mut Vec<u8>) -> io::Result<bool> {
    let mut len = [0u8; 2];
    loop {
        match from.read(&mut len[..1]) {
            Ok(0) => return Ok(false),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    from.read_exact(&mut len[1..])?;
    record.resize(u16::from_be_bytes(len).into(), 0);
    from.read_exact(record)?;
    Ok(true)
}

fn handshake_write(noise: &mut HandshakeState, payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut message = vec![0u8; MAX_RECORD];
    let len = noise.write_message(payload, &mut message).map_err(noise_error)?;
    message.truncate(len);
    Ok(message)
}

fn handshake_read(noise: &mut HandshakeState, from: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut message = Vec::new();
    if !read_record(from, &mut message)? {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let mut payload = vec![0u8; MAX_RECORD];
    let len = noise.read_message(&message, &mut payload).map_err(noise_error)?;
    payload.truncate(len);
    Ok(payload)
}

fn peer_uuid(payload: &[u8]) -> io::Result<String> {
    std::str::from_utf8(payload)
        .ok()
        .and_then(|text| parse(text).ok())
        .and_then(|root| text_field(&root, "uuid"))
        .filter(|uuid| valid_id(uuid))
        .ok_or_else(|| bad_data("the peer sent no usable uuid"))
}

fn write_reply(to: &mut impl Write, reply: Result<(), &str>) -> io::Result<()> {
    match reply {
        Ok(()) => to.write_all(&[0])?,
        Err(reason) => {
            let mut end = reason.len().min(u16::MAX.into());
            while !reason.is_char_boundary(end) {
                end -= 1;
            }
            let mut bytes = vec![1];
            push_record(&mut bytes, &reason.as_bytes()[..end]);
            to.write_all(&bytes)?;
        }
    }
    to.flush()
}

fn read_reply(from: &mut impl Read) -> io::Result<Result<(), String>> {
    let mut status = [0u8; 1];
    from.read_exact(&mut status)?;
    match status[0] {
        0 => Ok(Ok(())),
        1 => {
            let mut len = [0u8; 2];
            from.read_exact(&mut len)?;
            let mut reason = vec![0u8; u16::from_be_bytes(len).into()];
            from.read_exact(&mut reason)?;
            Ok(Err(String::from_utf8_lossy(&reason).into_owned()))
        }
        _ => Err(bad_data("bad reply")),
    }
}

fn ready(tcp: &TcpStream, events: WSAPOLL_EVENT_FLAGS, wait: Duration) -> io::Result<bool> {
    let mut poll = WSAPOLLFD { fd: SOCKET(tcp.as_raw_socket() as usize), events, revents: WSAPOLL_EVENT_FLAGS(0) };
    match unsafe { WSAPoll(&mut poll, 1, wait.as_millis() as i32) } {
        0 => Ok(false),
        n if n > 0 => Ok(true),
        _ => Err(io::Error::last_os_error()),
    }
}

fn linger(tcp: &TcpStream) {
    let _ = tcp.shutdown(Shutdown::Write);
    let mut rest = Deadline { tcp, until: Instant::now() + LINGER_TIMEOUT };
    let mut sink = vec![0u8; MAX_RECORD];
    while matches!(rest.read(&mut sink), Ok(n) if n > 0) {}
}

struct SecureStream {
    tcp: TcpStream,
    noise: TransportState,
    remote_uuid: String,
    remote_key: Key,
    record: Vec<u8>,
    plain: Vec<u8>,
    taken: usize,
}

impl SecureStream {
    fn connect(tcp: TcpStream, identity: &Identity) -> io::Result<Result<Self, String>> {
        tcp.set_nodelay(true)?;
        tcp.set_write_timeout(Some(IO_TIMEOUT))?;
        let mut wire = Deadline { tcp: &tcp, until: Instant::now() + HANDSHAKE_TIMEOUT };
        let mut noise = identity.handshake(true)?;
        let mut out = prologue().to_vec();
        push_record(&mut out, &handshake_write(&mut noise, &[])?);
        (&tcp).write_all(&out)?;
        if let Err(reason) = read_reply(&mut wire)? {
            return Ok(Err(reason));
        }
        let uuid = peer_uuid(&handshake_read(&mut noise, &mut wire)?)?;
        out.clear();
        push_record(&mut out, &handshake_write(&mut noise, &identity.hello())?);
        (&tcp).write_all(&out)?;
        Self::established(tcp, noise, uuid).map(Ok)
    }

    fn accept(tcp: TcpStream, identity: &Identity) -> io::Result<Option<Self>> {
        tcp.set_nodelay(true)?;
        tcp.set_write_timeout(Some(IO_TIMEOUT))?;
        let mut wire = Deadline { tcp: &tcp, until: Instant::now() + HANDSHAKE_TIMEOUT };
        let mut prefix = [0u8; 8];
        wire.read_exact(&mut prefix)?;
        if prefix[..4] != MAGIC {
            return Ok(None);
        }
        if prefix != prologue() {
            let reason = format!("LANShare version mismatch: this PC has PUW Notch {VERSION} (protocol {PROTOCOL})");
            write_reply(&mut &tcp, Err(&reason))?;
            linger(&tcp);
            return Ok(None);
        }
        let mut noise = identity.handshake(false)?;
        handshake_read(&mut noise, &mut wire)?;
        let mut out = vec![0];
        push_record(&mut out, &handshake_write(&mut noise, &identity.hello())?);
        (&tcp).write_all(&out)?;
        let uuid = peer_uuid(&handshake_read(&mut noise, &mut wire)?)?;
        Self::established(tcp, noise, uuid).map(Some)
    }

    fn established(tcp: TcpStream, noise: HandshakeState, remote_uuid: String) -> io::Result<Self> {
        tcp.set_read_timeout(Some(IO_TIMEOUT))?;
        let remote_key = noise.get_remote_static().and_then(|key| key.try_into().ok()).ok_or_else(|| bad_data("the peer sent no key"))?;
        let noise = noise.into_transport_mode().map_err(noise_error)?;
        Ok(Self { tcp, noise, remote_uuid, remote_key, record: Vec::new(), plain: Vec::new(), taken: 0 })
    }

    fn wait(&self, events: WSAPOLL_EVENT_FLAGS, keep_going: impl Fn() -> Result<(), String>) -> Result<(), String> {
        keep_going()?;
        if events == POLLRDNORM && self.taken < self.plain.len() {
            return Ok(());
        }
        while !ready(&self.tcp, events, POLL).map_err(text_of)? {
            keep_going()?;
        }
        Ok(())
    }

    fn has_input(&self) -> bool {
        self.taken < self.plain.len() || ready(&self.tcp, POLLRDNORM, Duration::ZERO).unwrap_or(true)
    }

    fn peer_left(&self) -> bool {
        self.taken == self.plain.len() && self.has_input() && !matches!(self.tcp.peek(&mut [0u8; 1]), Ok(1))
    }
}

impl Read for SecureStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.taken == self.plain.len() {
            self.plain.clear();
            self.taken = 0;
            if !read_record(&mut self.tcp, &mut self.record)? {
                return Ok(0);
            }
            if self.record.len() < TAG {
                return Err(bad_data("bad record"));
            }
            self.plain.resize(self.record.len(), 0);
            match self.noise.read_message(&self.record, &mut self.plain) {
                Ok(len) => self.plain.truncate(len),
                Err(e) => {
                    self.plain.clear();
                    return Err(noise_error(e));
                }
            }
        }
        let n = buf.len().min(self.plain.len() - self.taken);
        buf[..n].copy_from_slice(&self.plain[self.taken..self.taken + n]);
        self.taken += n;
        Ok(n)
    }
}

impl Write for SecureStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(MAX_PLAIN);
        if n == 0 {
            return Ok(0);
        }
        let mut message = vec![0u8; 2 + n + TAG];
        let len = self.noise.write_message(&buf[..n], &mut message[2..]).map_err(noise_error)?;
        message[..2].copy_from_slice(&(len as u16).to_be_bytes());
        self.tcp.write_all(&message[..2 + len])?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

fn connect_any(addrs: &[SocketAddr], identity: &Identity, expected_uuid: &str) -> io::Result<Result<(SecureStream, SocketAddr), String>> {
    let mut refusal = None;
    let mut failure = io::Error::new(io::ErrorKind::AddrNotAvailable, "the device has no address");
    for &addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).and_then(|tcp| SecureStream::connect(tcp, identity)) {
            Ok(Ok(stream)) if stream.remote_uuid == expected_uuid => return Ok(Ok((stream, addr))),
            Ok(Ok(_)) => refusal = Some(UNCONFIRMED.to_string()),
            Ok(Err(reason)) => refusal = Some(reason),
            Err(e) => failure = e,
        }
    }
    refusal.map_or(Err(failure), |reason| Ok(Err(reason)))
}

fn write_request(stream: &mut SecureStream, kind: u8, body: &J) -> io::Result<()> {
    let json = compact(body);
    let mut request = Vec::with_capacity(5 + json.len());
    request.push(kind);
    request.extend_from_slice(&u32::try_from(json.len()).map_err(|_| bad_data("request too large"))?.to_be_bytes());
    request.extend_from_slice(json.as_bytes());
    stream.write_all(&request)?;
    stream.flush()
}

fn read_request(stream: &mut SecureStream) -> io::Result<(u8, J)> {
    let mut head = [0u8; 5];
    stream.read_exact(&mut head)?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let limit = match head[0] {
        KIND_TRANSFER => MAX_HEADER,
        KIND_MESSAGE | KIND_CHANGE => MAX_TEXT_REQUEST,
        KIND_COWORK | KIND_RESUME | KIND_PAIR | KIND_CONTACT => MAX_SMALL_REQUEST,
        _ => return Err(bad_data("unknown request")),
    };
    if len > limit {
        return Err(bad_data("request too large"));
    }
    let mut body = Vec::new();
    stream.take(len as u64).read_to_end(&mut body)?;
    if body.len() != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let text = String::from_utf8(body).map_err(|_| bad_data("request is not UTF-8"))?;
    Ok((head[0], parse(&text).map_err(|e| bad_data(&e))?))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    item: u32,
    offset: u64,
    len: u32,
}

impl Frame {
    const END: Frame = Frame { item: END_ITEM, offset: 0, len: 0 };

    fn encode(self) -> [u8; FRAME_LEN] {
        let mut bytes = [0u8; FRAME_LEN];
        bytes[..4].copy_from_slice(&self.item.to_be_bytes());
        bytes[4..12].copy_from_slice(&self.offset.to_be_bytes());
        bytes[12..].copy_from_slice(&self.len.to_be_bytes());
        bytes
    }

    fn read(from: &mut impl Read) -> io::Result<Self> {
        let mut item = [0u8; 4];
        let mut offset = [0u8; 8];
        let mut len = [0u8; 4];
        from.read_exact(&mut item)?;
        from.read_exact(&mut offset)?;
        from.read_exact(&mut len)?;
        Ok(Self { item: u32::from_be_bytes(item), offset: u64::from_be_bytes(offset), len: u32::from_be_bytes(len) })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Item {
    path: String,
    size: u64,
    dir: bool,
}

struct Peer {
    uuid: String,
    name: String,
    os: String,
    port: u16,
    version: String,
}

impl Peer {
    fn parse(root: &J) -> Option<Self> {
        Some(Self {
            uuid: text_field(root, "sender_uuid")?,
            name: display_name(&text_field(root, "sender_name")?),
            os: display_name(&text_field(root, "sender_os").unwrap_or_default()),
            port: number_field(root, "sender_port").unwrap_or(0),
            version: display_name(&text_field(root, "app_version").unwrap_or_default()),
        })
    }
}

fn sender_fields(identity: &Identity, name: &str, port: u16) -> Vec<(&'static str, J)> {
    vec![
        ("sender_uuid", text_value(&identity.uuid)),
        ("sender_name", J::Str(display_name(name))),
        ("sender_os", text_value(OS)),
        ("sender_port", number(port)),
        ("app_version", text_value(VERSION)),
    ]
}

struct Header {
    transfer_id: String,
    stream: u32,
    streams: u32,
    items: Vec<Item>,
    parts: Vec<Vec<String>>,
    total: u64,
}

impl Header {
    fn parse(root: &J) -> Result<Self, String> {
        let transfer_id = text_field(root, "transfer_id").filter(|id| valid_id(id)).ok_or("invalid transfer id")?;
        let streams = number_field::<u32>(root, "streams").filter(|n| (1..=MAX_STREAMS).contains(n)).ok_or("invalid stream count")?;
        let stream = number_field::<u32>(root, "stream").filter(|n| *n < streams).ok_or("invalid stream count")?;
        let raw = root.get("items").and_then(J::arr).filter(|items| (1..=MAX_ITEMS).contains(&items.len())).ok_or("invalid item count")?;
        let mut items = Vec::with_capacity(raw.len());
        let mut parts = Vec::with_capacity(raw.len());
        let mut seen = HashSet::with_capacity(raw.len());
        let mut total = 0u64;
        for entry in raw {
            let path = text_field(entry, "path").ok_or("invalid path")?;
            let size = match entry.get("size") {
                None => 0,
                Some(size) => size.num().and_then(|n| n.parse().ok()).ok_or(INVALID_REQUEST)?,
            };
            let dir = entry.get("dir").and_then(J::bool).unwrap_or(false);
            if dir && size != 0 {
                return Err("directory with a size".into());
            }
            let safe = safe_components(&path)?;
            if !seen.insert(safe.join("/").to_lowercase()) {
                return Err(format!("duplicate item {path}"));
            }
            total = total.checked_add(size).ok_or("size overflow")?;
            items.push(Item { path, size, dir });
            parts.push(safe);
        }
        Ok(Self { transfer_id, stream, streams, items, parts, total })
    }

    fn file_count(&self) -> usize {
        self.items.iter().filter(|item| !item.dir).count()
    }
}

fn header_json(identity: &Identity, name: &str, port: u16, id: &str, stream: u32, streams: u32, items: &[Item]) -> J {
    let listed = items
        .iter()
        .map(|item| object(vec![("path", text_value(&item.path)), ("size", number(item.size)), ("dir", J::Bool(item.dir))]))
        .collect();
    let mut fields = vec![("transfer_id", text_value(id))];
    fields.extend(sender_fields(identity, name, port));
    fields.extend([("stream", number(stream)), ("streams", number(streams)), ("items", J::Arr(listed))]);
    object(fields)
}

fn reserved_name(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).trim_end().to_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let mut chars = stem.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    matches!(prefix.as_str(), "COM" | "LPT") && matches!(digit, Some('1'..='9' | '¹' | '²' | '³')) && chars.next().is_none()
}

fn safe_components(path: &str) -> Result<Vec<String>, String> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES {
        return Err("invalid path".into());
    }
    path.split('/')
        .map(|part| {
            if matches!(part, "" | "." | "..") || part.len() > MAX_COMPONENT_BYTES {
                return Err(format!("unsafe path {path}"));
            }
            let cleaned: String = part.chars().map(|c| if c.is_control() || r#"<>:"\|?*"#.contains(c) { '_' } else { c }).collect();
            let kept = cleaned.trim_end_matches(['.', ' ']);
            let safe = format!("{kept}{}", "_".repeat(cleaned.len() - kept.len()));
            Ok(if reserved_name(&safe) { format!("_{safe}") } else { safe })
        })
        .collect()
}

struct Outgoing {
    source: PathBuf,
    item: Item,
}

fn numbered(name: &str, dir: bool, taken: &mut HashSet<String>) -> String {
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 && !dir => name.split_at(dot),
        _ => (name, ""),
    };
    let mut candidate = name.to_string();
    let mut n = 0;
    while !taken.insert(candidate.to_lowercase()) {
        n += 1;
        candidate = format!("{stem} ({n}){extension}");
    }
    candidate
}

fn collect(paths: &[PathBuf], cancel: &AtomicBool) -> Result<Vec<Outgoing>, String> {
    let mut found: Vec<Outgoing> = Vec::new();
    let mut taken = HashSet::new();
    for top in paths {
        let describe = |path: &Path, e: io::Error| format!("{}: {e}", path.display());
        let meta = fs::symlink_metadata(top).map_err(|e| describe(top, e))?;
        if meta.is_symlink() {
            continue;
        }
        let name = top.file_name().ok_or_else(|| format!("{}: a whole drive cannot be sent", top.display()))?;
        let name = numbered(&name.to_string_lossy(), meta.is_dir(), &mut taken);
        let mut pending = vec![(top.clone(), name, meta)];
        while let Some((source, path, meta)) = pending.pop() {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            if found.len() == MAX_ITEMS {
                return Err("too many files".into());
            }
            if meta.is_dir() {
                let mut children: Vec<OsString> = fs::read_dir(&source)
                    .and_then(|entries| entries.map(|entry| entry.map(|e| e.file_name())).collect())
                    .map_err(|e| describe(&source, e))?;
                children.sort();
                for child in children.into_iter().rev() {
                    let from = source.join(&child);
                    let meta = fs::symlink_metadata(&from).map_err(|e| describe(&from, e))?;
                    if !meta.is_symlink() {
                        pending.push((from, format!("{path}/{}", child.to_string_lossy()), meta));
                    }
                }
                found.push(Outgoing { source, item: Item { path, size: 0, dir: true } });
            } else if meta.is_file() {
                found.push(Outgoing { source, item: Item { path, size: meta.len(), dir: false } });
            }
        }
    }
    if found.is_empty() { Err("nothing to send".into()) } else { Ok(found) }
}

pub fn files_in(dir: &Path, cancel: &AtomicBool) -> Result<Vec<(PathBuf, String, u64)>, String> {
    let found = collect(&[dir.to_path_buf()], cancel)?;
    Ok(found.into_iter().filter(|out| !out.item.dir).map(|out| (out.source, out.item.path, out.item.size)).collect())
}

fn open_trusted(addrs: &[SocketAddr], peer_uuid: &str, identity: &Identity, trust: &Trust) -> Result<SecureStream, String> {
    let (stream, _) = connect_any(addrs, identity, peer_uuid).map_err(text_of)??;
    trust.check(&stream.remote_uuid, &stream.remote_key)?;
    Ok(stream)
}

fn await_reply(stream: &mut SecureStream, cancel: &AtomicBool) -> Result<(), String> {
    let until = Instant::now() + REPLY_TIMEOUT;
    stream.wait(POLLRDNORM, || {
        if cancel.load(Ordering::Relaxed) {
            Err(CANCELLED.into())
        } else if Instant::now() > until {
            Err(TIMED_OUT.into())
        } else {
            Ok(())
        }
    })?;
    read_reply(stream).map_err(text_of)?
}

#[allow(clippy::too_many_arguments)]
pub fn send_text(
    addrs: &[SocketAddr],
    peer_uuid: &str,
    identity: &Identity,
    trust: &Trust,
    sender_name: &str,
    sender_port: u16,
    text: &str,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > MAX_TEXT {
        return Err("invalid message".into());
    }
    let mut stream = open_trusted(addrs, peer_uuid, identity, trust)?;
    let mut fields = vec![("id", J::Str(new_uuid().map_err(text_of)?))];
    fields.extend(sender_fields(identity, sender_name, sender_port));
    fields.push(("text", text_value(text)));
    write_request(&mut stream, KIND_MESSAGE, &object(fields)).map_err(text_of)?;
    await_reply(&mut stream, cancel)
}

#[allow(clippy::too_many_arguments)]
pub fn send_paths(
    addrs: &[SocketAddr],
    peer_uuid: &str,
    identity: &Identity,
    trust: &Trust,
    sender_name: &str,
    sender_port: u16,
    paths: &[PathBuf],
    cancel: &AtomicBool,
    on_progress: impl Fn(f32),
) -> Result<(), String> {
    let outgoing = collect(paths, cancel)?;
    let items: Vec<Item> = outgoing.iter().map(|out| out.item.clone()).collect();
    let header = header_json(identity, sender_name, sender_port, &new_uuid().map_err(text_of)?, 0, 1, &items);
    let mut stream = open_trusted(addrs, peer_uuid, identity, trust)?;
    write_request(&mut stream, KIND_TRANSFER, &header).map_err(text_of)?;
    await_reply(&mut stream, cancel)?;
    if let Err(problem) = send_files(&mut stream, &outgoing, cancel, on_progress) {
        let explained = problem != CANCELLED && stream.has_input();
        return Err(match explained.then(|| read_reply(&mut stream)) {
            Some(Ok(Err(reason))) => reason,
            _ => problem,
        });
    }
    await_reply(&mut stream, cancel)
}

fn send_files(stream: &mut SecureStream, outgoing: &[Outgoing], cancel: &AtomicBool, on_progress: impl Fn(f32)) -> Result<(), String> {
    let total: u64 = outgoing.iter().map(|out| out.item.size).sum();
    let mut sent = 0u64;
    let mut buffer = vec![0u8; FRAME_LEN + CHUNK_SIZE];
    for (index, out) in outgoing.iter().enumerate().filter(|(_, out)| out.item.size > 0) {
        let describe = |e: io::Error| format!("{}: {e}", out.source.display());
        let mut file = File::open(&out.source).map_err(describe)?;
        let mut offset = 0u64;
        while offset < out.item.size {
            if stream.has_input() {
                return Err("the receiver stopped the transfer".into());
            }
            let len = (out.item.size - offset).min(CHUNK_SIZE as u64) as usize;
            buffer[..FRAME_LEN].copy_from_slice(&Frame { item: index as u32, offset, len: len as u32 }.encode());
            file.read_exact(&mut buffer[FRAME_LEN..FRAME_LEN + len]).map_err(describe)?;
            send_bytes(stream, &buffer[..FRAME_LEN + len], cancel)?;
            offset += len as u64;
            sent += len as u64;
            on_progress((sent as f64 / total as f64) as f32);
        }
    }
    send_bytes(stream, &Frame::END.encode(), cancel)?;
    stream.flush().map_err(text_of)?;
    if total == 0 {
        on_progress(1.0);
    }
    Ok(())
}

fn send_bytes(stream: &mut SecureStream, bytes: &[u8], cancel: &AtomicBool) -> Result<(), String> {
    for piece in bytes.chunks(MAX_PLAIN) {
        let until = Instant::now() + STALL_TIMEOUT;
        stream.wait(POLLWRNORM, || {
            if cancel.load(Ordering::Relaxed) {
                Err(CANCELLED.into())
            } else if Instant::now() > until {
                Err(TIMED_OUT.into())
            } else {
                Ok(())
            }
        })?;
        stream.write_all(piece).map_err(text_of)?;
    }
    Ok(())
}

#[derive(Default)]
struct Layout {
    paths: Vec<PathBuf>,
    made: Vec<(PathBuf, bool)>,
    dirs: HashSet<PathBuf>,
}

impl Layout {
    fn create(dest: &Path, header: &Header) -> Result<Self, String> {
        let mut layout = Self::default();
        match layout.fill(dest, header) {
            Ok(()) => Ok(layout),
            Err(reason) => {
                layout.discard();
                Err(reason)
            }
        }
    }

    fn fill(&mut self, dest: &Path, header: &Header) -> Result<(), String> {
        fs::create_dir_all(dest).map_err(|e| format!("Couldn't create {}: {e}", dest.display()))?;
        let mut tops: HashMap<String, PathBuf> = HashMap::new();
        for (item, parts) in header.items.iter().zip(&header.parts) {
            let fail = |e: io::Error| format!("Couldn't create {}: {e}", item.path);
            let key = parts[0].to_lowercase();
            let nested = parts.len() > 1;
            let top = match tops.get(&key) {
                Some(_) if !nested && !item.dir => return Err(format!("duplicate item {}", item.path)),
                Some(top) => top.clone(),
                None => {
                    let top = self.claim_top(dest, &parts[0], nested || item.dir).map_err(fail)?;
                    tops.insert(key, top.clone());
                    top
                }
            };
            let mut path = top;
            for (depth, part) in parts.iter().enumerate().skip(1) {
                path.push(part);
                if depth + 1 < parts.len() || item.dir {
                    self.make_dir(&path).map_err(fail)?;
                } else {
                    self.make_file(&path).map_err(fail)?;
                }
            }
            if item.size > 0 {
                OpenOptions::new().write(true).open(&path).and_then(|file| file.set_len(item.size)).map_err(fail)?;
            }
            self.paths.push(path);
        }
        Ok(())
    }

    fn claim_top(&mut self, dest: &Path, name: &str, dir: bool) -> io::Result<PathBuf> {
        for _ in 0..100 {
            let path = unique_path(dest, name);
            let made = if dir { fs::create_dir(&path) } else { File::create_new(&path).map(drop) };
            match made {
                Ok(()) => {
                    if dir {
                        self.dirs.insert(path.clone());
                    }
                    self.made.push((path.clone(), dir));
                    return Ok(path);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    fn make_dir(&mut self, path: &Path) -> io::Result<()> {
        if self.dirs.contains(path) {
            return Ok(());
        }
        match fs::create_dir(path) {
            Ok(()) => self.made.push((path.to_path_buf(), true)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(e) => return Err(e),
        }
        self.dirs.insert(path.to_path_buf());
        Ok(())
    }

    fn make_file(&mut self, path: &Path) -> io::Result<()> {
        File::create_new(path)?;
        self.made.push((path.to_path_buf(), false));
        Ok(())
    }

    fn discard(&self) {
        for (path, dir) in self.made.iter().rev() {
            let _ = if *dir { fs::remove_dir(path) } else { fs::remove_file(path) };
        }
    }
}

enum Phase {
    Asking,
    Active,
    Done,
    Failed(String),
}

struct GroupState {
    phase: Phase,
    layout: Option<Arc<Layout>>,
    joined: Vec<bool>,
    active: usize,
    ended: u32,
    written: BTreeMap<(u32, u64), u64>,
    received: u64,
    percent: u64,
    touched: Instant,
}

struct Group {
    peer: Peer,
    header: Header,
    state: Mutex<GroupState>,
    changed: Condvar,
}

impl Group {
    fn new(peer: Peer, header: Header) -> Self {
        let mut joined = vec![false; header.streams as usize];
        joined[header.stream as usize] = true;
        let state = GroupState {
            phase: Phase::Asking,
            layout: None,
            joined,
            active: 1,
            ended: 0,
            written: BTreeMap::new(),
            received: 0,
            percent: 0,
            touched: Instant::now(),
        };
        Self { peer, header, state: Mutex::new(state), changed: Condvar::new() }
    }

    fn join(&self, header: &Header) -> Result<(), String> {
        let mut state = lock(&self.state);
        if let Phase::Failed(reason) = &state.phase {
            return Err(reason.clone());
        }
        let slot = &mut state.joined[..];
        if self.header.items != header.items || self.header.streams != header.streams || slot[header.stream as usize] {
            return Err("stream does not match its transfer".into());
        }
        slot[header.stream as usize] = true;
        state.active += 1;
        Ok(())
    }

    fn fail(&self, reason: String) {
        let mut state = lock(&self.state);
        if matches!(state.phase, Phase::Asking | Phase::Active) {
            state.phase = Phase::Failed(reason);
            self.changed.notify_all();
        }
    }

    fn activate(&self, layout: Layout) {
        let mut state = lock(&self.state);
        state.layout = Some(Arc::new(layout));
        state.touched = Instant::now();
        if matches!(state.phase, Phase::Asking) {
            state.phase = Phase::Active;
            self.changed.notify_all();
        }
    }

    fn claim(&self, frame: Frame) -> Result<(), String> {
        let item = self.header.items.get(frame.item as usize).filter(|item| !item.dir).ok_or("invalid data")?;
        let end = frame.offset.checked_add(frame.len.into()).filter(|end| *end <= item.size).ok_or("invalid data")?;
        if !(1..=MAX_CHUNK).contains(&frame.len) {
            return Err("invalid data".into());
        }
        let mut state = lock(&self.state);
        let whole = (frame.item, 0)..=(frame.item, u64::MAX);
        let before = state.written.range((frame.item, 0)..=(frame.item, frame.offset)).next_back().map(|(key, end)| (*key, *end));
        let after = state.written.range(whole).find(|(key, _)| key.1 > frame.offset).map(|(key, end)| (*key, *end));
        if before.is_some_and(|(_, end)| end > frame.offset) || after.is_some_and(|(key, _)| key.1 < end) {
            return Err("invalid data".into());
        }
        let mut span = (frame.offset, end);
        if let Some((key, _)) = before.filter(|(_, end)| *end == frame.offset) {
            span.0 = key.1;
        }
        if let Some((key, after_end)) = after.filter(|(key, _)| key.1 == end) {
            state.written.remove(&key);
            span.1 = after_end;
        }
        state.written.insert((frame.item, span.0), span.1);
        Ok(())
    }

    fn advance(&self, bytes: u64) -> Option<f32> {
        let mut state = lock(&self.state);
        state.received += bytes;
        state.touched = Instant::now();
        let percent = (state.received as f64 / self.header.total as f64 * 100.0) as u64;
        if percent == state.percent {
            return None;
        }
        state.percent = percent;
        Some(percent as f32 / 100.0)
    }

    fn end_stream(&self) -> Result<(), String> {
        let mut state = lock(&self.state);
        state.ended += 1;
        state.touched = Instant::now();
        if state.ended == self.header.streams {
            if state.received != self.header.total {
                return Err("Transfer incomplete".into());
            }
            if matches!(state.phase, Phase::Active) {
                state.phase = Phase::Done;
                self.changed.notify_all();
            }
        }
        Ok(())
    }
}

enum Slot {
    Live(Arc<Group>),
    Finished(Instant, Result<(), String>),
}

struct Shared {
    identity: Arc<Identity>,
    trust: Arc<Trust>,
    name: String,
    port: u16,
    dest_dir: PathBuf,
    handler: Arc<dyn IncomingHandler>,
    stop: AtomicBool,
    refresh: AtomicBool,
    connections: AtomicUsize,
    groups: Mutex<HashMap<String, Slot>>,
    texts: Mutex<VecDeque<String>>,
}

impl Shared {
    fn running(&self) -> Result<(), String> {
        if self.stop.load(Ordering::Relaxed) { Err(STOPPED.into()) } else { Ok(()) }
    }

    fn check(&self, group: &Group) -> Result<(), String> {
        self.running()?;
        let state = lock(&group.state);
        match &state.phase {
            Phase::Failed(reason) => Err(reason.clone()),
            Phase::Active if state.touched.elapsed() > STALL_TIMEOUT => Err(TIMED_OUT.into()),
            _ => Ok(()),
        }
    }

    fn wait_past(&self, group: &Group, waiting: impl Fn(&Phase) -> bool) -> Result<(), String> {
        loop {
            self.check(group)?;
            let state = lock(&group.state);
            if !waiting(&state.phase) {
                if let Phase::Failed(reason) = &state.phase {
                    return Err(reason.clone());
                }
                return Ok(());
            }
            drop(group.changed.wait_timeout(state, POLL).unwrap_or_else(PoisonError::into_inner));
        }
    }

    fn serve(&self, tcp: TcpStream) -> io::Result<()> {
        let Some(mut stream) = SecureStream::accept(tcp, &self.identity)? else { return Ok(()) };
        let (kind, body) = read_request(&mut stream)?;
        let reply = match kind {
            KIND_TRANSFER | KIND_MESSAGE | KIND_RESUME => {
                let peer = Peer::parse(&body).ok_or_else(|| bad_data(INVALID_REQUEST))?;
                self.confirm(&stream, &peer).and_then(|()| {
                    self.report(&stream, &peer);
                    match kind {
                        KIND_TRANSFER => self.receive_files(&mut stream, peer, &body),
                        KIND_MESSAGE => self.receive_text(&stream, peer, &body),
                        _ => Err("nothing to resume".into()),
                    }
                })
            }
            _ => Err("not supported".into()),
        };
        write_reply(&mut stream, reply.as_ref().map(|_| ()).map_err(String::as_str))?;
        linger(&stream.tcp);
        Ok(())
    }

    fn confirm(&self, stream: &SecureStream, peer: &Peer) -> Result<(), String> {
        if peer.uuid != stream.remote_uuid {
            return Err(INVALID_REQUEST.into());
        }
        self.trust.check(&stream.remote_uuid, &stream.remote_key)
    }

    fn report(&self, stream: &SecureStream, peer: &Peer) {
        let Ok(from) = stream.tcp.peer_addr() else { return };
        if peer.port > 0 {
            self.handler.discovered(PeerInfo {
                uuid: peer.uuid.clone(),
                name: peer.name.clone(),
                os: peer.os.clone(),
                version: peer.version.clone(),
                addrs: vec![SocketAddr::new(from.ip().to_canonical(), peer.port)],
            });
        }
    }

    fn ask(&self, stream: &SecureStream, id: &str, request: Incoming, keep_going: impl Fn() -> Result<(), String>) -> Result<(), String> {
        let (sender, decision) = mpsc::channel();
        self.handler.ask(id, request, sender);
        let until = Instant::now() + APPROVAL_TIMEOUT;
        loop {
            match decision.recv_timeout(POLL) {
                Ok(true) => return Ok(()),
                Ok(false) | Err(RecvTimeoutError::Disconnected) => return Err(DECLINED.into()),
                Err(RecvTimeoutError::Timeout) => {}
            }
            keep_going()?;
            if stream.peer_left() {
                return Err(STOPPED.into());
            }
            if Instant::now() > until {
                return Err(NO_RESPONSE.into());
            }
        }
    }

    fn receive_text(&self, stream: &SecureStream, peer: Peer, body: &J) -> Result<(), String> {
        let id = text_field(body, "id").filter(|id| (1..=128).contains(&id.len())).ok_or("invalid message")?;
        let text = text_field(body, "text").filter(|text| !text.trim().is_empty() && text.len() <= MAX_TEXT).ok_or("invalid message")?;
        let id = format!("{}/{id}", peer.uuid);
        if lock(&self.texts).contains(&id) {
            return Ok(());
        }
        let request = Incoming {
            from_alias: peer.name.clone(),
            os: peer.os,
            file_count: 0,
            total_bytes: text.len() as u64,
            text_preview: Some(text.chars().take(PREVIEW_CHARS).collect()),
        };
        let outcome = self.ask(stream, &id, request, || self.running());
        if outcome.is_ok() {
            let mut texts = lock(&self.texts);
            if texts.len() == MAX_RECENT_TEXTS {
                texts.pop_front();
            }
            texts.push_back(id.clone());
        }
        let received = outcome.clone().map(|()| Received { peer_name: peer.name, file_count: 0, text: Some(text), saved_dir: None });
        self.handler.finished(&id, received);
        outcome
    }

    fn receive_files(&self, stream: &mut SecureStream, peer: Peer, body: &J) -> Result<(), String> {
        if body.get("resume_of").is_some() {
            return Err("can't resume".into());
        }
        let header = Header::parse(body)?;
        let id = format!("{}/{}", peer.uuid, header.transfer_id);
        let (group, first) = self.join(&id, peer, header)?;
        if let Err(reason) = self.run_stream(stream, &id, &group, first) {
            group.fail(reason);
        }
        self.leave(&id, &group)
    }

    fn join(&self, id: &str, peer: Peer, header: Header) -> Result<(Arc<Group>, bool), String> {
        let mut groups = lock(&self.groups);
        groups.retain(|_, slot| !matches!(slot, Slot::Finished(at, _) if at.elapsed() > FINISHED_TTL));
        match groups.get(id) {
            Some(Slot::Live(group)) => group.join(&header).map(|()| (group.clone(), false)),
            Some(Slot::Finished(_, outcome)) => Err(outcome.clone().err().unwrap_or_else(|| "transfer already finished".into())),
            None => {
                let group = Arc::new(Group::new(peer, header));
                groups.insert(id.to_string(), Slot::Live(group.clone()));
                Ok((group, true))
            }
        }
    }

    fn run_stream(&self, stream: &mut SecureStream, id: &str, group: &Group, first: bool) -> Result<(), String> {
        if first {
            let request = Incoming {
                from_alias: group.peer.name.clone(),
                os: group.peer.os.clone(),
                file_count: group.header.file_count(),
                total_bytes: group.header.total,
                text_preview: None,
            };
            self.ask(stream, id, request, || self.check(group))?;
            group.activate(Layout::create(&self.dest_dir, &group.header)?);
        }
        self.wait_past(group, |phase| matches!(phase, Phase::Asking))?;
        let layout = lock(&group.state).layout.clone().ok_or(STOPPED)?;
        write_reply(stream, Ok(())).map_err(text_of)?;
        self.receive_frames(stream, id, group, &layout)?;
        group.end_stream()?;
        self.wait_past(group, |phase| matches!(phase, Phase::Active))
    }

    fn receive_frames(&self, stream: &mut SecureStream, id: &str, group: &Group, layout: &Layout) -> Result<(), String> {
        let mut buffer = vec![0u8; MAX_PLAIN];
        let mut open: Option<(u32, File)> = None;
        loop {
            stream.wait(POLLRDNORM, || self.check(group))?;
            let frame = Frame::read(stream).map_err(text_of)?;
            if frame == Frame::END {
                return Ok(());
            }
            group.claim(frame)?;
            let mut file = match open.take() {
                Some((item, file)) if item == frame.item => file,
                _ => OpenOptions::new().write(true).open(&layout.paths[frame.item as usize]).map_err(text_of)?,
            };
            file.seek(SeekFrom::Start(frame.offset)).map_err(text_of)?;
            let mut left = frame.len as usize;
            while left > 0 {
                stream.wait(POLLRDNORM, || self.check(group))?;
                let n = stream.read(&mut buffer[..left.min(MAX_PLAIN)]).map_err(text_of)?;
                if n == 0 {
                    return Err("the sender stopped the transfer".into());
                }
                file.write_all(&buffer[..n]).map_err(text_of)?;
                left -= n;
                if let Some(progress) = group.advance(n as u64) {
                    self.handler.progress(id, progress);
                }
            }
            open = Some((frame.item, file));
        }
    }

    fn leave(&self, id: &str, group: &Group) -> Result<(), String> {
        let (outcome, layout) = {
            let mut groups = lock(&self.groups);
            let mut state = lock(&group.state);
            state.active -= 1;
            let outcome = match &state.phase {
                Phase::Done => Ok(()),
                Phase::Failed(reason) => Err(reason.clone()),
                Phase::Asking | Phase::Active => Err(STOPPED.to_string()),
            };
            if state.active > 0 {
                return outcome;
            }
            groups.insert(id.to_string(), Slot::Finished(Instant::now(), outcome.clone()));
            (outcome, state.layout.take())
        };
        if let (Err(_), Some(layout)) = (&outcome, layout) {
            layout.discard();
        }
        if outcome.is_ok() {
            self.handler.progress(id, 1.0);
        }
        let received = outcome.clone().map(|()| Received {
            peer_name: group.peer.name.clone(),
            file_count: group.header.file_count(),
            text: None,
            saved_dir: Some(self.dest_dir.clone()),
        });
        self.handler.finished(id, received);
        outcome
    }

    fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        while self.running().is_ok() {
            let Ok((tcp, _)) = listener.accept() else {
                std::thread::sleep(POLL);
                continue;
            };
            if self.running().is_err() {
                return;
            }
            if self.connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
                self.connections.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let shared = self.clone();
            system::spawn("wireferry-peer", move || {
                if let Err(e) = shared.serve(tcp) {
                    system::log(&format!("wireferry: connection dropped: {e}"));
                }
                shared.connections.fetch_sub(1, Ordering::Relaxed);
            });
        }
    }

    fn ping(&self) -> io::Result<()> {
        let mine = interfaces();
        let hello = announcement(&self.identity.uuid, &self.name, self.port, &mine);
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        for target in broadcast_targets(&mine) {
            let _ = socket.send_to(&hello, SocketAddrV4::new(target, DISCOVERY_PORT));
        }
        Ok(())
    }

    fn discovery_loop(&self, socket: UdpSocket, port: u16, targets: fn(&[Interface]) -> Vec<Ipv4Addr>) {
        let _ = socket.set_read_timeout(Some(Duration::from_millis(500)));
        let mut mine = Vec::new();
        let mut hello = Vec::new();
        let mut next: Option<Instant> = None;
        let mut greeted: HashMap<String, Instant> = HashMap::new();
        let mut buffer = vec![0u8; MAX_RECORD];
        while self.running().is_ok() {
            if self.refresh.swap(false, Ordering::Relaxed) {
                greeted.clear();
                next = None;
            }
            if next.is_none_or(|at| Instant::now() >= at) {
                mine = interfaces();
                hello = announcement(&self.identity.uuid, &self.name, self.port, &mine);
                for target in targets(&mine) {
                    let _ = socket.send_to(&hello, SocketAddrV4::new(target, port));
                }
                greeted.retain(|_, at| at.elapsed() < GREET_AGAIN_AFTER);
                next = Some(Instant::now() + ANNOUNCE_EVERY);
            }
            let (len, from) = match socket.recv_from(&mut buffer) {
                Ok(packet) => packet,
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => continue,
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
            };
            let Some(peer) = parse_announcement(&buffer[..len], from.ip(), &mine, &self.identity.uuid) else { continue };
            if greeted.len() < MAX_PEERS && !greeted.contains_key(&peer.uuid) {
                let _ = socket.send_to(&hello, greeting_address(&peer, from.ip(), port));
                greeted.insert(peer.uuid.clone(), Instant::now());
            }
            self.handler.discovered(peer);
        }
    }
}

pub struct Server {
    shared: Arc<Shared>,
    address: SocketAddr,
}

impl Server {
    pub fn start(identity: Arc<Identity>, trust: Arc<Trust>, name: String, dest_dir: PathBuf, handler: Arc<dyn IncomingHandler>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, TRANSFER_PORT)).or_else(|_| TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)))?;
        let server = Self::listen(listener, identity, trust, name, dest_dir, handler)?;
        let socket = open_discovery()?;
        let shared = server.shared.clone();
        system::spawn("wireferry-discovery", move || shared.discovery_loop(socket, DISCOVERY_PORT, broadcast_targets));
        Ok(server)
    }

    fn listen(listener: TcpListener, identity: Arc<Identity>, trust: Arc<Trust>, name: String, dest_dir: PathBuf, handler: Arc<dyn IncomingHandler>) -> io::Result<Self> {
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            identity,
            trust,
            name,
            port: address.port(),
            dest_dir,
            handler,
            stop: AtomicBool::new(false),
            refresh: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            groups: Mutex::default(),
            texts: Mutex::default(),
        });
        let accepting = shared.clone();
        system::spawn("wireferry-accept", move || accepting.accept_loop(listener));
        Ok(Self { shared, address })
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }

    pub fn refresh(&self) {
        self.shared.refresh.store(true, Ordering::Relaxed);
        let shared = self.shared.clone();
        system::spawn("wireferry-ping", move || {
            if let Err(e) = shared.ping() {
                system::log(&format!("wireferry: announcing failed: {e}"));
            }
        });
    }

    pub fn cancel(&self, id: &str) {
        let group = match lock(&self.shared.groups).get(id) {
            Some(Slot::Live(group)) => group.clone(),
            _ => return,
        };
        group.fail(CANCELLED_BY_RECEIVER.into());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let wake = SocketAddr::from((Ipv4Addr::LOCALHOST, self.address.port()));
        let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(20);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("puw-wireferry-{}", new_uuid().unwrap()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Answer {
        Yes,
        No,
        Hold,
    }

    struct Recorder {
        answer: Answer,
        asked: Mutex<Vec<(String, Incoming)>>,
        held: Mutex<Vec<Sender<bool>>>,
        progress: Mutex<Vec<f32>>,
        peers: Mutex<Vec<PeerInfo>>,
        finished: Mutex<Sender<Result<Received, String>>>,
    }

    impl IncomingHandler for Recorder {
        fn discovered(&self, peer: PeerInfo) {
            lock(&self.peers).push(peer);
        }

        fn ask(&self, id: &str, request: Incoming, decision: Sender<bool>) {
            lock(&self.asked).push((id.to_string(), request));
            match self.answer {
                Answer::Hold => lock(&self.held).push(decision),
                answer => decision.send(answer == Answer::Yes).unwrap(),
            }
        }

        fn progress(&self, _: &str, progress: f32) {
            lock(&self.progress).push(progress);
        }

        fn finished(&self, _: &str, outcome: Result<Received, String>) {
            let _ = lock(&self.finished).send(outcome);
        }
    }

    struct Host {
        server: Server,
        recorder: Arc<Recorder>,
        finished: Mutex<mpsc::Receiver<Result<Received, String>>>,
        uuid: String,
        dir: TempDir,
    }

    impl Host {
        fn new(answer: Answer) -> Self {
            let dir = TempDir::new();
            let (identity, trust) = load_or_create_at(&dir.0.join("wireferry.json")).unwrap();
            let (sender, finished) = mpsc::channel();
            let recorder = Arc::new(Recorder {
                answer,
                asked: Mutex::default(),
                held: Mutex::default(),
                progress: Mutex::default(),
                peers: Mutex::default(),
                finished: Mutex::new(sender),
            });
            let uuid = identity.uuid.clone();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let server = Server::listen(listener, Arc::new(identity), Arc::new(trust), "Host".into(), dir.0.join("in"), recorder.clone()).unwrap();
            Self { server, recorder, finished: Mutex::new(finished), uuid, dir }
        }

        fn addrs(&self) -> [SocketAddr; 1] {
            [self.server.address]
        }

        fn inbox(&self) -> PathBuf {
            self.dir.0.join("in")
        }

        fn outcome(&self) -> Result<Received, String> {
            lock(&self.finished).recv_timeout(WAIT).expect("the handler hears how it ended")
        }

        fn inbox_is_empty(&self) -> bool {
            fs::read_dir(self.inbox()).map_or(true, |entries| entries.count() == 0)
        }
    }

    struct Guest {
        identity: Identity,
        trust: Trust,
        dir: TempDir,
    }

    impl Guest {
        fn new() -> Self {
            let dir = TempDir::new();
            let (identity, trust) = load_or_create_at(&dir.0.join("wireferry.json")).unwrap();
            Self { identity, trust, dir }
        }

        fn text(&self, host: &Host, text: &str) -> Result<(), String> {
            send_text(&host.addrs(), &host.uuid, &self.identity, &self.trust, "Guest", 0, text, &never())
        }

        fn paths(&self, host: &Host, paths: &[PathBuf], cancel: &AtomicBool, on_progress: impl Fn(f32)) -> Result<(), String> {
            send_paths(&host.addrs(), &host.uuid, &self.identity, &self.trust, "Guest", 0, paths, cancel, on_progress)
        }

        fn file(&self, name: &str, content: &[u8]) -> PathBuf {
            let path = self.dir.0.join("out").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }

        fn stream(&self, host: &Host) -> SecureStream {
            SecureStream::connect(TcpStream::connect(host.server.address).unwrap(), &self.identity).unwrap().unwrap()
        }

        fn open(&self, host: &Host, id: &str, stream: u32, streams: u32, items: &[Item]) -> SecureStream {
            let mut open = self.stream(host);
            write_request(&mut open, KIND_TRANSFER, &header_json(&self.identity, "Guest", 0, id, stream, streams, items)).unwrap();
            open
        }
    }

    fn pattern(len: usize, seed: u32) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect()
    }

    fn file_item(path: &str, size: usize) -> Item {
        Item { path: path.into(), size: size as u64, dir: false }
    }

    fn write_frame(stream: &mut SecureStream, item: u32, offset: usize, data: &[u8]) -> io::Result<()> {
        stream.write_all(&Frame { item, offset: offset as u64, len: data.len() as u32 }.encode())?;
        stream.write_all(data)
    }

    fn never() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn identity_survives_a_reload_and_its_private_key_is_never_stored_in_the_clear() {
        let dir = TempDir::new();
        let path = dir.0.join("nested").join("wireferry.json");
        let (first, _) = load_or_create_at(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert!(!saved.to_lowercase().contains(&hex(&first.private)));
        assert!(saved.contains(&hex(&first.public)) && saved.contains(&first.uuid));
        let (again, _) = load_or_create_at(&path).unwrap();
        assert_eq!((again.uuid, again.public, again.private), (first.uuid.clone(), first.public, first.private));
        assert_eq!(public_key(&first.private), Some(first.public));
        let groups: Vec<usize> = first.uuid.split('-').map(str::len).collect();
        assert_eq!(groups, [8, 4, 4, 4, 12]);
        assert_eq!(first.uuid.as_bytes()[14], b'4');
        assert!(matches!(first.uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn a_damaged_identity_is_replaced_but_set_aside_and_known_peers_are_kept() {
        let dir = TempDir::new();
        let path = dir.0.join("wireferry.json");
        let (first, trust) = load_or_create_at(&path).unwrap();
        trust.check("peer-1", &[7; 32]).unwrap();
        let mut root = parse(&fs::read_to_string(&path).unwrap()).unwrap();
        root.set("key_dpapi", text_value("00ff"));
        fs::write(&path, pretty(&root)).unwrap();
        let (second, trust) = load_or_create_at(&path).unwrap();
        assert_ne!(first.uuid, second.uuid);
        assert!(path.with_extension("json.bad").exists());
        assert_eq!(trust.check("peer-1", &[8; 32]), Err(UNCONFIRMED.into()));
    }

    #[test]
    fn the_first_key_of_a_peer_is_remembered_and_a_changed_key_is_refused() {
        let dir = TempDir::new();
        let path = dir.0.join("wireferry.json");
        let (_, trust) = load_or_create_at(&path).unwrap();
        assert_eq!(trust.check("peer-1", &[1; 32]), Ok(()));
        assert_eq!(trust.check("peer-1", &[1; 32]), Ok(()));
        assert_eq!(trust.check("peer-1", &[2; 32]), Err(UNCONFIRMED.into()));
        let (_, reloaded) = load_or_create_at(&path).unwrap();
        assert_eq!(reloaded.check("peer-1", &[2; 32]), Err(UNCONFIRMED.into()));
        assert_eq!(reloaded.check("peer-1", &[1; 32]), Ok(()));
        assert_eq!(reloaded.check("peer-2", &[2; 32]), Ok(()));
    }

    #[test]
    fn an_announcement_reads_back_with_its_shared_subnet_first() {
        let theirs = [([10, 8, 0, 9].into(), [255, 255, 255, 0].into()), ([192, 168, 1, 20].into(), [255, 255, 255, 0].into())];
        let mine = [([172, 16, 0, 2].into(), [255, 255, 0, 0].into()), ([192, 168, 1, 5].into(), [255, 255, 255, 0].into())];
        let data = announcement("peer-1", "Laptop \"é\"", 41818, &theirs);
        let text = std::str::from_utf8(&data).unwrap();
        assert!(text.starts_with(r#"{"app":"lanshare","v":1,"uuid":"peer-1","name":"Laptop \"é\"","os":"windows","port":41818,"ips":["10.8.0.9","192.168.1.20"],"version":""#), "{text}");
        let peer = parse_announcement(&data, IpAddr::from([172, 16, 9, 9]), &mine, "me").unwrap();
        assert_eq!((peer.name.as_str(), peer.os.as_str(), peer.version.as_str()), ("Laptop \"é\"", "windows", VERSION));
        let order: Vec<String> = peer.addrs.iter().map(SocketAddr::to_string).collect();
        assert_eq!(order, ["192.168.1.20:41818", "172.16.9.9:41818", "10.8.0.9:41818"]);
        assert_eq!(parse_announcement(&data, IpAddr::from([10, 8, 0, 9]), &mine, "peer-1"), None, "our own packet");
    }

    #[test]
    fn announcements_from_other_apps_and_versions_are_ignored() {
        let good = r#"{"app":"lanshare","v":1,"uuid":"p","name":"n","os":"android","port":5,"version":"0.2.1","new":{}}"#;
        let from = IpAddr::from([192, 168, 1, 9]);
        let read = |text: &str| parse_announcement(text.as_bytes(), from, &[], "me");
        assert_eq!(read(good).unwrap().addrs, [SocketAddr::from((from, 5))]);
        for (was, now) in [
            (r#""v":1"#, r#""v":2"#),
            ("0.2.1", ""),
            ("lanshare", "other"),
            (r#""port":5"#, r#""port":0"#),
            (r#""port":5"#, r#""port":70000"#),
            (r#""uuid":"p""#, r#""uuid":"""#),
            (r#","version":"0.2.1""#, ""),
        ] {
            assert_eq!(read(&good.replace(was, now)), None, "{now}");
        }
        assert_eq!(read("not json"), None);
    }

    #[test]
    fn broadcasts_reach_every_subnet_once() {
        let mine = [
            ([192, 168, 1, 5].into(), [255, 255, 255, 0].into()),
            ([192, 168, 1, 6].into(), [255, 255, 255, 0].into()),
            ([172, 16, 3, 2].into(), [255, 255, 240, 0].into()),
            ([100, 64, 0, 1].into(), [255, 255, 255, 255].into()),
        ];
        let targets: Vec<String> = broadcast_targets(&mine).iter().map(Ipv4Addr::to_string).collect();
        assert_eq!(targets, ["172.16.15.255", "192.168.1.255", "255.255.255.255"]);
        assert!(interfaces().iter().all(|(ip, _)| !ip.is_loopback() && !ip.is_unspecified()));
    }

    #[test]
    fn two_programs_can_listen_for_discovery_on_the_same_port() {
        let first = discovery_socket(Ipv4Addr::LOCALHOST, 0).unwrap();
        let port = first.local_addr().unwrap().port();
        assert!(UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).is_err());
        let second = discovery_socket(Ipv4Addr::LOCALHOST, port).unwrap();
        assert_eq!(second.local_addr().unwrap().port(), port);
        assert!(second.broadcast().unwrap());
    }

    #[test]
    fn discovery_announces_itself_reports_peers_greets_a_newcomer_and_starts_over_on_refresh() {
        let host = Host::new(Answer::No);
        let peer = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        peer.set_read_timeout(Some(WAIT)).unwrap();
        let port = peer.local_addr().unwrap().port();
        let socket = discovery_socket(Ipv4Addr::LOCALHOST, 0).unwrap();
        let address = socket.local_addr().unwrap();
        let shared = host.server.shared.clone();
        let running = std::thread::spawn(move || shared.discovery_loop(socket, port, |_| vec![Ipv4Addr::LOCALHOST]));
        let mut buffer = [0u8; 4096];
        let mut hears_the_host = || {
            let (len, from) = peer.recv_from(&mut buffer).unwrap();
            let heard = parse_announcement(&buffer[..len], from.ip(), &[], "peer-1").unwrap();
            assert_eq!((heard.uuid.as_str(), heard.name.as_str()), (host.uuid.as_str(), "Host"));
            assert!(heard.addrs.contains(&host.server.address));
        };
        let says_hello = || peer.send_to(&announcement("peer-1", "Phone", 9, &[]), address).unwrap();
        hears_the_host();
        says_hello();
        hears_the_host();
        let asked = Instant::now();
        host.server.shared.refresh.store(true, Ordering::Relaxed);
        hears_the_host();
        assert!(asked.elapsed() < ANNOUNCE_EVERY / 2, "a refresh does not wait for the next round");
        says_hello();
        hears_the_host();
        assert!(asked.elapsed() < ANNOUNCE_EVERY / 2, "a refresh greets known peers again");
        host.server.shared.stop.store(true, Ordering::Relaxed);
        running.join().unwrap();
        assert_eq!(lock(&host.recorder.peers)[0].name, "Phone");
    }

    #[test]
    fn a_newcomer_is_greeted_at_its_best_address_and_not_where_the_packet_came_from() {
        let mine = [([192, 168, 1, 5].into(), [255, 255, 255, 0].into())];
        let hello = announcement("peer-1", "Phone", 9, &[([192, 168, 1, 20].into(), [255, 255, 255, 0].into())]);
        let from = IpAddr::from([10, 8, 0, 9]);
        let mut peer = parse_announcement(&hello, from, &mine, "me").unwrap();
        assert_eq!(greeting_address(&peer, from, 41816), SocketAddr::from(([192, 168, 1, 20], 41816)));
        peer.addrs.clear();
        assert_eq!(greeting_address(&peer, from, 41816), SocketAddr::from((from, 41816)));
    }

    #[test]
    fn a_peer_that_connects_directly_is_reported_only_when_it_can_be_reached_back() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        guest.text(&host, "hi").unwrap();
        assert!(lock(&host.recorder.peers).is_empty(), "port 0 cannot be called back");
        send_text(&host.addrs(), &host.uuid, &guest.identity, &guest.trust, "Guest", 4242, "hi", &never()).unwrap();
        let found = PeerInfo {
            uuid: guest.identity.uuid.clone(),
            name: "Guest".into(),
            os: OS.into(),
            version: VERSION.into(),
            addrs: vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 4242))],
        };
        assert_eq!(*lock(&host.recorder.peers), [found]);

        let mut thief = Guest::new();
        thief.identity.uuid = guest.identity.uuid.clone();
        assert!(send_text(&host.addrs(), &host.uuid, &thief.identity, &thief.trust, "Thief", 4242, "hi", &never()).is_err());
        assert_eq!(lock(&host.recorder.peers).len(), 1, "an unconfirmed peer is not listed");
    }

    #[test]
    fn a_text_waiting_for_an_answer_can_be_cancelled() {
        let guest = Guest::new();
        let host = Host::new(Answer::Hold);
        let cancel = never();
        std::thread::scope(|scope| {
            let sending = scope.spawn(|| send_text(&host.addrs(), &host.uuid, &guest.identity, &guest.trust, "Guest", 0, "hi", &cancel));
            let until = Instant::now() + WAIT;
            while lock(&host.recorder.held).is_empty() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(sending.join().unwrap(), Err(CANCELLED.into()));
        });
        assert_eq!(host.outcome(), Err(STOPPED.into()));
    }

    #[test]
    fn the_files_in_a_folder_are_listed_with_their_path_from_that_folder() {
        let guest = Guest::new();
        guest.file("album/one.txt", b"one");
        guest.file("album/deep/two.txt", b"four");
        let album = guest.dir.0.join("out/album");
        fs::create_dir_all(album.join("hollow")).unwrap();
        let listed: Vec<(String, u64)> = files_in(&album, &never()).unwrap().into_iter().map(|(_, name, size)| (name, size)).collect();
        assert_eq!(listed, [("album/deep/two.txt".to_string(), 4), ("album/one.txt".to_string(), 3)]);
        assert_eq!(files_in(&album.join("hollow"), &never()), Ok(Vec::new()));
        assert_eq!(files_in(&album, &AtomicBool::new(true)), Err(CANCELLED.into()));
    }

    #[test]
    fn unsafe_paths_are_refused_and_windows_names_are_neutralised() {
        for bad in ["", "..", ".", "/abs", "a//b", "a/", "a/../b", "./a"] {
            assert!(safe_components(bad).is_err(), "{bad:?}");
        }
        assert!(safe_components(&"a/".repeat(3000)).is_err());
        assert!(safe_components(&"a".repeat(256)).is_err());
        for (raw, safe) in [
            ("CON.txt", "_CON.txt"),
            ("con", "_con"),
            ("COM1", "_COM1"),
            ("lpt³.log", "_lpt³.log"),
            ("NUL .txt", "_NUL .txt"),
            ("COM10", "COM10"),
            ("console", "console"),
            ("a:b", "a_b"),
            ("..\\up", ".._up"),
            ("C:\\x", "C__x"),
            ("end. .", "end___"),
            ("...", "___"),
            ("tab\there", "tab_here"),
            ("ảnh.png", "ảnh.png"),
        ] {
            assert_eq!(safe_components(raw).unwrap(), [safe], "{raw:?}");
        }
        assert_eq!(safe_components("a/nul/c").unwrap(), ["a", "_nul", "c"]);
    }

    #[test]
    fn a_header_is_refused_when_its_items_or_numbers_make_no_sense() {
        let guest = Guest::new();
        let read = |id: &str, stream: u32, streams: u32, items: &[Item]| {
            Header::parse(&header_json(&guest.identity, "G", 0, id, stream, streams, items)).map(|header| header.total)
        };
        let file = [file_item("a.txt", 5)];
        assert_eq!(read("t-1", 0, 1, &file), Ok(5));
        for id in ["", "a/b", "a b", &"x".repeat(65)] {
            assert_eq!(read(id, 0, 1, &file), Err("invalid transfer id".into()));
        }
        for (stream, streams) in [(0, 0), (1, 1), (0, 17)] {
            assert_eq!(read("t", stream, streams, &file), Err("invalid stream count".into()));
        }
        assert_eq!(read("t", 0, 1, &[]), Err("invalid item count".into()));
        assert_eq!(read("t", 0, 1, &[file_item("A.txt", 1), file_item("a.TXT", 1)]), Err("duplicate item a.TXT".into()));
        assert_eq!(read("t", 0, 1, &[file_item("a:b", 1), file_item("a?b", 1)]), Err("duplicate item a?b".into()));
        assert_eq!(read("t", 0, 1, &[Item { path: "d".into(), size: 1, dir: true }]), Err("directory with a size".into()));
        assert_eq!(read("t", 0, 1, &[Item { size: u64::MAX, ..file[0].clone() }, file_item("b", 1)]), Err("size overflow".into()));
    }

    #[test]
    fn a_text_arrives_when_accepted_and_is_reported_when_declined() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let text = format!("xin chào \"{}\"", "é😀\n".repeat(3000));
        guest.text(&host, &text).unwrap();
        let received = host.outcome().unwrap();
        assert_eq!((received.peer_name.as_str(), received.text.as_deref()), ("Guest", Some(text.as_str())));
        let asked = lock(&host.recorder.asked)[0].1.clone();
        assert_eq!((asked.from_alias.as_str(), asked.os.as_str(), asked.file_count), ("Guest", "windows", 0));
        assert!(text.starts_with(&asked.text_preview.unwrap()));

        let host = Host::new(Answer::No);
        assert_eq!(guest.text(&host, "hello"), Err(DECLINED.into()));
        assert_eq!(host.outcome(), Err(DECLINED.into()));
        assert_eq!(guest.text(&host, "  \n"), Err("invalid message".into()));
        assert_eq!(guest.text(&host, &"x".repeat(MAX_TEXT + 1)), Err("invalid message".into()));
    }

    #[test]
    fn a_text_sent_again_with_the_same_id_is_delivered_once() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let mut fields = sender_fields(&guest.identity, "Guest", 0);
        fields.extend([("id", text_value("same")), ("text", text_value("once"))]);
        let body = object(fields);
        for _ in 0..2 {
            let mut stream = guest.stream(&host);
            write_request(&mut stream, KIND_MESSAGE, &body).unwrap();
            assert_eq!(read_reply(&mut stream).unwrap(), Ok(()));
        }
        assert_eq!(lock(&host.recorder.asked).len(), 1);
    }

    #[test]
    fn files_and_folders_arrive_intact_and_never_replace_what_is_there() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let big = pattern(CHUNK_SIZE + 70_001, 5);
        let photo = guest.file("photo.bin", &big);
        let twin = guest.file("other/photo.bin", b"twin");
        guest.file("album/one.txt", b"one");
        guest.file("album/deep/two.txt", b"two");
        guest.file("album/deep/empty.txt", b"");
        fs::create_dir_all(guest.dir.0.join("out/album/hollow")).unwrap();
        let album = guest.dir.0.join("out/album");
        fs::create_dir_all(host.inbox().join("album")).unwrap();
        fs::write(host.inbox().join("photo.bin"), b"keep me").unwrap();

        let seen = Mutex::new(Vec::new());
        guest.paths(&host, &[photo, twin, album], &never(), |p| lock(&seen).push(p)).unwrap();

        let received = host.outcome().unwrap();
        assert_eq!((received.file_count, received.saved_dir), (5, Some(host.inbox())));
        let read = |path: &str| fs::read(host.inbox().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(read("photo.bin"), b"keep me");
        assert!(read("photo (1).bin") == big);
        assert_eq!(read("photo (1) (1).bin"), b"twin");
        assert_eq!(read("album (1)/one.txt"), b"one");
        assert_eq!(read("album (1)/deep/two.txt"), b"two");
        assert_eq!(read("album (1)/deep/empty.txt"), b"");
        assert!(host.inbox().join("album (1)/hollow").is_dir());
        assert_eq!(fs::read_dir(host.inbox().join("album")).unwrap().count(), 0);
        let seen = lock(&seen);
        assert_eq!(seen.last(), Some(&1.0));
        assert!(seen.is_sorted());
        assert_eq!(lock(&host.recorder.progress).last(), Some(&1.0));
        let asked = &lock(&host.recorder.asked)[0].1;
        assert_eq!((asked.file_count, asked.total_bytes), (5, big.len() as u64 + 10));
    }

    #[test]
    fn declined_files_leave_nothing_behind() {
        let guest = Guest::new();
        let host = Host::new(Answer::No);
        let file = guest.file("a.txt", b"a");
        assert_eq!(guest.paths(&host, &[file], &never(), |_| {}), Err(DECLINED.into()));
        assert_eq!(host.outcome(), Err(DECLINED.into()));
        assert!(host.inbox_is_empty());
    }

    #[test]
    fn three_parallel_streams_with_shuffled_chunks_rebuild_one_file_after_one_question() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        const PIECE: usize = 30_000;
        let data = pattern(PIECE * 11 + 123, 9);
        let small = pattern(500, 3);
        let items = [Item { path: "set".into(), size: 0, dir: true }, file_item("set/big.bin", data.len()), file_item("set/small.bin", small.len())];
        std::thread::scope(|scope| {
            for index in 0..3u32 {
                let (guest, host, data, small, items) = (&guest, &host, &data, &small, &items);
                scope.spawn(move || {
                    let mut stream = guest.open(host, "multi-1", index, 3, items);
                    assert_eq!(read_reply(&mut stream).unwrap(), Ok(()));
                    let mine: Vec<(usize, &[u8])> = data.chunks(PIECE).enumerate().skip(index as usize).step_by(3).collect();
                    for (at, piece) in mine.into_iter().rev() {
                        write_frame(&mut stream, 1, at * PIECE, piece).unwrap();
                    }
                    if index == 2 {
                        write_frame(&mut stream, 2, 250, &small[250..]).unwrap();
                        write_frame(&mut stream, 2, 0, &small[..250]).unwrap();
                    }
                    stream.write_all(&Frame::END.encode()).unwrap();
                    assert_eq!(read_reply(&mut stream).unwrap(), Ok(()));
                });
            }
        });
        assert_eq!(host.outcome().unwrap().file_count, 2);
        assert_eq!(lock(&host.recorder.asked).len(), 1);
        assert!(fs::read(host.inbox().join("set/big.bin")).unwrap() == data);
        assert!(fs::read(host.inbox().join("set/small.bin")).unwrap() == small);
        assert_eq!(fs::read_dir(host.inbox()).unwrap().count(), 1);
        let mut late = guest.open(&host, "multi-1", 0, 3, &items);
        assert_eq!(read_reply(&mut late).unwrap(), Err("transfer already finished".into()));
    }

    #[test]
    fn declining_a_multi_stream_transfer_answers_every_stream_and_asks_once() {
        let guest = Guest::new();
        let host = Host::new(Answer::No);
        let items = [file_item("a.bin", 10)];
        let mut streams: Vec<SecureStream> = (0..3).map(|index| guest.open(&host, "multi-2", index, 3, &items)).collect();
        for stream in &mut streams {
            assert_eq!(read_reply(stream).unwrap(), Err(DECLINED.into()));
        }
        assert_eq!(lock(&host.recorder.asked).len(), 1);
        assert!(host.inbox_is_empty());
    }

    #[test]
    fn losing_one_stream_fails_the_others_and_removes_partial_files() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let items = [file_item("d/a.bin", 1000)];
        let mut first = guest.open(&host, "multi-3", 0, 2, &items);
        let mut second = guest.open(&host, "multi-3", 1, 2, &items);
        assert_eq!(read_reply(&mut first).unwrap(), Ok(()));
        assert_eq!(read_reply(&mut second).unwrap(), Ok(()));
        write_frame(&mut first, 0, 0, &[1; 500]).unwrap();
        first.write_all(&Frame::END.encode()).unwrap();
        drop(second);
        assert!(read_reply(&mut first).unwrap().is_err());
        assert!(host.outcome().is_err());
        assert!(host.inbox_is_empty());
    }

    #[test]
    fn frames_that_overlap_or_leave_the_file_or_fall_short_are_refused() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let items = [file_item("a.bin", 100), Item { path: "d".into(), size: 0, dir: true }];
        let cases: [(&[(u32, usize, usize)], &str); 6] = [
            (&[(0, 0, 60), (0, 50, 50)], "invalid data"),
            (&[(0, 50, 50), (0, 0, 60)], "invalid data"),
            (&[(0, 90, 20)], "invalid data"),
            (&[(1, 0, 1)], "invalid data"),
            (&[(9, 0, 1)], "invalid data"),
            (&[(0, 0, 99)], "Transfer incomplete"),
        ];
        for (index, (frames, reason)) in cases.into_iter().enumerate() {
            let mut stream = guest.open(&host, &format!("bad-{index}"), 0, 1, &items);
            assert_eq!(read_reply(&mut stream).unwrap(), Ok(()));
            for &(item, offset, len) in frames {
                write_frame(&mut stream, item, offset, &vec![1; len]).unwrap();
            }
            stream.write_all(&Frame::END.encode()).unwrap();
            assert_eq!(read_reply(&mut stream).unwrap(), Err(reason.into()), "{frames:?}");
            assert_eq!(host.outcome(), Err(reason.into()));
            assert!(host.inbox_is_empty(), "{frames:?}");
        }
    }

    #[test]
    fn the_receiver_can_cancel_and_the_sender_hears_why() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let file = guest.file("big.bin", &pattern(4 * CHUNK_SIZE, 1));
        let cancel_once = |_| {
            let id = lock(&host.recorder.asked)[0].0.clone();
            host.server.cancel(&id);
        };
        assert_eq!(guest.paths(&host, &[file], &never(), cancel_once), Err(CANCELLED_BY_RECEIVER.into()));
        assert_eq!(host.outcome(), Err(CANCELLED_BY_RECEIVER.into()));
        assert!(host.inbox_is_empty());
    }

    #[test]
    fn the_sender_can_cancel_before_an_answer_and_in_the_middle() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let file = guest.file("big.bin", &pattern(3 * CHUNK_SIZE, 1));
        let cancel = never();
        let sent = guest.paths(&host, std::slice::from_ref(&file), &cancel, |_| cancel.store(true, Ordering::Relaxed));
        assert_eq!(sent, Err(CANCELLED.into()));
        assert!(host.outcome().is_err());
        assert!(host.inbox_is_empty());

        let host = Host::new(Answer::Hold);
        let cancel = never();
        std::thread::scope(|scope| {
            let sending = scope.spawn(|| guest.paths(&host, &[file], &cancel, |_| {}));
            let until = Instant::now() + WAIT;
            while lock(&host.recorder.held).is_empty() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            cancel.store(true, Ordering::Relaxed);
            assert_eq!(sending.join().unwrap(), Err(CANCELLED.into()));
        });
        assert_eq!(host.outcome(), Err(STOPPED.into()), "the open question is withdrawn");
    }

    #[test]
    fn a_peer_with_a_changed_key_or_a_borrowed_name_is_refused() {
        let host = Host::new(Answer::Yes);
        let guest = Guest::new();
        guest.text(&host, "hi").unwrap();
        let mut thief = Guest::new();
        let own = std::mem::replace(&mut thief.identity.uuid, guest.identity.uuid.clone());
        assert_eq!(thief.text(&host, "hi"), Err(UNCONFIRMED.into()));
        thief.identity.uuid = own;
        let mut stream = thief.stream(&host);
        let mut fields = sender_fields(&guest.identity, "Guest", 0);
        fields.extend([("id", text_value("x")), ("text", text_value("x"))]);
        write_request(&mut stream, KIND_MESSAGE, &object(fields)).unwrap();
        assert_eq!(read_reply(&mut stream).unwrap(), Err(INVALID_REQUEST.into()));

        let wrong = send_text(&host.addrs(), "someone-else", &guest.identity, &guest.trust, "G", 0, "hi", &never());
        assert_eq!(wrong, Err(UNCONFIRMED.into()));
        assert_eq!(lock(&host.recorder.asked).len(), 1);
    }

    #[test]
    fn requests_we_do_not_offer_get_a_polite_refusal() {
        let guest = Guest::new();
        let host = Host::new(Answer::Yes);
        let body = object(sender_fields(&guest.identity, "Guest", 0));
        for (kind, reason) in [
            (KIND_RESUME, "nothing to resume"),
            (KIND_COWORK, "not supported"),
            (KIND_CHANGE, "not supported"),
            (KIND_PAIR, "not supported"),
            (KIND_CONTACT, "not supported"),
        ] {
            let mut stream = guest.stream(&host);
            write_request(&mut stream, kind, &body).unwrap();
            assert_eq!(read_reply(&mut stream).unwrap(), Err(reason.into()));
        }
    }

    #[test]
    fn another_protocol_version_is_told_so_and_a_stranger_gets_silence() {
        let host = Host::new(Answer::Yes);
        let mut tcp = TcpStream::connect(host.server.address).unwrap();
        tcp.set_read_timeout(Some(WAIT)).unwrap();
        tcp.write_all(b"LANS\0\0\0\x02\0\x20").unwrap();
        tcp.write_all(&[9; 32]).unwrap();
        let reason = read_reply(&mut tcp).unwrap().unwrap_err();
        assert!(reason.starts_with("LANShare version mismatch: "), "{reason}");

        let mut tcp = TcpStream::connect(host.server.address).unwrap();
        tcp.set_read_timeout(Some(WAIT)).unwrap();
        tcp.write_all(b"GET / HT").unwrap();
        assert!(matches!(tcp.read(&mut [0u8; 1]), Ok(0) | Err(_)));

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let old = std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.read_exact(&mut [0u8; 8 + 2 + 32]).unwrap();
            write_reply(&mut tcp, Err("LANShare version mismatch: old")).unwrap();
        });
        let guest = Guest::new();
        let refused = send_text(&[address], "old-peer", &guest.identity, &guest.trust, "G", 0, "hi", &never());
        old.join().unwrap();
        assert_eq!(refused, Err("LANShare version mismatch: old".into()));
    }

    #[test]
    fn a_client_built_from_raw_noise_messages_is_understood() {
        let host = Host::new(Answer::Yes);
        let keys = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse().unwrap()).generate_keypair().unwrap();
        let mut noise = Builder::new("Noise_XX_25519_ChaChaPoly_BLAKE2s".parse().unwrap())
            .local_private_key(&keys.private)
            .and_then(|b| b.prologue(b"LANS\0\0\0\x01"))
            .and_then(Builder::build_initiator)
            .unwrap();
        let mut tcp = TcpStream::connect(host.server.address).unwrap();
        tcp.set_read_timeout(Some(WAIT)).unwrap();
        let mut out = [0u8; 1024];
        let len = noise.write_message(&[], &mut out).unwrap();
        assert_eq!(len, 32);
        tcp.write_all(b"LANS\0\0\0\x01\0\x20").unwrap();
        tcp.write_all(&out[..len]).unwrap();
        let mut head = [0u8; 3];
        tcp.read_exact(&mut head).unwrap();
        assert_eq!(head[0], 0);
        let mut second = vec![0u8; u16::from_be_bytes([head[1], head[2]]).into()];
        tcp.read_exact(&mut second).unwrap();
        let len = noise.read_message(&second, &mut out).unwrap();
        assert_eq!(out[..len], *format!(r#"{{"uuid":"{}"}}"#, host.uuid).as_bytes());
        let send = |tcp: &mut TcpStream, message: &[u8]| {
            tcp.write_all(&(message.len() as u16).to_be_bytes()).unwrap();
            tcp.write_all(message).unwrap();
        };
        let len = noise.write_message(br#"{"uuid":"raw-1"}"#, &mut out).unwrap();
        send(&mut tcp, &out[..len]);
        let mut noise = noise.into_transport_mode().unwrap();
        let body = br#"{"id":"m","sender_uuid":"raw-1","sender_name":"Raw","sender_port":0,"text":"hi"}"#;
        let request = [&[2, 0, 0, 0, body.len() as u8], &body[..]].concat();
        let len = noise.write_message(&request, &mut out).unwrap();
        send(&mut tcp, &out[..len]);
        let mut reply = [0u8; 2 + 1 + TAG];
        tcp.read_exact(&mut reply).unwrap();
        assert_eq!(noise.read_message(&reply[2..], &mut out).unwrap(), 1);
        assert_eq!(out[0], 0);
        assert_eq!(host.outcome().unwrap().text.as_deref(), Some("hi"));
    }

    #[test]
    fn long_data_crosses_records_intact_empty_records_are_skipped_and_a_changed_byte_fails_to_decrypt() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let (left, right) = (Guest::new(), Guest::new());
        std::thread::scope(|scope| {
            let accepting = scope.spawn(|| SecureStream::accept(listener.accept().unwrap().0, &right.identity).unwrap().unwrap());
            let mut sender = SecureStream::connect(TcpStream::connect(address).unwrap(), &left.identity).unwrap().unwrap();
            let mut receiver = accepting.join().unwrap();
            assert_eq!((receiver.remote_uuid.as_str(), receiver.remote_key), (left.identity.uuid.as_str(), left.identity.public));
            let long = pattern(MAX_PLAIN * 2 + 7, 2);
            let mut got = vec![0u8; long.len()];
            std::thread::scope(|inner| {
                let writing = inner.spawn(|| sender.write_all(&long));
                receiver.read_exact(&mut got).unwrap();
                writing.join().unwrap().unwrap();
            });
            assert!(got == long);
            for text in [&b""[..], b"", b"after"] {
                let mut message = vec![0u8; text.len() + TAG];
                sender.noise.write_message(text, &mut message).unwrap();
                let mut record = Vec::new();
                push_record(&mut record, &message);
                sender.tcp.write_all(&record).unwrap();
            }
            let len = receiver.read(&mut got).unwrap();
            assert_eq!(&got[..len], b"after", "empty records are skipped");
            let mut message = vec![0u8; 5 + TAG];
            sender.noise.write_message(b"hello", &mut message).unwrap();
            message[2] ^= 1;
            let mut record = Vec::new();
            push_record(&mut record, &message);
            sender.tcp.write_all(&record).unwrap();
            assert_eq!(receiver.read(&mut got).unwrap_err().kind(), io::ErrorKind::InvalidData);
        });
    }

    #[test]
    fn a_closed_connection_reads_as_the_end() {
        let host = Host::new(Answer::No);
        let guest = Guest::new();
        assert_eq!(guest.text(&host, "x"), Err(DECLINED.into()));
        let mut stream = guest.stream(&host);
        write_request(&mut stream, KIND_RESUME, &object(sender_fields(&guest.identity, "G", 0))).unwrap();
        assert!(read_reply(&mut stream).unwrap().is_err());
        assert_eq!(stream.read(&mut [0u8; 4]).unwrap(), 0);
    }

    #[test]
    fn a_dead_address_is_skipped_for_the_next_one() {
        let host = Host::new(Answer::Yes);
        let guest = Guest::new();
        let dead = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        let addrs = [dead, host.server.address];
        send_text(&addrs, &host.uuid, &guest.identity, &guest.trust, "G", 0, "hi", &never()).unwrap();
        assert_eq!(connect_any(&addrs, &guest.identity, &host.uuid).unwrap().unwrap().1, host.server.address);
    }
}
