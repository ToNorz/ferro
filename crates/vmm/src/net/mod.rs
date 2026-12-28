//! Network backends: where the guest's network card sends its frames, and where frames
//! for it come from.
//!
//! The card is virtio-net (`devices::virtio::net`). A backend is started when the VM is
//! built: it gets the [`NetRx`] that takes frames for the guest, and returns the
//! [`FrameSink`] the card sends the guest's frames to. Backends run their own thread.
//!
//! [`Slirp`] is user-mode NAT: the guest gets a private network (10.0.2.0/24, like QEMU's
//! user networking) with DHCP and DNS, and its connections are made by the VMM's process
//! with ordinary sockets, so it needs no privileges or entitlements.

use crate::Result;
pub use crate::devices::virtio::net::NetRx;

#[cfg(unix)]
mod slirp;
#[cfg(unix)]
pub use slirp::{PortForward, Protocol, Slirp};

/// Takes the Ethernet frames the guest sends.
pub trait FrameSink: Send {
    /// Send one frame. Called on a vCPU thread, so it shouldn't block for long.
    fn send(&mut self, frame: &[u8]);
}

/// A network the guest's card can be connected to.
pub trait NetBackend: Send {
    /// Start the backend. Frames for the guest go to `rx`; frames from the guest go to the
    /// returned sink. Dropping the sink stops the backend.
    fn start(self: Box<Self>, rx: std::sync::Arc<NetRx>) -> Result<Box<dyn FrameSink>>;
}

/// The guest's network card.
pub struct NetSpec {
    /// Its MAC address. Keep it the same across boots so the guest keeps its DHCP lease.
    pub mac: [u8; 6],
    /// What it's connected to.
    pub backend: Box<dyn NetBackend>,
}

impl std::fmt::Debug for NetSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NetSpec({})", format_mac(&self.mac))
    }
}

/// Parse a MAC address written as six colon-separated hex bytes, like `52:54:00:12:34:56`.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0; 6];
    let mut parts = s.split(':');
    for byte in &mut mac {
        let part = parts.next()?;
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(part, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

/// Write a MAC address as six colon-separated hex bytes.
pub fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_addresses_round_trip() {
        assert_eq!(parse_mac("52:54:00:ab:CD:0f"), Some([0x52, 0x54, 0, 0xab, 0xcd, 0x0f]));
        assert_eq!(format_mac(&[0x52, 0x54, 0, 0xab, 0xcd, 0x0f]), "52:54:00:ab:cd:0f");
        for bad in
            ["", "52:54:00:ab:cd", "52:54:00:ab:cd:0f:11", "5:54:00:ab:cd:0f", "+1:54:00:ab:cd:0f", "zz:54:00:ab:cd:0f"]
        {
            assert_eq!(parse_mac(bad), None, "{bad:?}");
        }
    }
}
