use super::*;

/// What a guest agent sends: `body` as a message of type `kind`, in chunks.
fn guest(kind: u32, body: &[u8]) -> Vec<u8> {
    let mut message = Vec::new();
    for v in [PROTOCOL, kind, 0, 0] {
        message.extend_from_slice(&v.to_le_bytes());
    }
    message.extend_from_slice(&(body.len() as u32).to_le_bytes());
    message.extend_from_slice(body);
    let mut out = Vec::new();
    for chunk in message.chunks(MAX_CHUNK) {
        out.extend_from_slice(&CLIENT_PORT.to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

fn words(ws: &[u32]) -> Vec<u8> {
    ws.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// Everything the clipboard has for the guest, as (type, body) messages.
fn sent(c: &Clipboard) -> Vec<(u32, Vec<u8>)> {
    let bytes = c.take(usize::MAX);
    let mut stream = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let port = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        assert_eq!(port, CLIENT_PORT);
        assert!(size <= MAX_CHUNK);
        stream.extend_from_slice(&bytes[at + 8..at + 8 + size]);
        at += 8 + size;
    }
    let mut messages = Vec::new();
    while !stream.is_empty() {
        let kind = u32::from_le_bytes(stream[4..8].try_into().unwrap());
        let size = u32::from_le_bytes(stream[16..20].try_into().unwrap()) as usize;
        messages.push((kind, stream[20..20 + size].to_vec()));
        stream.drain(..20 + size);
    }
    messages
}

/// A clipboard whose guest has opened the port and announced `caps`.
fn connected(caps: u32) -> Arc<Clipboard> {
    let c = Clipboard::new();
    c.attach(Box::new(|| {}));
    c.opened(true);
    assert_eq!(sent(&c), vec![(msg::ANNOUNCE_CAPABILITIES, words(&[1, 1 << cap::CLIPBOARD_BY_DEMAND]))]);
    c.received(&guest(msg::ANNOUNCE_CAPABILITIES, &words(&[1, caps])));
    assert_eq!(sent(&c), vec![(msg::ANNOUNCE_CAPABILITIES, words(&[0, 1 << cap::CLIPBOARD_BY_DEMAND]))]);
    c
}

#[test]
fn fetches_what_the_guest_copies() {
    let c = connected(1 << cap::CLIPBOARD_BY_DEMAND);
    c.received(&guest(msg::CLIPBOARD_GRAB, &words(&[TYPE_UTF8_TEXT])));
    assert_eq!(sent(&c), vec![(msg::CLIPBOARD_REQUEST, words(&[TYPE_UTF8_TEXT]))]);
    assert_eq!(c.take_guest_text(), None, "not arrived yet");
    let mut body = words(&[TYPE_UTF8_TEXT]);
    body.extend_from_slice("héllo\nworld".as_bytes());
    c.received(&guest(msg::CLIPBOARD, &body));
    assert_eq!(c.take_guest_text().as_deref(), Some("héllo\nworld"));
    assert_eq!(c.take_guest_text(), None, "taken once");

    // An image only: nothing to ask for.
    c.received(&guest(msg::CLIPBOARD_GRAB, &words(&[2])));
    assert!(sent(&c).is_empty());
}

#[test]
fn offers_what_the_host_copies() {
    let c = Clipboard::new();
    c.attach(Box::new(|| {}));
    c.set_host_text("before the agent".into());
    c.opened(true);
    sent(&c);
    c.received(&guest(msg::ANNOUNCE_CAPABILITIES, &words(&[1, 0])));
    assert_eq!(
        sent(&c),
        vec![
            (msg::ANNOUNCE_CAPABILITIES, words(&[0, 1 << cap::CLIPBOARD_BY_DEMAND])),
            (msg::CLIPBOARD_GRAB, words(&[TYPE_UTF8_TEXT])),
        ],
        "offered as soon as the agent is there"
    );

    c.set_host_text("from the Mac".into());
    assert_eq!(sent(&c), vec![(msg::CLIPBOARD_GRAB, words(&[TYPE_UTF8_TEXT]))]);
    c.set_host_text("from the Mac".into());
    assert!(sent(&c).is_empty(), "the same text again isn't offered again");
    c.received(&guest(msg::CLIPBOARD_REQUEST, &words(&[TYPE_UTF8_TEXT])));
    let mut reply = words(&[TYPE_UTF8_TEXT]);
    reply.extend_from_slice(b"from the Mac");
    assert_eq!(sent(&c), vec![(msg::CLIPBOARD, reply)]);
    c.received(&guest(msg::CLIPBOARD_REQUEST, &words(&[2])));
    assert_eq!(sent(&c), vec![(msg::CLIPBOARD, words(&[TYPE_NONE]))], "no image to give");
}

#[test]
fn does_not_echo_the_guests_text_back() {
    let c = connected(0);
    let mut body = words(&[TYPE_UTF8_TEXT]);
    body.extend_from_slice(b"copied in the guest\0");
    c.received(&guest(msg::CLIPBOARD, &body));
    assert_eq!(c.take_guest_text().as_deref(), Some("copied in the guest"), "the C string's NUL is dropped");
    // The host's side puts it on the pasteboard, sees the pasteboard change, and offers it.
    c.set_host_text("copied in the guest".into());
    assert!(sent(&c).is_empty());
}

#[test]
fn converts_line_ends_for_crlf_guests() {
    let c = connected(1 << cap::GUEST_LINEEND_CRLF);
    let mut body = words(&[TYPE_UTF8_TEXT]);
    body.extend_from_slice(b"a\r\nb");
    c.received(&guest(msg::CLIPBOARD, &body));
    assert_eq!(c.take_guest_text().as_deref(), Some("a\nb"));
    c.set_host_text("c\nd".into());
    sent(&c);
    c.received(&guest(msg::CLIPBOARD_REQUEST, &words(&[TYPE_UTF8_TEXT])));
    let mut reply = words(&[TYPE_UTF8_TEXT]);
    reply.extend_from_slice(b"c\r\nd");
    assert_eq!(sent(&c), vec![(msg::CLIPBOARD, reply)]);
}

#[test]
fn reassembles_split_chunks_and_messages() {
    let c = connected(0);
    let text = "x".repeat(10_000);
    let mut body = words(&[TYPE_UTF8_TEXT]);
    body.extend_from_slice(text.as_bytes());
    let bytes = guest(msg::CLIPBOARD, &body);
    assert!(bytes.len() > 4 * MAX_CHUNK, "several chunks");
    for piece in bytes.chunks(777) {
        c.received(piece);
    }
    assert_eq!(c.take_guest_text(), Some(text.clone()));

    // Long host text goes out in chunks too.
    c.set_host_text(text.clone() + "!");
    sent(&c);
    c.received(&guest(msg::CLIPBOARD_REQUEST, &words(&[TYPE_UTF8_TEXT])));
    let reply = sent(&c);
    assert_eq!(reply[0].1.len(), 4 + text.len() + 1);
}

#[test]
fn starts_over_after_a_bad_chunk_and_skips_huge_messages() {
    let c = connected(0);
    let mut bad = CLIENT_PORT.to_le_bytes().to_vec();
    bad.extend_from_slice(&5000u32.to_le_bytes());
    c.received(&bad);
    // The agent is forgotten until it announces itself again.
    c.set_host_text("text".into());
    assert!(sent(&c).is_empty());
    c.received(&guest(msg::ANNOUNCE_CAPABILITIES, &words(&[0, 0])));
    assert_eq!(sent(&c), vec![(msg::CLIPBOARD_GRAB, words(&[TYPE_UTF8_TEXT]))]);

    // A message claiming to be enormous is skipped, and the next one still read.
    let mut huge = Vec::new();
    for v in [PROTOCOL, msg::CLIPBOARD, 0, 0, (MAX_TEXT + 1000) as u32] {
        huge.extend_from_slice(&v.to_le_bytes());
    }
    huge.extend_from_slice(&[0; 100]);
    let mut chunked = CLIENT_PORT.to_le_bytes().to_vec();
    chunked.extend_from_slice(&(huge.len() as u32).to_le_bytes());
    chunked.extend_from_slice(&huge);
    c.received(&chunked);
    assert_eq!(c.agent().skip, MAX_TEXT + 1000 - 100);
    c.agent().skip = 0; // as if the rest had arrived
    c.received(&guest(msg::CLIPBOARD_GRAB, &words(&[TYPE_UTF8_TEXT])));
    assert_eq!(sent(&c), vec![(msg::CLIPBOARD_REQUEST, words(&[TYPE_UTF8_TEXT]))]);
}

#[test]
fn saves_and_restores_the_agent() {
    let c = connected(1 << cap::GUEST_LINEEND_CRLF);
    let mut w = StateWriter::new();
    c.save(&mut w);
    let bytes = w.into_bytes();
    let back = Clipboard::new();
    back.attach(Box::new(|| {}));
    back.restore(&mut StateReader::new(&bytes)).unwrap();
    back.set_host_text("x\ny".into());
    assert_eq!(sent(&back), vec![(msg::CLIPBOARD_GRAB, words(&[TYPE_UTF8_TEXT]))], "knows the agent is there");
    assert!(back.agent().guest_has(cap::GUEST_LINEEND_CRLF));
}
