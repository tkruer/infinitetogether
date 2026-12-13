//! Co-op transport (Phase 3): ENet over UDP, direct IP, exactly one remote player.
//!
//! Internet play is meant to run over Tailscale (join the host's 100.x address or MagicDNS
//! name; [`join`] resolves host names), so no port forwarding is needed. See README.md.
//! All ENet work happens on one network thread. Other threads talk to it only through the
//! functions below (commands in, a status snapshot out); nothing here touches the game.

pub mod protocol;

mod addrs;

use std::collections::VecDeque;
use std::ffi::CStr;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rusty_enet as enet;

pub use addrs::{LocalAddr, local_ipv4};
use protocol::{CHAN_RELIABLE, CHAN_STATE, CHANNELS};

pub const DEFAULT_PORT: u16 = 7777;
/// 20 Hz state.
pub const SEND_INTERVAL_MS: u64 = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Hosting,
    Connecting,
    Handshake,
    Connected,
    Error,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Idle => "Idle",
            Phase::Hosting => "Hosting",
            Phase::Connecting => "Connecting",
            Phase::Handshake => "Handshake",
            Phase::Connected => "Connected",
            Phase::Error => "Error",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Config {
    pub mod_version: String,
    /// SHA-256 hex of the local exe; the peer must match.
    pub exe_hash: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// Called from the network thread.
pub type LogFn = fn(Level, &str);

fn stderr_log(level: Level, msg: &str) {
    let tag = match level {
        Level::Info => "INF",
        Level::Warn => "WRN",
        Level::Error => "ERR",
    };
    eprintln!("[net {tag}] {msg}");
}

fn no_action(_: &'static CStr) {}
fn no_thread_start() {}

static LOGGER: RwLock<LogFn> = RwLock::new(stderr_log);
static THREAD_START: RwLock<fn()> = RwLock::new(no_thread_start);
static ACTION: RwLock<fn(&'static CStr)> = RwLock::new(no_action);

/// Default: stderr.
pub fn set_logger(f: LogFn) {
    *LOGGER.write().unwrap_or_else(|e| e.into_inner()) = f;
}

/// Crash diagnostics for the DLL: `thread_start` runs first on the network thread (to record
/// its id), `action` receives a static label before notable steps ("net.DoHost", ...).
pub fn set_crash_hooks(thread_start: fn(), action: fn(&'static CStr)) {
    *THREAD_START.write().unwrap_or_else(|e| e.into_inner()) = thread_start;
    *ACTION.write().unwrap_or_else(|e| e.into_inner()) = action;
}

fn log(level: Level, msg: &str) {
    (*LOGGER.read().unwrap_or_else(|e| e.into_inner()))(level, msg);
}

fn action(label: &'static CStr) {
    (*ACTION.read().unwrap_or_else(|e| e.into_inner()))(label);
}

// ---- clocks -----------------------------------------------------------------------------------

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Monotonic milliseconds (QueryPerformanceCounter on Windows; wraps like any u32 clock). The
/// clock for [`protocol::State::time_ms`] and [`Status::remote_recv_ms`]. Any thread.
pub fn now_ms() -> u32 {
    EPOCH.elapsed().as_millis() as u32
}

/// Monotonic milliseconds that never wrap (the role GetTickCount64 had).
fn tick_ms() -> u64 {
    EPOCH.elapsed().as_millis() as u64
}

// ---- commands and status (shared) -------------------------------------------------------------

enum Command {
    Host { port: u16, bind_ip: String },
    Join { host: String, port: u16 },
    Disconnect,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub phase: Phase,
    /// Human-readable: what we are doing / why it failed.
    pub detail: String,
    /// "ip:port"
    pub peer: String,
    pub peer_mod_version: String,
    pub ping_ms: u32,
    /// State packets.
    pub sent: u32,
    pub received: u32,
    pub has_remote: bool,
    pub remote: protocol::State,
    /// Since the last remote state arrived (refreshed at 20 Hz).
    pub remote_age_ms: u32,
    /// [`now_ms`] when `remote` arrived.
    pub remote_recv_ms: u32,
}

#[derive(Default)]
struct Shared {
    commands: VecDeque<Command>,
    status: Status,
    local: Option<protocol::State>,
    thread: Option<JoinHandle<()>>,
}

static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(Default::default);
static STOP: AtomicBool = AtomicBool::new(false);

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|e| e.into_inner())
}

fn set_phase(phase: Phase, detail: String) {
    log(
        if phase == Phase::Error {
            Level::Error
        } else {
            Level::Info
        },
        &format!("{}: {detail}", phase.name()),
    );
    let mut s = shared();
    s.status.phase = phase;
    s.status.detail = detail;
}

// ---- the socket -------------------------------------------------------------------------------

/// `std::net::UdpSocket` with the error handling of ENet's own win32.c: an ICMP "port
/// unreachable" answer to an earlier datagram (WSAECONNRESET, e.g. while joining a host that is
/// not listening yet) and an oversized datagram (WSAEMSGSIZE) are not socket failures.
struct Udp(UdpSocket);

const WSAEMSGSIZE: i32 = 10040;

impl enet::Socket for Udp {
    type Address = SocketAddr;
    type Error = io::Error;

    fn init(&mut self, _: enet::SocketOptions) -> io::Result<()> {
        self.0.set_nonblocking(true)?;
        self.0.set_broadcast(true)
    }

    fn send(&mut self, address: SocketAddr, buffer: &[u8]) -> io::Result<usize> {
        match self.0.send_to(buffer, address) {
            Ok(n) => Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionReset
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }

    fn receive(
        &mut self,
        buffer: &mut [u8; enet::MTU_MAX],
    ) -> io::Result<Option<(SocketAddr, enet::PacketReceived)>> {
        match self.0.recv_from(buffer) {
            Ok((n, from)) => Ok(Some((from, enet::PacketReceived::Complete(n)))),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::ConnectionReset
                ) || e.raw_os_error() == Some(WSAEMSGSIZE) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }
}

// Internet play goes over Tailscale, whose tunnel MTU is 1280 bytes (~1252 of UDP payload).
// ENet's default of 1392 could send datagrams that do not fit, so stay well below it.
const MTU: u16 = 1200;

fn make_host(bind: SocketAddr, peer_limit: usize) -> Option<enet::Host<Udp>> {
    let socket = UdpSocket::bind(bind).ok()?;
    let settings = enet::HostSettings {
        peer_limit,
        channel_limit: usize::from(CHANNELS),
        ..Default::default()
    };
    let mut host = enet::Host::new(Udp(socket), settings).ok()?;
    host.set_mtu(MTU).ok()?; // must be set before any peer connects
    Some(host)
}

/// First IPv4 address of `host` (an IP or a name, e.g. Tailscale MagicDNS): ENet is IPv4 only.
fn resolve(host: &str, port: u16) -> Option<SocketAddr> {
    (host, port)
        .to_socket_addrs()
        .ok()?
        .find(SocketAddr::is_ipv4)
}

fn prefix8(s: &str) -> String {
    s.chars().take(8).collect()
}

// ---- network-thread state (only the network thread touches it) --------------------------------

struct Net {
    cfg: Config,
    host: Option<enet::Host<Udp>>,
    /// The one remote player.
    peer: Option<enet::PeerID>,
    hosting: bool,
    /// Their Hello was valid.
    peer_ok: bool,
    /// We or they rejected: keep the Error phase after the disconnect.
    rejected: bool,
    /// Shown by a host that keeps listening after a rejection.
    reject_reason: String,
    port: u16,
    next_send: u64,
    last_remote: u64,
    seq: u32,
}

impl Net {
    fn new(cfg: Config) -> Self {
        Self {
            cfg,
            host: None,
            peer: None,
            hosting: false,
            peer_ok: false,
            rejected: false,
            reject_reason: String::new(),
            port: 0,
            next_send: 0,
            last_remote: 0,
            seq: 0,
        }
    }

    fn addr_of(&self, peer: enet::PeerID) -> String {
        self.host
            .as_ref()
            .and_then(|h| h.get_peer(peer))
            .and_then(|p| p.address())
            .map_or_else(|| "?".to_owned(), |a| a.to_string())
    }

    fn send_to(&mut self, peer: enet::PeerID, bytes: &[u8], channel: u8, reliable: bool) {
        let Some(p) = self.host.as_mut().and_then(|h| h.get_peer_mut(peer)) else {
            return;
        };
        let packet = if reliable {
            enet::Packet::reliable(bytes)
        } else {
            enet::Packet::unreliable(bytes)
        };
        let _ = p.send(channel, &packet);
    }

    fn send(&mut self, bytes: &[u8], channel: u8, reliable: bool) {
        if let Some(peer) = self.peer {
            self.send_to(peer, bytes, channel, reliable);
        }
    }

    fn close_host(&mut self) {
        if let (Some(host), Some(peer)) = (self.host.as_mut(), self.peer)
            && let Some(p) = host.get_peer_mut(peer)
        {
            p.disconnect_now(0);
        }
        if let Some(mut host) = self.host.take() {
            host.flush();
        }
        self.peer = None;
        self.peer_ok = false;
        self.hosting = false;
        let mut s = shared();
        s.status.peer.clear();
        s.status.peer_mod_version.clear();
        s.status.has_remote = false;
        s.status.ping_ms = 0;
    }

    fn do_host(&mut self, port: u16, bind_ip: &str) {
        action(c"net.DoHost");
        self.close_host();
        self.rejected = false;
        self.reject_reason.clear();
        let ip = if bind_ip.is_empty() {
            Ipv4Addr::UNSPECIFIED
        } else if let Ok(ip) = bind_ip.parse() {
            ip
        } else {
            return set_phase(Phase::Error, format!("bad bind address: {bind_ip}"));
        };
        // 2 peer slots: one player, plus one spare so a third party can be told "session full".
        let Some(host) = make_host(SocketAddrV4::new(ip, port).into(), 2) else {
            return set_phase(
                Phase::Error,
                format!("cannot listen on UDP port {port} (in use?)"),
            );
        };
        self.host = Some(host);
        self.hosting = true;
        self.port = port;
        set_phase(
            Phase::Hosting,
            format!("waiting for a player on UDP port {port}"),
        );
    }

    fn do_join(&mut self, host_name: &str, port: u16) {
        action(c"net.DoJoin");
        self.close_host();
        self.rejected = false;
        self.reject_reason.clear();
        // A host name (e.g. Tailscale MagicDNS) can take seconds to resolve and blocks this
        // thread: show it, so the overlay disables Host/Join meanwhile instead of looking stuck.
        set_phase(Phase::Connecting, format!("looking up {host_name}..."));
        let Some(addr) = resolve(host_name, port) else {
            return set_phase(Phase::Error, format!("bad address: {host_name}"));
        };
        let Some(mut host) = make_host(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into(), 1)
        else {
            return set_phase(Phase::Error, "cannot create a UDP socket".to_owned());
        };
        let Ok(peer) = host.connect(addr, usize::from(CHANNELS), 0) else {
            return set_phase(Phase::Error, "connect failed".to_owned());
        };
        // ENet only checks timeouts when a resend is due (0.5, 1.5, 3.5, 7.5, 15.5 s), so a 5 s
        // maximum gives up at ~7.5 s. on_connect() relaxes it to 8 s for the live session.
        peer.set_timeout(32, 3000, 5000);
        self.peer = Some(peer.id());
        self.host = Some(host);
        set_phase(Phase::Connecting, format!("connecting to {addr}"));
    }

    fn reject(&mut self, reason: String) {
        log(Level::Warn, &format!("Rejecting peer: {reason}"));
        self.send(
            &protocol::Reject {
                reason: reason.clone(),
            }
            .encode(),
            CHAN_RELIABLE,
            true,
        );
        if let (Some(host), Some(peer)) = (self.host.as_mut(), self.peer)
            && let Some(p) = host.get_peer_mut(peer)
        {
            p.disconnect_later(0); // after the Reject is delivered
        }
        self.rejected = true;
        self.reject_reason.clone_from(&reason);
        set_phase(Phase::Error, format!("rejected peer: {reason}"));
    }

    fn on_connect(&mut self, peer: enet::PeerID) {
        action(c"net.OnConnect");
        let addr = self.addr_of(peer);
        if self.hosting && self.peer.is_some_and(|p| p != peer) {
            log(
                Level::Warn,
                &format!("Extra connection from {addr} refused (session full)"),
            );
            let reject = protocol::Reject {
                reason: "session full: the host already has a player".into(),
            };
            self.send_to(peer, &reject.encode(), CHAN_RELIABLE, true);
            if let Some(p) = self.host.as_mut().and_then(|h| h.get_peer_mut(peer)) {
                p.disconnect_later(0);
            }
            return;
        }
        self.peer = Some(peer);
        self.peer_ok = false;
        if let Some(p) = self.host.as_mut().and_then(|h| h.get_peer_mut(peer)) {
            p.set_timeout(32, 3000, 8000); // drop a silent peer after ~8 s
        }
        {
            let mut s = shared();
            s.status.peer.clone_from(&addr);
            s.status.sent = 0;
            s.status.received = 0;
        }
        let hello = protocol::Hello {
            mod_version: self.cfg.mod_version.clone(),
            exe_hash: self.cfg.exe_hash.clone(),
            ..Default::default()
        };
        self.send(&hello.encode(), CHAN_RELIABLE, true);
        set_phase(Phase::Handshake, format!("checking versions with {addr}"));
    }

    fn on_receive(&mut self, peer: enet::PeerID, data: &[u8]) {
        if self.peer != Some(peer) {
            return;
        }
        let Some(kind) = protocol::peek_type(data) else {
            return;
        }; // not ours: ignore silently
        match kind {
            protocol::Type::Hello => {
                let Some(h) = protocol::Hello::decode(data) else {
                    return self.reject("malformed hello".to_owned());
                };
                if h.version != protocol::VERSION {
                    return self.reject(format!(
                        "protocol version {} vs ours {}: update the mod on both PCs",
                        h.version,
                        protocol::VERSION
                    ));
                }
                if !h.exe_hash.eq_ignore_ascii_case(&self.cfg.exe_hash) {
                    return self.reject(format!(
                        "different game exe ({}... vs ours {}...): both PCs need the same game build",
                        prefix8(&h.exe_hash),
                        prefix8(&self.cfg.exe_hash)
                    ));
                }
                if h.mod_version != self.cfg.mod_version {
                    log(
                        Level::Warn,
                        &format!(
                            "Peer runs mod {}, we run {} (protocol matches, continuing)",
                            h.mod_version, self.cfg.mod_version
                        ),
                    );
                }
                self.peer_ok = true;
                shared().status.peer_mod_version = h.mod_version;
                set_phase(
                    Phase::Connected,
                    format!("connected to {}", self.addr_of(peer)),
                );
            }
            protocol::Type::Reject => {
                let why = protocol::Reject::decode(data)
                    .map_or_else(|| "(no reason)".to_owned(), |r| r.reason);
                self.rejected = true;
                self.reject_reason = format!("they rejected us: {why}");
                set_phase(Phase::Error, format!("the other player rejected us: {why}"));
            }
            protocol::Type::State => {
                if !self.peer_ok {
                    return;
                }
                let Some(state) = protocol::State::decode(data) else {
                    return;
                };
                self.last_remote = tick_ms();
                let recv_ms = now_ms();
                let mut s = shared();
                s.status.remote = state;
                s.status.remote_recv_ms = recv_ms;
                s.status.has_remote = true;
                s.status.received = s.status.received.wrapping_add(1);
            }
        }
    }

    fn on_disconnect(&mut self, peer: enet::PeerID) {
        action(c"net.OnDisconnect");
        if self.peer != Some(peer) {
            return; // an extra connection we refused
        }
        self.peer = None;
        self.peer_ok = false;
        {
            let mut s = shared();
            s.status.has_remote = false;
            s.status.peer.clear();
            s.status.ping_ms = 0;
        }
        if self.hosting {
            // Keep listening: the other player may reconnect (an open socket is never "Error").
            // A rejection stays visible in the detail text.
            let port = self.port;
            if self.rejected {
                set_phase(
                    Phase::Hosting,
                    format!(
                        "waiting on UDP port {port} (last player rejected: {})",
                        self.reject_reason
                    ),
                );
            } else {
                set_phase(
                    Phase::Hosting,
                    format!("player left; waiting on UDP port {port}"),
                );
            }
            self.rejected = false;
        } else {
            if !self.rejected {
                set_phase(
                    Phase::Error,
                    "disconnected (host unreachable, closed or timed out)".to_owned(),
                );
            }
            self.close_host();
        }
    }

    fn process_commands(&mut self) {
        let mut cmds = std::mem::take(&mut shared().commands);
        // Every command starts from scratch (close_host), so only the newest one matters: this
        // also absorbs double clicks queued while the thread was busy (e.g. resolving a name).
        let Some(cmd) = cmds.pop_back() else { return };
        if !cmds.is_empty() {
            log(
                Level::Info,
                &format!("Skipping {} superseded command(s)", cmds.len()),
            );
        }
        match cmd {
            Command::Host { port, bind_ip } => self.do_host(port, &bind_ip),
            Command::Join { host, port } => self.do_join(&host, port),
            Command::Disconnect => {
                action(c"net.disconnect");
                self.close_host();
                self.rejected = false;
                self.reject_reason.clear();
                set_phase(Phase::Idle, "not connected".to_owned());
            }
        }
    }

    /// Dispatches every event ENet has for us right now.
    fn pump(&mut self) {
        loop {
            let Some(host) = self.host.as_mut() else {
                return;
            }; // a handler closed the host
            let event = match host.service() {
                Ok(Some(event)) => event.no_ref(),
                Ok(None) => return,
                Err(e) => return log(Level::Error, &format!("ENet service failed: {e}")),
            };
            match event {
                enet::EventNoRef::Connect { peer, .. } => self.on_connect(peer),
                enet::EventNoRef::Receive { peer, packet, .. } => {
                    self.on_receive(peer, packet.data())
                }
                enet::EventNoRef::Disconnect { peer, .. } => self.on_disconnect(peer),
            }
        }
    }

    fn send_state_if_due(&mut self) {
        let Some(peer) = self.peer.filter(|_| self.peer_ok) else {
            return;
        };
        // Fixed schedule (not "50 ms since the last send"), so the rate stays at 20 Hz even
        // when this loop wakes up late.
        let now = tick_ms();
        if now < self.next_send {
            return;
        }
        self.next_send = if now - self.next_send > 4 * SEND_INTERVAL_MS {
            now + SEND_INTERVAL_MS
        } else {
            self.next_send + SEND_INTERVAL_MS
        };
        let rtt = self
            .host
            .as_ref()
            .and_then(|h| h.get_peer(peer))
            .map_or(0, |p| p.round_trip_time().as_millis() as u32);
        let mut state = {
            let mut s = shared();
            let Some(local) = s.local.clone() else { return };
            s.status.sent = s.status.sent.wrapping_add(1);
            s.status.ping_ms = rtt;
            s.status.remote_age_ms = if s.status.has_remote {
                (now - self.last_remote) as u32
            } else {
                0
            };
            local
        };
        self.seq = self.seq.wrapping_add(1);
        state.seq = self.seq;
        self.send(&state.encode(), CHAN_STATE, false);
    }

    fn run(mut self) {
        (*THREAD_START.read().unwrap_or_else(|e| e.into_inner()))();
        log(
            Level::Info,
            &format!(
                "Network thread started (ENet 1.3.18 via rusty_enet, protocol {})",
                protocol::VERSION
            ),
        );
        while !STOP.load(Ordering::Relaxed) {
            self.process_commands();
            if self.host.is_none() {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            self.pump();
            if self.host.is_some() {
                self.send_state_if_due();
            }
            // rusty_enet never blocks waiting for traffic (the C library waited up to 5 ms in
            // enet_host_service): poll at ~1 kHz instead.
            thread::sleep(Duration::from_millis(1));
        }
        self.close_host();
        log(Level::Info, "Network thread stopped");
    }
}

fn push(c: Command) {
    shared().commands.push_back(c);
}

/// Starts the network thread (idempotent). False if the thread cannot be created.
pub fn start(cfg: Config) -> bool {
    let mut s = shared();
    if s.thread.is_some() {
        return true;
    }
    STOP.store(false, Ordering::Relaxed);
    s.status.detail = "not connected".to_owned();
    match thread::Builder::new()
        .name("it-net".into())
        .spawn(move || Net::new(cfg).run())
    {
        Ok(t) => {
            s.thread = Some(t);
            true
        }
        Err(_) => {
            s.status.phase = Phase::Error;
            s.status.detail = "cannot start the network thread".to_owned();
            false
        }
    }
}

/// Listen for one player. `bind_ip` "" = all interfaces (what real hosting needs; Windows asks
/// to allow it through the firewall the first time); "127.0.0.1" = this PC only (tests).
pub fn host(port: u16, bind_ip: &str) {
    push(Command::Host {
        port,
        bind_ip: bind_ip.to_owned(),
    });
}

/// IP or host name (e.g. Tailscale MagicDNS).
pub fn join(host: &str, port: u16) {
    push(Command::Join {
        host: host.to_owned(),
        port,
    });
}

/// Back to Idle.
pub fn disconnect() {
    push(Command::Disconnect);
}

/// Stops the thread (tools; the DLL never calls it).
pub fn shutdown() {
    let Some(t) = shared().thread.take() else {
        return;
    };
    STOP.store(true, Ordering::Relaxed);
    let _ = t.join();
}

/// Latest local player state; the network thread sends it at 20 Hz while connected.
pub fn set_local_state(s: &protocol::State) {
    shared().local = Some(s.clone());
}

pub fn status() -> Status {
    shared().status.clone()
}
