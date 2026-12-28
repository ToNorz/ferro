//! Shared and bridged Ethernet for all three engines. Only socket_vmnet needs
//! privileged access to vmnet.framework. A bundle can choose a bridge interface,
//! never a command to run or an arbitrary socket to connect to.

mod helper;
pub use helper::Helper;

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use ferro_vmm::net::{FrameSink, NetBackend, NetRx};
use objc2_virtualization::VZBridgedNetworkInterface;

use crate::config::{Engine, NetworkMode, VmConfig};

/// macOS supplies the bridgeable interfaces and their user-facing names.
pub fn interfaces() -> Vec<(String, String)> {
    unsafe {
        VZBridgedNetworkInterface::networkInterfaces()
            .iter()
            .map(|i| {
                let id = i.identifier().to_string();
                let label = i.localizedDisplayName().map_or_else(|| id.clone(), |name| format!("{name} ({id})"));
                (id, label)
            })
            .collect()
    }
}

/// Preserve the saved interface across mode changes. On a Mac with one
/// bridgeable interface, select it the first time the user chooses Bridged.
pub fn select(cfg: &mut VmConfig, mode: NetworkMode) {
    cfg.network = mode;
    if matches!(mode, NetworkMode::Shared | NetworkMode::Bridged) && cfg.mac_address.is_none() {
        cfg.mac_address = Some(crate::machine::random_mac());
    }
    if mode == NetworkMode::Bridged
        && cfg.bridge_interface.is_none()
        && let [(id, _)] = interfaces().as_slice()
    {
        cfg.bridge_interface = Some(id.clone());
    }
}

/// Only these backends use the Mac's DHCP server. Other modes may have a stale
/// lease with the same MAC from an earlier boot.
pub fn uses_host_dhcp(cfg: &VmConfig) -> bool {
    cfg.network == NetworkMode::Shared || (cfg.network == NetworkMode::Nat && cfg.engine() == Engine::Apple)
}

fn valid_interface(id: &str) -> bool {
    !id.is_empty() && id.len() < libc::IFNAMSIZ && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[derive(Debug)]
pub struct Endpoint {
    pub path: PathBuf,
    pub helper: Option<Helper>,
}

impl Endpoint {
    pub fn for_vm(cfg: &VmConfig) -> Result<Self> {
        // A fixed default MAC (as used behind private NAT) would collide with
        // other guests on the same Ethernet segment.
        let mac = cfg.mac_address.as_deref().and_then(ferro_vmm::net::parse_mac);
        ensure!(
            mac.is_some_and(|m| m != [0; 6] && m[0] & 1 == 0),
            "Shared and bridged networking need a valid unicast MAC address. Check mac_address in config.json."
        );
        let available = if cfg.network == NetworkMode::Bridged { interfaces() } else { vec![] };
        Self::resolve(cfg, &available)
    }

    pub fn resolve(cfg: &VmConfig, available: &[(String, String)]) -> Result<Self> {
        let helper = match cfg.network {
            NetworkMode::Shared => Helper::Shared,
            NetworkMode::Bridged => {
                let id = cfg.bridge_interface.as_deref().context("Choose a bridge interface under Network.")?;
                ensure!(
                    valid_interface(id) && available.iter().any(|(name, _)| name == id),
                    "Bridge interface {id:?} is unavailable. Choose another interface under Network."
                );
                Helper::Bridged(id.into())
            }
            _ => bail!("This network mode doesn't use socket_vmnet."),
        };
        // Use an already configured external daemon, but never manage it.
        let socket = match &helper {
            Helper::Shared => "socket_vmnet".into(),
            Helper::Bridged(id) => format!("socket_vmnet.bridged.{id}"),
        };
        let dir = std::env::var_os("FERRO_VMNET_DIR").map(PathBuf::from).unwrap_or_else(|| "/var/run".into());
        ensure!(dir.is_absolute(), "FERRO_VMNET_DIR must be an absolute directory.");
        let external = Self { path: dir.join(socket), helper: None };
        if Helper::bundled() && (helper.socket().exists() || !external.present()) {
            Ok(Self { path: helper.socket(), helper: Some(helper) })
        } else {
            Ok(external)
        }
    }

    pub fn present(&self) -> bool {
        self.path.metadata().is_ok_and(|m| m.file_type().is_socket())
    }

    pub fn connect(&self) -> Result<UnixStream> {
        UnixStream::connect(&self.path).with_context(|| {
            format!("Can't connect to {}. Check the helper under Network or choose NAT", self.path.display())
        })
    }
}

// socket_vmnet speaks QEMU's stream protocol: a big-endian u32 length followed
// by one Ethernet frame. Both guest adapters use the default MTU of 1500.
const MAX_FRAME: usize = 1518;

fn read_frame(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if !(14..=MAX_FRAME).contains(&len) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid socket_vmnet frame size"));
    }
    let mut frame = vec![0; len];
    stream.read_exact(&mut frame)?;
    Ok(frame)
}

fn write_frame(stream: &mut impl Write, frame: &[u8]) -> io::Result<()> {
    if (14..=MAX_FRAME).contains(&frame.len()) {
        stream.write_all(&(frame.len() as u32).to_be_bytes())?;
        stream.write_all(frame)?;
    }
    Ok(())
}

/// One reader and one writer per link. Shutdown interrupts blocked stream I/O on
/// both clones, including when the VM resets or fails during construction.
struct Link(UnixStream);

impl Link {
    fn start(
        stream: UnixStream,
        mut deliver: impl FnMut(Vec<u8>) -> io::Result<()> + Send + 'static,
        transmit: impl FnOnce(&mut UnixStream) -> io::Result<()> + Send + 'static,
    ) -> io::Result<Self> {
        let link = Self(stream);
        let mut reader = link.0.try_clone()?;
        let mut writer = link.0.try_clone()?;
        thread::Builder::new().name("vmnet-rx".into()).spawn(move || {
            loop {
                if let Err(e) = read_frame(&mut reader).and_then(&mut deliver) {
                    eprintln!("socket_vmnet disconnected: {e}");
                    break;
                }
            }
            let _ = reader.shutdown(Shutdown::Both);
        })?;
        thread::Builder::new().name("vmnet-tx".into()).spawn(move || {
            if let Err(e) = transmit(&mut writer) {
                eprintln!("socket_vmnet transmit stopped: {e}");
            }
            let _ = writer.shutdown(Shutdown::Both);
        })?;
        Ok(link)
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// Virtualization.framework requires a connected datagram socket, one frame
/// per datagram. Keep this guard alive as long as the virtual machine.
pub struct AppleRelay {
    _link: Link,
    socket: UnixDatagram,
}

impl AppleRelay {
    pub fn new(stream: UnixStream) -> io::Result<(UnixDatagram, Self)> {
        let (guest, socket) = UnixDatagram::pair()?;
        for sock in [&guest, &socket] {
            for (option, bytes) in [(libc::SO_SNDBUF, 32_768i32), (libc::SO_RCVBUF, 131_072i32)] {
                // SAFETY: sock is open and bytes is a live int of the supplied size.
                let result = unsafe {
                    libc::setsockopt(
                        sock.as_raw_fd(),
                        libc::SOL_SOCKET,
                        option,
                        (&raw const bytes).cast(),
                        size_of::<i32>() as _,
                    )
                };
                if result != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        let to_guest = socket.try_clone()?;
        let from_guest = socket.try_clone()?;
        let link = Link::start(
            stream,
            move |frame| match to_guest.send(&frame) {
                // A full receive queue should lose one packet, not the link.
                Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => Ok(()),
                result => result.map(|_| ()),
            },
            move |writer| {
                let mut frame = [0; MAX_FRAME + 1];
                loop {
                    let n = from_guest.recv(&mut frame)?;
                    if n == 0 {
                        return Ok(());
                    }
                    write_frame(writer, &frame[..n])?;
                }
            },
        )?;
        Ok((guest, Self { _link: link, socket }))
    }
}

impl Drop for AppleRelay {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

/// Ferro VMM calls send on a vCPU thread. Never block it on socket I/O, or
/// let a guest grow the outgoing queue without bound.
struct Sink {
    _link: Link,
    tx: mpsc::SyncSender<Vec<u8>>,
}

impl FrameSink for Sink {
    fn send(&mut self, frame: &[u8]) {
        if (14..=MAX_FRAME).contains(&frame.len()) {
            let _ = self.tx.try_send(frame.to_vec());
        }
    }
}

impl Sink {
    fn new(stream: UnixStream, deliver: impl Fn(Vec<u8>) + Send + 'static) -> io::Result<Self> {
        let (tx, frames) = mpsc::sync_channel::<Vec<u8>>(256);
        let link = Link::start(
            stream,
            move |frame| {
                deliver(frame);
                Ok(())
            },
            move |writer| {
                for frame in frames {
                    write_frame(writer, &frame)?;
                }
                Ok(())
            },
        )?;
        Ok(Self { _link: link, tx })
    }
}

impl NetBackend for Endpoint {
    fn start(self: Box<Self>, rx: Arc<NetRx>) -> ferro_vmm::Result<Box<dyn FrameSink>> {
        let stream = self.connect().map_err(|e| ferro_vmm::Error::Network(format!("{e:#}")))?;
        let sink = Sink::new(stream, move |frame| rx.deliver(frame))
            .map_err(|source| ferro_vmm::Error::Os { context: "starting socket_vmnet threads", source })?;
        Ok(Box::new(sink))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(2);

    #[test]
    fn bridge_selection_must_match_an_available_interface() {
        let available = [("en0".into(), "Wi-Fi".into())];
        let mut cfg = VmConfig { network: NetworkMode::Bridged, ..Default::default() };
        assert!(Endpoint::resolve(&cfg, &available).is_err());
        for id in ["en1", "", "../en0", "en0,foo", "en0;exit"] {
            cfg.bridge_interface = Some(id.into());
            assert!(Endpoint::resolve(&cfg, &available).is_err());
        }
        cfg.bridge_interface = Some("en0".into());
        let bridge = Endpoint::resolve(&cfg, &available).unwrap();
        if let Some(ref helper) = bridge.helper {
            assert_eq!(*helper, Helper::Bridged("en0".into()));
            assert_eq!(bridge.path, helper.socket());
        } else {
            assert!(bridge.path.ends_with("socket_vmnet.bridged.en0"));
        }
        cfg.network = NetworkMode::Shared;
        let shared = Endpoint::resolve(&cfg, &[]).unwrap();
        assert_ne!(shared.path, bridge.path);
        if let Some(helper) = shared.helper {
            assert_eq!(helper, Helper::Shared);
            assert_eq!(shared.path, helper.socket());
        } else {
            assert!(shared.path.ends_with("socket_vmnet"));
        }
    }

    #[test]
    fn switching_modes_preserves_mac_and_interface() {
        let mut cfg = VmConfig { bridge_interface: Some("en9".into()), ..Default::default() };
        select(&mut cfg, NetworkMode::Shared);
        let mac = cfg.mac_address.clone().unwrap();
        assert!(Endpoint::for_vm(&cfg).is_ok());
        for mode in [NetworkMode::None, NetworkMode::Nat, NetworkMode::Bridged] {
            select(&mut cfg, mode);
            assert_eq!(cfg.bridge_interface.as_deref(), Some("en9"));
            assert_eq!(cfg.mac_address.as_ref(), Some(&mac));
        }
    }

    #[test]
    fn shared_networks_never_use_a_fallback_mac() {
        let mut cfg = VmConfig { network: NetworkMode::Shared, ..Default::default() };
        assert!(Endpoint::for_vm(&cfg).is_err());
        for bad in ["invalid", "ff:ff:ff:ff:ff:ff", "00:00:00:00:00:00", "01:00:00:00:00:00"] {
            cfg.mac_address = Some(bad.into());
            assert!(Endpoint::for_vm(&cfg).is_err());
        }
    }

    #[test]
    fn host_leases_are_only_relevant_to_apple_nat_and_shared() {
        for engine_choice in [Engine::Apple, Engine::Ferro, Engine::Qemu] {
            for network in [NetworkMode::None, NetworkMode::Nat, NetworkMode::Shared, NetworkMode::Bridged] {
                let cfg = VmConfig { engine_choice, network, ..Default::default() };
                assert_eq!(
                    uses_host_dhcp(&cfg),
                    matches!((engine_choice, network), (_, NetworkMode::Shared) | (Engine::Apple, NetworkMode::Nat))
                );
            }
        }
    }

    #[test]
    fn frame_lengths_are_bounded_before_allocation() {
        for len in [0u32, 13, u32::MAX] {
            let error = read_frame(&mut &len.to_be_bytes()[..]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        }
        let mut wire = vec![];
        write_frame(&mut wire, &[0; MAX_FRAME + 1]).unwrap();
        assert!(wire.is_empty());
        write_frame(&mut wire, &[7; 300]).unwrap();
        assert_eq!(&wire[..4], &[0, 0, 1, 44]);
        assert_eq!(read_frame(&mut &wire[..303]).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn apple_datagrams_preserve_stream_frame_boundaries() {
        let (mut helper, stream) = UnixStream::pair().unwrap();
        helper.set_read_timeout(Some(TIMEOUT)).unwrap();
        let (guest, relay) = AppleRelay::new(stream).unwrap();
        guest.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut wire = vec![];
        for frame in [&[1; 60][..], &[2; MAX_FRAME][..]] {
            write_frame(&mut wire, frame).unwrap();
        }
        helper.write_all(&wire[..2]).unwrap();
        helper.write_all(&wire[2..]).unwrap();
        let mut buf = [0; MAX_FRAME];
        for frame in [&[1; 60][..], &[2; MAX_FRAME][..]] {
            let n = guest.recv(&mut buf).unwrap();
            assert_eq!(&buf[..n], frame);
            guest.send(frame).unwrap();
            assert_eq!(read_frame(&mut helper).unwrap(), frame);
        }
        drop(relay);
        assert_eq!(helper.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn vmm_forwards_both_ways_and_closes_on_reset() {
        let (mut helper, stream) = UnixStream::pair().unwrap();
        helper.set_read_timeout(Some(TIMEOUT)).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut sink = Sink::new(stream, move |frame| tx.send(frame).unwrap()).unwrap();
        sink.send(&[9; 64]);
        assert_eq!(read_frame(&mut helper).unwrap(), [9; 64]);
        write_frame(&mut helper, &[8; 96]).unwrap();
        assert_eq!(rx.recv_timeout(TIMEOUT).unwrap(), [8; 96]);
        drop(sink);
        assert_eq!(helper.read(&mut [0; 1]).unwrap(), 0);
        assert_eq!(rx.recv_timeout(TIMEOUT), Err(mpsc::RecvTimeoutError::Disconnected));
    }
}
