//! User-mode NAT through libslirp, the library QEMU's user networking uses.
//!
//! libslirp is loaded at run time from a path the caller gives (Ferro ships it with its
//! QEMU), so the crate builds without it. It isn't thread-safe: one thread per VM owns the
//! `Slirp` instance and runs a `poll` loop over its sockets, a wake-up pipe and its timers.
//! The guest's frames reach that thread through a channel and the pipe; libslirp's frames
//! for the guest go straight to [`NetRx`].
//!
//! The guest's network is QEMU's: 10.0.2.0/24, the host (and gateway) at 10.0.2.2, DNS at
//! 10.0.2.3 and DHCP leases from 10.0.2.15, plus IPv6 on fec0::/64.

use std::ffi::{CString, c_char, c_int, c_void};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Instant;

use super::{FrameSink, NetBackend, NetRx};
use crate::{Error, Result};

/// The guest network.
const NETWORK: [u8; 4] = [10, 0, 2, 0];
const NETMASK: [u8; 4] = [255, 255, 255, 0];
/// The host, as the guest sees it. Also its default gateway.
const HOST: [u8; 4] = [10, 0, 2, 2];
/// The DNS server the guest is given, which forwards to the host's.
const NAMESERVER: [u8; 4] = [10, 0, 2, 3];
/// The first DHCP lease, which the guest gets.
pub(crate) const GUEST: [u8; 4] = [10, 0, 2, 15];
/// The IPv6 prefix fec0::/64, and the host and DNS server in it.
const PREFIX6: [u8; 16] = [0xfe, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const HOST6: [u8; 16] = [0xfe, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
const NAMESERVER6: [u8; 16] = [0xfe, 0xc0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3];

/// The longest the poll loop sleeps, in milliseconds, when nothing asks for less.
const MAX_POLL_MS: u32 = 1000;

/// TCP or UDP, for a port forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

/// Connections to a host port that go to a guest port, so services in the guest (SSH, a web
/// server) can be reached from the Mac.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortForward {
    /// TCP or UDP.
    pub protocol: Protocol,
    /// The host address to listen on: 127.0.0.1 keeps it to this Mac.
    pub host_addr: Ipv4Addr,
    /// The host port.
    pub host_port: u16,
    /// The guest port. Connections go to the guest's DHCP address.
    pub guest_port: u16,
}

/// User-mode NAT through libslirp.
#[derive(Clone, Debug)]
pub struct Slirp {
    /// Where `libslirp.0.dylib` (or `libslirp.so.0`) is.
    pub library: PathBuf,
    /// Host ports to forward to the guest.
    pub port_forwards: Vec<PortForward>,
}

impl NetBackend for Slirp {
    fn start(self: Box<Self>, rx: Arc<NetRx>) -> Result<Box<dyn FrameSink>> {
        let api = Api::load(&self.library)?;
        let (wake_read, wake_write) = pipe()?;
        let (tx, frames) = mpsc::channel();
        let (started, result) = mpsc::sync_channel(1);
        let forwards = self.port_forwards;
        std::thread::Builder::new()
            .name("net-slirp".into())
            .spawn(move || run(api, rx, frames, wake_read, &forwards, started))
            .map_err(|source| Error::Os { context: "starting the network thread", source })?;
        result.recv().map_err(|_| Error::Network("the network thread stopped while starting".into()))??;
        Ok(Box::new(SlirpSink { tx: Some(tx), wake: wake_write }))
    }
}

/// The guest's side of the backend: queues frames for the slirp thread and wakes it.
struct SlirpSink {
    tx: Option<Sender<Vec<u8>>>,
    wake: OwnedFd,
}

impl SlirpSink {
    fn wake(&self) {
        // The pipe is non-blocking: if it's full, the thread is already due to wake.
        let byte = 1u8;
        // SAFETY: writes one byte from a live local to a pipe this sink owns.
        unsafe { libc::write(self.wake.as_raw_fd(), (&raw const byte).cast(), 1) };
    }
}

impl FrameSink for SlirpSink {
    fn send(&mut self, frame: &[u8]) {
        if let Some(tx) = &self.tx
            && tx.send(frame.to_vec()).is_ok()
        {
            self.wake();
        }
    }
}

impl Drop for SlirpSink {
    fn drop(&mut self) {
        // Closing the channel and waking the thread makes it clean up and return.
        self.tx = None;
        self.wake();
    }
}

fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for the two descriptors pipe() writes.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(Error::Os {
            context: "creating the network wake-up pipe",
            source: std::io::Error::last_os_error(),
        });
    }
    for fd in fds {
        // SAFETY: fcntl on descriptors pipe() just returned.
        unsafe {
            libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    // SAFETY: both descriptors are open and owned by nothing else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

// --- libslirp's C interface (libslirp.h, 4.x) -------------------------------------------

/// `struct in_addr`: an IPv4 address in network byte order.
#[repr(C)]
#[derive(Clone, Copy)]
struct InAddr(u32);

impl InAddr {
    fn new(octets: [u8; 4]) -> InAddr {
        InAddr(u32::from_ne_bytes(octets))
    }
}

/// `struct in6_addr`.
#[repr(C, align(4))]
#[derive(Clone, Copy)]
struct In6Addr([u8; 16]);

/// `SlirpConfig`, all fields up to version 6. Version 1 is what this backend fills in;
/// libslirp reads only the fields that version has.
#[repr(C)]
struct Config {
    version: u32,
    restricted: c_int,
    in_enabled: bool,
    vnetwork: InAddr,
    vnetmask: InAddr,
    vhost: InAddr,
    in6_enabled: bool,
    vprefix_addr6: In6Addr,
    vprefix_len: u8,
    vhost6: In6Addr,
    vhostname: *const c_char,
    tftp_server_name: *const c_char,
    tftp_path: *const c_char,
    bootfile: *const c_char,
    vdhcp_start: InAddr,
    vnameserver: InAddr,
    vnameserver6: In6Addr,
    vdnssearch: *const *const c_char,
    vdomainname: *const c_char,
    if_mtu: usize,
    if_mru: usize,
    disable_host_loopback: bool,
    enable_emu: bool,
    outbound_addr: *const c_void,
    outbound_addr6: *const c_void,
    disable_dns: bool,
    disable_dhcp: bool,
    mfr_id: u32,
    oob_eth_addr: [u8; 6],
}

type TimerCb = unsafe extern "C" fn(*mut c_void);
type AddPollCb = unsafe extern "C" fn(c_int, c_int, *mut c_void) -> c_int;
type GetREventsCb = unsafe extern "C" fn(c_int, *mut c_void) -> c_int;

/// `SlirpCb`. The fields after `notify` are used only by config version 4 and later.
#[repr(C)]
struct Callbacks {
    send_packet: unsafe extern "C" fn(*const c_void, usize, *mut c_void) -> isize,
    guest_error: unsafe extern "C" fn(*const c_char, *mut c_void),
    clock_get_ns: unsafe extern "C" fn(*mut c_void) -> i64,
    timer_new: unsafe extern "C" fn(TimerCb, *mut c_void, *mut c_void) -> *mut c_void,
    timer_free: unsafe extern "C" fn(*mut c_void, *mut c_void),
    timer_mod: unsafe extern "C" fn(*mut c_void, i64, *mut c_void),
    register_poll_fd: unsafe extern "C" fn(c_int, *mut c_void),
    unregister_poll_fd: unsafe extern "C" fn(c_int, *mut c_void),
    notify: unsafe extern "C" fn(*mut c_void),
    init_completed: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    timer_new_opaque: Option<unsafe extern "C" fn(c_int, *mut c_void, *mut c_void) -> *mut c_void>,
    register_poll_socket: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
    unregister_poll_socket: Option<unsafe extern "C" fn(c_int, *mut c_void)>,
}

/// `SLIRP_POLL_*`.
mod poll_flag {
    pub const IN: i32 = 1 << 0;
    pub const OUT: i32 = 1 << 1;
    pub const PRI: i32 = 1 << 2;
    pub const ERR: i32 = 1 << 3;
    pub const HUP: i32 = 1 << 4;
}

type NewFn = unsafe extern "C" fn(*const Config, *const Callbacks, *mut c_void) -> *mut c_void;
type CleanupFn = unsafe extern "C" fn(*mut c_void);
type PollFillFn = unsafe extern "C" fn(*mut c_void, *mut u32, AddPollCb, *mut c_void);
type PollPollFn = unsafe extern "C" fn(*mut c_void, c_int, GetREventsCb, *mut c_void);
type InputFn = unsafe extern "C" fn(*mut c_void, *const u8, c_int);
type AddHostFwdFn = unsafe extern "C" fn(*mut c_void, c_int, InAddr, c_int, InAddr, c_int) -> c_int;

/// The libslirp functions this backend calls, looked up in the loaded library.
struct Api {
    new: NewFn,
    cleanup: CleanupFn,
    pollfds_fill: PollFillFn,
    pollfds_poll: PollPollFn,
    input: InputFn,
    add_hostfwd: AddHostFwdFn,
}

// SAFETY: plain function pointers into a library that's never unloaded.
unsafe impl Send for Api {}

impl Api {
    fn load(path: &std::path::Path) -> Result<Api> {
        let cpath = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| Error::Network(format!("bad library path {}", path.display())))?;
        // SAFETY: dlopen with a valid C string. The handle is deliberately never closed, so
        // the function pointers below stay valid.
        let lib = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return Err(Error::Network(format!("can't load {}: {}", path.display(), dlerror())));
        }
        let sym = |name: &str| -> Result<*mut c_void> {
            let cname = CString::new(name).expect("symbol names have no NULs");
            // SAFETY: dlsym on a live handle with a valid C string.
            let ptr = unsafe { libc::dlsym(lib, cname.as_ptr()) };
            if ptr.is_null() { Err(Error::Network(format!("{} has no {name}", path.display()))) } else { Ok(ptr) }
        };
        // SAFETY: each symbol is the libslirp function of that name, whose C signature the
        // pointer type matches (libslirp.h).
        unsafe {
            Ok(Api {
                new: std::mem::transmute::<*mut c_void, NewFn>(sym("slirp_new")?),
                cleanup: std::mem::transmute::<*mut c_void, CleanupFn>(sym("slirp_cleanup")?),
                pollfds_fill: std::mem::transmute::<*mut c_void, PollFillFn>(sym("slirp_pollfds_fill")?),
                pollfds_poll: std::mem::transmute::<*mut c_void, PollPollFn>(sym("slirp_pollfds_poll")?),
                input: std::mem::transmute::<*mut c_void, InputFn>(sym("slirp_input")?),
                add_hostfwd: std::mem::transmute::<*mut c_void, AddHostFwdFn>(sym("slirp_add_hostfwd")?),
            })
        }
    }
}

fn dlerror() -> String {
    // SAFETY: dlerror returns null or a C string valid until the next dl* call.
    let msg = unsafe { libc::dlerror() };
    if msg.is_null() {
        "unknown error".into()
    } else {
        // SAFETY: non-null, NUL-terminated, from dlerror.
        unsafe { std::ffi::CStr::from_ptr(msg) }.to_string_lossy().into_owned()
    }
}

// --- the slirp thread --------------------------------------------------------------------

/// A libslirp timer.
struct Timer {
    cb: TimerCb,
    cb_opaque: *mut c_void,
    /// When it fires, in milliseconds on the clock `clock_get_ns` reports.
    expires_ms: Option<i64>,
}

/// What libslirp's callbacks reach through their `opaque` pointer. Lives on the slirp
/// thread's stack for as long as the `Slirp` instance does.
struct State {
    rx: Arc<NetRx>,
    start: Instant,
    pollfds: Vec<libc::pollfd>,
    timers: Vec<*mut Timer>,
}

impl State {
    fn now_ms(&self) -> i64 {
        self.start.elapsed().as_millis() as i64
    }
}

/// # Safety
/// For all the callbacks below: libslirp calls them on the slirp thread, during a libslirp
/// call made by [`run`], with `opaque` the `State` pointer `run` passed to `slirp_new`.
unsafe fn state<'a>(opaque: *mut c_void) -> &'a mut State {
    // SAFETY: see above; no other reference to the State is live during a libslirp call.
    unsafe { &mut *opaque.cast::<State>() }
}

unsafe extern "C" fn send_packet(buf: *const c_void, len: usize, opaque: *mut c_void) -> isize {
    // SAFETY: libslirp passes a buffer of `len` bytes.
    let frame = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) }.to_vec();
    // SAFETY: see `state`.
    unsafe { state(opaque) }.rx.deliver(frame);
    len as isize
}

unsafe extern "C" fn guest_error(msg: *const c_char, _opaque: *mut c_void) {
    // SAFETY: libslirp passes a NUL-terminated message.
    let msg = unsafe { std::ffi::CStr::from_ptr(msg) };
    log::debug!("slirp: guest error: {}", msg.to_string_lossy());
}

unsafe extern "C" fn clock_get_ns(opaque: *mut c_void) -> i64 {
    // SAFETY: see `state`.
    unsafe { state(opaque) }.start.elapsed().as_nanos() as i64
}

unsafe extern "C" fn timer_new(cb: TimerCb, cb_opaque: *mut c_void, opaque: *mut c_void) -> *mut c_void {
    let timer = Box::into_raw(Box::new(Timer { cb, cb_opaque, expires_ms: None }));
    // SAFETY: see `state`.
    unsafe { state(opaque) }.timers.push(timer);
    timer.cast()
}

unsafe extern "C" fn timer_free(timer: *mut c_void, opaque: *mut c_void) {
    // SAFETY: see `state`.
    let st = unsafe { state(opaque) };
    let timer = timer.cast::<Timer>();
    if let Some(i) = st.timers.iter().position(|&t| t == timer) {
        st.timers.swap_remove(i);
        // SAFETY: `timer` came from Box::into_raw in timer_new and is freed only here.
        drop(unsafe { Box::from_raw(timer) });
    }
}

unsafe extern "C" fn timer_mod(timer: *mut c_void, expire_ms: i64, _opaque: *mut c_void) {
    // SAFETY: libslirp passes a timer timer_new made and hasn't freed.
    unsafe { (*timer.cast::<Timer>()).expires_ms = Some(expire_ms) };
}

unsafe extern "C" fn register_poll_fd(_fd: c_int, _opaque: *mut c_void) {}

unsafe extern "C" fn unregister_poll_fd(_fd: c_int, _opaque: *mut c_void) {}

unsafe extern "C" fn notify(_opaque: *mut c_void) {}

unsafe extern "C" fn add_poll(fd: c_int, events: c_int, opaque: *mut c_void) -> c_int {
    let mut ev = 0;
    for (slirp, sys) in poll_map() {
        if events & slirp != 0 {
            ev |= sys;
        }
    }
    // SAFETY: see `state`.
    let st = unsafe { state(opaque) };
    st.pollfds.push(libc::pollfd { fd, events: ev, revents: 0 });
    (st.pollfds.len() - 1) as c_int
}

unsafe extern "C" fn get_revents(idx: c_int, opaque: *mut c_void) -> c_int {
    // SAFETY: see `state`.
    let st = unsafe { state(opaque) };
    let Some(pfd) = usize::try_from(idx).ok().and_then(|i| st.pollfds.get(i)) else { return 0 };
    let mut ev = 0;
    for (slirp, sys) in poll_map() {
        if pfd.revents & sys != 0 {
            ev |= slirp;
        }
    }
    if pfd.revents & libc::POLLNVAL != 0 {
        ev |= poll_flag::ERR;
    }
    ev
}

fn poll_map() -> [(c_int, i16); 5] {
    [
        (poll_flag::IN, libc::POLLIN),
        (poll_flag::OUT, libc::POLLOUT),
        (poll_flag::PRI, libc::POLLPRI),
        (poll_flag::ERR, libc::POLLERR),
        (poll_flag::HUP, libc::POLLHUP),
    ]
}

static CALLBACKS: Callbacks = Callbacks {
    send_packet,
    guest_error,
    clock_get_ns,
    timer_new,
    timer_free,
    timer_mod,
    register_poll_fd,
    unregister_poll_fd,
    notify,
    init_completed: None,
    timer_new_opaque: None,
    register_poll_socket: None,
    unregister_poll_socket: None,
};

/// The slirp thread: create the instance, report how that went, then pass frames and
/// socket events until the sink is dropped.
fn run(
    api: Api,
    rx: Arc<NetRx>,
    frames: Receiver<Vec<u8>>,
    wake: OwnedFd,
    forwards: &[PortForward],
    started: mpsc::SyncSender<Result<()>>,
) {
    let config = Config {
        version: 1,
        restricted: 0,
        in_enabled: true,
        vnetwork: InAddr::new(NETWORK),
        vnetmask: InAddr::new(NETMASK),
        vhost: InAddr::new(HOST),
        in6_enabled: true,
        vprefix_addr6: In6Addr(PREFIX6),
        vprefix_len: 64,
        vhost6: In6Addr(HOST6),
        vhostname: std::ptr::null(),
        tftp_server_name: std::ptr::null(),
        tftp_path: std::ptr::null(),
        bootfile: std::ptr::null(),
        vdhcp_start: InAddr::new(GUEST),
        vnameserver: InAddr::new(NAMESERVER),
        vnameserver6: In6Addr(NAMESERVER6),
        vdnssearch: std::ptr::null(),
        vdomainname: std::ptr::null(),
        if_mtu: 0,
        if_mru: 0,
        disable_host_loopback: false,
        enable_emu: false,
        outbound_addr: std::ptr::null(),
        outbound_addr6: std::ptr::null(),
        disable_dns: false,
        disable_dhcp: false,
        mfr_id: 0,
        oob_eth_addr: [0; 6],
    };
    let mut st = State { rx, start: Instant::now(), pollfds: Vec::new(), timers: Vec::new() };
    let opaque = (&raw mut st).cast::<c_void>();
    // SAFETY: valid config and callbacks; `st` outlives the instance (cleaned up below).
    let slirp = unsafe { (api.new)(&config, &CALLBACKS, opaque) };
    if slirp.is_null() {
        let _ = started.send(Err(Error::Network("slirp_new failed".into())));
        return;
    }
    for fwd in forwards {
        let udp = (fwd.protocol == Protocol::Udp) as c_int;
        let host = InAddr::new(fwd.host_addr.octets());
        // SAFETY: a live instance; plain values.
        let r = unsafe {
            (api.add_hostfwd)(slirp, udp, host, fwd.host_port.into(), InAddr::new(GUEST), fwd.guest_port.into())
        };
        if r < 0 {
            log::warn!(
                "can't forward {:?} {}:{} to the guest; is it in use?",
                fwd.protocol,
                fwd.host_addr,
                fwd.host_port
            );
        } else {
            log::info!(
                "forwarding {:?} {}:{} to guest port {}",
                fwd.protocol,
                fwd.host_addr,
                fwd.host_port,
                fwd.guest_port
            );
        }
    }
    let _ = started.send(Ok(()));

    let wake_fd = wake.as_raw_fd();
    'outer: loop {
        loop {
            match frames.try_recv() {
                Ok(frame) => {
                    // SAFETY: a live instance and a buffer of the length given.
                    unsafe { (api.input)(slirp, frame.as_ptr(), frame.len() as c_int) };
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'outer,
            }
        }

        // SAFETY: no reference into `st` is held across the libslirp calls below; the
        // callbacks reach it through `opaque`.
        unsafe { (*opaque.cast::<State>()).pollfds.clear() };
        unsafe {
            (*opaque.cast::<State>()).pollfds.push(libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 })
        };
        let mut timeout = MAX_POLL_MS;
        // SAFETY: a live instance; `add_poll` gets `opaque`.
        unsafe { (api.pollfds_fill)(slirp, &mut timeout, add_poll, opaque) };
        let timeout = timeout.min(next_timer_ms(opaque).unwrap_or(MAX_POLL_MS));

        let ret = {
            // SAFETY: as above; the borrow ends before libslirp is called again.
            let st = unsafe { &mut *opaque.cast::<State>() };
            // SAFETY: `pollfds` is a live array of that many entries.
            unsafe { libc::poll(st.pollfds.as_mut_ptr(), st.pollfds.len() as libc::nfds_t, timeout as c_int) }
        };
        drain(wake_fd);
        // SAFETY: a live instance; `get_revents` gets `opaque`.
        unsafe { (api.pollfds_poll)(slirp, (ret < 0) as c_int, get_revents, opaque) };
        fire_timers(opaque);
    }

    // SAFETY: the instance is live and not used again. Its timers are freed through
    // timer_free during cleanup.
    unsafe { (api.cleanup)(slirp) };
    for timer in st.timers.drain(..) {
        // SAFETY: left over from timer_new, not freed by libslirp.
        drop(unsafe { Box::from_raw(timer) });
    }
}

/// Milliseconds until the next timer fires.
fn next_timer_ms(opaque: *mut c_void) -> Option<u32> {
    // SAFETY: called between libslirp calls, with no other reference to the State live.
    let st = unsafe { &*opaque.cast::<State>() };
    let now = st.now_ms();
    st.timers
        .iter()
        // SAFETY: timers in the list are live.
        .filter_map(|&t| unsafe { (*t).expires_ms })
        .map(|at| (at - now).clamp(0, MAX_POLL_MS as i64) as u32)
        .min()
}

/// Run the callbacks of timers that are due.
fn fire_timers(opaque: *mut c_void) {
    loop {
        let due = {
            // SAFETY: as in `next_timer_ms`.
            let st = unsafe { &*opaque.cast::<State>() };
            let now = st.now_ms();
            // SAFETY: timers in the list are live.
            st.timers.iter().copied().find(|&t| unsafe { (*t).expires_ms }.is_some_and(|at| at <= now))
        };
        let Some(timer) = due else { return };
        // SAFETY: a live timer; its callback may modify or free timers through `opaque`.
        unsafe {
            (*timer).expires_ms = None;
            ((*timer).cb)((*timer).cb_opaque);
        }
    }
}

/// Empty the wake-up pipe.
fn drain(fd: RawFd) {
    let mut buf = [0u8; 64];
    // SAFETY: reads into a live local buffer from a non-blocking pipe.
    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_layout_matches_libslirp_h() {
        // Offsets from libslirp.h's SlirpConfig on a 64-bit Unix.
        assert_eq!(std::mem::offset_of!(Config, vnetwork), 12);
        assert_eq!(std::mem::offset_of!(Config, vprefix_addr6), 28);
        assert_eq!(std::mem::offset_of!(Config, vhost6), 48);
        assert_eq!(std::mem::offset_of!(Config, vhostname), 64);
        assert_eq!(std::mem::offset_of!(Config, vdhcp_start), 96);
        assert_eq!(std::mem::offset_of!(Config, vdnssearch), 120);
        assert_eq!(std::mem::offset_of!(Config, if_mtu), 136);
        assert_eq!(std::mem::size_of::<Callbacks>(), 13 * 8);
    }

    #[test]
    fn a_missing_library_is_a_clear_error() {
        let err = Api::load(std::path::Path::new("/nonexistent/libslirp.0.dylib")).err().unwrap();
        assert!(err.to_string().contains("can't load /nonexistent/libslirp.0.dylib"), "{err}");
    }
}
