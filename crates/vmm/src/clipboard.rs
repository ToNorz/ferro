//! Clipboard sharing with the guest through the SPICE agent protocol, the one
//! `spice-vdagent` speaks (and Apple's Virtualization framework, for its clipboard).
//!
//! The guest's agent talks over the virtio-console port `com.redhat.spice.0`
//! (`devices::virtio::console`). The VMM plays the SPICE client's part: it says it can share
//! the clipboard on demand, and from then on whichever side copies "grabs" the clipboard,
//! naming the types it has; the other side asks for a type when it wants the data. Only
//! text is shared.
//!
//! - When the guest grabs with text, the VMM asks for it straight away and keeps it for
//!   [`Clipboard::take_guest_text`], which the host's side polls to put it on the Mac's
//!   pasteboard.
//! - [`Clipboard::set_host_text`] offers the Mac's text to the guest, which asks for it when
//!   a program there pastes.
//!
//! The wire format: the port carries chunks (a port number and a size, then at most 2048
//! bytes), and the chunks of a port carry messages (protocol, type, an opaque value and a
//! size, then that many bytes). Everything is little-endian.
//!
//! A [`Clipboard`] outlives each boot, like [`crate::display::Screen`]: build it once and
//! put it in every [`crate::VmSpec`].

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::Result;
use crate::devices::virtio::console::PortBackend;
use crate::snapshot::{self, StateReader, StateWriter};

/// The port name `spice-vdagent` opens.
pub const PORT_NAME: &str = "com.redhat.spice.0";

/// `VDIChunkHeader`: port, then size.
const CHUNK_HEADER: usize = 8;
/// The most bytes in one chunk, after its header.
const MAX_CHUNK: usize = 2048;
/// Chunks for the client (us). Chunks for the SPICE server itself are ignored.
const CLIENT_PORT: u32 = 1;
/// `VDAgentMessage`: protocol, type, opaque, size.
const MESSAGE_HEADER: usize = 20;
const PROTOCOL: u32 = 1;
/// Messages larger than this are skipped, and host text larger than this isn't offered.
pub const MAX_TEXT: usize = 32 << 20;

/// Message types.
mod msg {
    pub const CLIPBOARD: u32 = 4;
    pub const ANNOUNCE_CAPABILITIES: u32 = 6;
    pub const CLIPBOARD_GRAB: u32 = 7;
    pub const CLIPBOARD_REQUEST: u32 = 8;
    pub const CLIPBOARD_RELEASE: u32 = 9;
}

/// Capability bits.
mod cap {
    pub const CLIPBOARD_BY_DEMAND: u32 = 5;
    pub const GUEST_LINEEND_CRLF: u32 = 9;
}

/// Clipboard data types.
const TYPE_NONE: u32 = 0;
const TYPE_UTF8_TEXT: u32 = 1;

/// The protocol state, and the clipboards' contents.
#[derive(Default)]
struct Agent {
    /// Bytes from the guest not yet making up a whole chunk.
    chunks: Vec<u8>,
    /// Bytes of the client port's chunks not yet making up a whole message.
    messages: Vec<u8>,
    /// Bytes of an oversized message still to skip.
    skip: usize,
    /// Bytes for the guest, already in chunks.
    outbox: VecDeque<u8>,
    /// Whether the guest has the port open.
    open: bool,
    /// The guest agent's capabilities, once it has announced them.
    guest_caps: Option<Vec<u32>>,
    /// What the host offers.
    host_text: Option<String>,
    /// The last text the guest copied, and whether the host has taken it.
    guest_text: Option<String>,
    guest_text_new: bool,
}

impl Agent {
    fn guest_has(&self, bit: u32) -> bool {
        self.guest_caps
            .as_ref()
            .is_some_and(|caps| caps.get(bit as usize / 32).is_some_and(|w| w >> (bit % 32) & 1 == 1))
    }

    /// Queue a message for the guest, split into chunks.
    fn send(&mut self, kind: u32, data: &[u8]) {
        let mut message = Vec::with_capacity(MESSAGE_HEADER + data.len());
        message.extend_from_slice(&PROTOCOL.to_le_bytes());
        message.extend_from_slice(&kind.to_le_bytes());
        message.extend_from_slice(&0u64.to_le_bytes());
        message.extend_from_slice(&(data.len() as u32).to_le_bytes());
        message.extend_from_slice(data);
        for chunk in message.chunks(MAX_CHUNK) {
            self.outbox.extend(CLIENT_PORT.to_le_bytes());
            self.outbox.extend((chunk.len() as u32).to_le_bytes());
            self.outbox.extend(chunk);
        }
    }

    fn announce(&mut self, request: bool) {
        let mut data = (request as u32).to_le_bytes().to_vec();
        data.extend_from_slice(&(1u32 << cap::CLIPBOARD_BY_DEMAND).to_le_bytes());
        self.send(msg::ANNOUNCE_CAPABILITIES, &data);
    }

    /// Tell the guest the host has text, if it's listening.
    fn grab(&mut self) {
        if self.host_text.is_some() && self.guest_caps.is_some() {
            self.send(msg::CLIPBOARD_GRAB, &TYPE_UTF8_TEXT.to_le_bytes());
        }
    }

    /// Bytes from the guest.
    fn received(&mut self, data: &[u8]) {
        self.chunks.extend_from_slice(data);
        let mut at = 0;
        while self.chunks.len() - at >= CHUNK_HEADER {
            let port = u32::from_le_bytes(self.chunks[at..at + 4].try_into().unwrap());
            let size = u32::from_le_bytes(self.chunks[at + 4..at + 8].try_into().unwrap()) as usize;
            if size > MAX_CHUNK {
                log::warn!("SPICE agent: a {size}-byte chunk, more than the protocol allows; starting over");
                self.reset_stream();
                return;
            }
            if self.chunks.len() - at < CHUNK_HEADER + size {
                break;
            }
            let body = at + CHUNK_HEADER..at + CHUNK_HEADER + size;
            if port == CLIENT_PORT {
                let body = self.chunks[body].to_vec();
                self.message_bytes(&body);
            }
            at += CHUNK_HEADER + size;
        }
        self.chunks.drain(..at);
    }

    fn message_bytes(&mut self, mut data: &[u8]) {
        let skipped = self.skip.min(data.len());
        self.skip -= skipped;
        data = &data[skipped..];
        self.messages.extend_from_slice(data);
        loop {
            if self.messages.len() < MESSAGE_HEADER {
                return;
            }
            let kind = u32::from_le_bytes(self.messages[4..8].try_into().unwrap());
            let size = u32::from_le_bytes(self.messages[16..20].try_into().unwrap()) as usize;
            if size > MAX_TEXT + 64 {
                log::warn!("SPICE agent: skipping a {size}-byte message of type {kind}");
                let have = self.messages.len() - MESSAGE_HEADER;
                self.skip = size.saturating_sub(have);
                self.messages.clear();
                return;
            }
            if self.messages.len() < MESSAGE_HEADER + size {
                return;
            }
            let body: Vec<u8> = self.messages.drain(..MESSAGE_HEADER + size).skip(MESSAGE_HEADER).collect();
            self.message(kind, &body);
        }
    }

    fn message(&mut self, kind: u32, body: &[u8]) {
        let words: Vec<u32> = body.as_chunks::<4>().0.iter().map(|&w| u32::from_le_bytes(w)).collect();
        match kind {
            msg::ANNOUNCE_CAPABILITIES if !words.is_empty() => {
                self.guest_caps = Some(words[1..].to_vec());
                if words[0] != 0 {
                    self.announce(false);
                }
                self.grab();
            }
            msg::CLIPBOARD_GRAB => {
                // The guest copied something: fetch the text now, if it has some.
                if words.contains(&TYPE_UTF8_TEXT) {
                    self.send(msg::CLIPBOARD_REQUEST, &TYPE_UTF8_TEXT.to_le_bytes());
                }
            }
            msg::CLIPBOARD if body.len() >= 4 => {
                if words[0] == TYPE_UTF8_TEXT {
                    let mut text = String::from_utf8_lossy(&body[4..]).into_owned();
                    if text.ends_with('\0') {
                        text.pop();
                    }
                    if self.guest_has(cap::GUEST_LINEEND_CRLF) {
                        text = text.replace("\r\n", "\n");
                    }
                    self.guest_text = Some(text);
                    self.guest_text_new = true;
                }
            }
            msg::CLIPBOARD_REQUEST if !words.is_empty() => {
                let text = self.host_text.clone().filter(|_| words[0] == TYPE_UTF8_TEXT);
                let mut reply = Vec::new();
                match text {
                    Some(text) => {
                        let text =
                            if self.guest_has(cap::GUEST_LINEEND_CRLF) { text.replace('\n', "\r\n") } else { text };
                        reply.extend_from_slice(&TYPE_UTF8_TEXT.to_le_bytes());
                        reply.extend_from_slice(text.as_bytes());
                    }
                    None => reply.extend_from_slice(&TYPE_NONE.to_le_bytes()),
                }
                self.send(msg::CLIPBOARD, &reply);
            }
            msg::CLIPBOARD_RELEASE => {}
            _ => log::debug!("SPICE agent: message type {kind} ({} bytes) ignored", body.len()),
        }
    }

    /// Forget a half-read stream and what the guest agent said: it's gone or confused.
    fn reset_stream(&mut self) {
        self.chunks.clear();
        self.messages.clear();
        self.skip = 0;
        self.outbox.clear();
        self.guest_caps = None;
    }
}

/// The clipboard shared with a guest. See the module documentation.
#[derive(Default)]
pub struct Clipboard {
    agent: Mutex<Agent>,
    wake: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl Clipboard {
    /// A clipboard with nothing on it yet.
    pub fn new() -> Arc<Clipboard> {
        Arc::new(Clipboard::default())
    }

    fn agent(&self) -> MutexGuard<'_, Agent> {
        self.agent.lock().expect("clipboard lock poisoned")
    }

    fn wake(&self) {
        if let Some(wake) = &*self.wake.lock().expect("clipboard lock poisoned") {
            wake();
        }
    }

    /// The host copied `text`: offer it to the guest. Text the guest itself just copied
    /// (coming back from the host's pasteboard) and text over [`MAX_TEXT`] are ignored.
    pub fn set_host_text(&self, text: String) {
        {
            let mut a = self.agent();
            if text.len() > MAX_TEXT || a.guest_text.as_ref() == Some(&text) || a.host_text.as_ref() == Some(&text) {
                return;
            }
            a.host_text = Some(text);
            a.grab();
        }
        self.wake();
    }

    /// Text the guest copied since the last call, if any.
    pub fn take_guest_text(&self) -> Option<String> {
        let mut a = self.agent();
        if !std::mem::take(&mut a.guest_text_new) {
            return None;
        }
        // From now on the guest owns the clipboard; the host's old text is stale.
        a.host_text = None;
        a.guest_text.clone()
    }
}

impl PortBackend for Clipboard {
    fn name(&self) -> &str {
        PORT_NAME
    }

    fn attach(&self, wake: Box<dyn Fn() + Send + Sync>) {
        *self.wake.lock().expect("clipboard lock poisoned") = Some(wake);
        let mut a = self.agent();
        a.reset_stream();
        a.open = false;
    }

    fn opened(&self, open: bool) {
        let mut a = self.agent();
        a.reset_stream();
        a.open = open;
        if open {
            // Ask the agent for its capabilities, in case it announced them before.
            a.announce(true);
        }
    }

    fn received(&self, data: &[u8]) {
        self.agent().received(data);
    }

    fn pending(&self) -> bool {
        let a = self.agent();
        a.open && !a.outbox.is_empty()
    }

    fn take(&self, max: usize) -> Vec<u8> {
        let mut a = self.agent();
        let n = max.min(a.outbox.len());
        a.outbox.drain(..n).collect()
    }

    fn save(&self, w: &mut StateWriter) {
        let a = self.agent();
        w.bool(a.open);
        w.bytes(&a.chunks);
        w.bytes(&a.messages);
        w.u64(a.skip as u64);
        w.bytes(&a.outbox.iter().copied().collect::<Vec<_>>());
        w.bool(a.guest_caps.is_some());
        let caps = a.guest_caps.clone().unwrap_or_default();
        w.u64(caps.len() as u64);
        caps.iter().for_each(|&c| w.u32(c));
    }

    fn restore(&self, r: &mut StateReader) -> Result<()> {
        let mut a = self.agent();
        a.open = r.bool()?;
        a.chunks = r.bytes()?.to_vec();
        a.messages = r.bytes()?.to_vec();
        a.skip = r.u64()? as usize;
        a.outbox = r.bytes()?.iter().copied().collect();
        let announced = r.bool()?;
        let caps = (0..r.count(4)?).map(|_| r.u32()).collect::<Result<Vec<_>>>()?;
        a.guest_caps = announced.then_some(caps);
        if a.chunks.len() > CHUNK_HEADER + MAX_CHUNK || a.messages.len() > MESSAGE_HEADER + MAX_TEXT + 64 {
            return Err(snapshot::bad("the saved clipboard state is implausibly large"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
