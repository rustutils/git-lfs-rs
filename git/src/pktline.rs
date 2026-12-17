//! Git's pkt-line framing, used by the long-running filter protocol and
//! the pure SSH transfer protocol.
//!
//! Each packet is a 4-digit hex length followed by the payload. The length
//! counts its own 4 bytes, so a packet with N bytes of payload starts with
//! `format!("{:04x}", N + 4)`.
//!
//! Two lengths carry no payload: `0000` is a flush packet, which ends a
//! list or message, and `0001` is a delim packet, which the SSH protocol
//! puts between a command's arguments and its data. The filter protocol
//! has no delim packets, and [`Packet::into_data`] and
//! [`TextPacket::into_text`] reject one. The reader rejects `0002` and
//! `0003`.
//!
//! Text packets end in LF on the wire. [`Writer::write_text`] adds it and
//! [`Reader::read_text`] strips it.

use std::io::{self, Read, Write};

/// The largest payload of one packet: Git's 65520-byte packet limit minus
/// the 4 length bytes.
///
/// The reader rejects anything larger, and so does the writer.
pub const MAX_DATA: usize = 65516;

const FLUSH: u16 = 0;
const DELIM: u16 = 1;
const HEADER: usize = 4;

/// A single pkt-line packet read off the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    /// Flush packet (`0000`), which ends a message.
    Flush,
    /// Delim packet (`0001`), which separates sections of a message.
    Delim,
    /// Data packet with its payload.
    Data(Vec<u8>),
}

impl Packet {
    /// The payload, or `None` for a flush packet.
    ///
    /// For protocols without delim packets: one is an error, with
    /// [`io::ErrorKind::InvalidData`].
    pub fn into_data(self) -> io::Result<Option<Vec<u8>>> {
        match self {
            Packet::Flush => Ok(None),
            Packet::Delim => Err(unexpected_delim()),
            Packet::Data(data) => Ok(Some(data)),
        }
    }
}

/// Reads pkt-line packets from an underlying `Read`.
pub struct Reader<R: Read> {
    inner: R,
}

impl<R: Read> Reader<R> {
    /// Wrap a byte reader.
    pub fn new(inner: R) -> Self {
        Self { inner }
    }

    /// Read the next packet.
    ///
    /// Errors with [`io::ErrorKind::UnexpectedEof`] if the stream ends
    /// before or within a packet, and with [`io::ErrorKind::InvalidData`]
    /// for a malformed length, `0002` or `0003`, or a payload over
    /// [`MAX_DATA`].
    pub fn read_packet(&mut self) -> io::Result<Packet> {
        let mut header = [0u8; HEADER];
        self.inner.read_exact(&mut header)?;
        let len = parse_length(&header)?;
        match len {
            FLUSH => Ok(Packet::Flush),
            DELIM => Ok(Packet::Delim),
            2 | 3 => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("reserved pkt-line length {len:04x}"),
            )),
            _ => {
                let payload_len = (len as usize) - HEADER;
                if payload_len > MAX_DATA {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("pkt-line payload {payload_len} exceeds max {MAX_DATA}"),
                    ));
                }
                let mut buf = vec![0u8; payload_len];
                self.inner.read_exact(&mut buf)?;
                Ok(Packet::Data(buf))
            }
        }
    }

    /// Read the next packet, decoding a data packet as UTF-8 text.
    ///
    /// Strips one trailing LF, if present. Errors with
    /// [`io::ErrorKind::InvalidData`] if the payload is not UTF-8.
    pub fn read_text(&mut self) -> io::Result<TextPacket> {
        match self.read_packet()? {
            Packet::Flush => Ok(TextPacket::Flush),
            Packet::Delim => Ok(TextPacket::Delim),
            Packet::Data(mut bytes) => {
                if bytes.last() == Some(&b'\n') {
                    bytes.pop();
                }
                let s = String::from_utf8(bytes).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("non-UTF8 text packet: {e}"),
                    )
                })?;
                Ok(TextPacket::Text(s))
            }
        }
    }
}

/// A packet read by [`Reader::read_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextPacket {
    /// Flush packet (`0000`).
    Flush,
    /// Delim packet (`0001`).
    Delim,
    /// Data packet decoded as UTF-8, without its trailing LF.
    Text(String),
}

impl TextPacket {
    /// The text, or `None` for a flush packet.
    ///
    /// For protocols without delim packets: one is an error, with
    /// [`io::ErrorKind::InvalidData`].
    pub fn into_text(self) -> io::Result<Option<String>> {
        match self {
            TextPacket::Flush => Ok(None),
            TextPacket::Delim => Err(unexpected_delim()),
            TextPacket::Text(text) => Ok(Some(text)),
        }
    }
}

fn unexpected_delim() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unexpected pkt-line delim packet",
    )
}

/// Writes pkt-line packets to an underlying `Write`.
///
/// Each `write_*` call writes exactly one packet. Nothing is buffered
/// here, so callers flush after a complete message, with
/// [`Writer::flush`].
pub struct Writer<W: Write> {
    inner: W,
}

impl<W: Write> Writer<W> {
    /// Wrap a byte writer.
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    /// Borrow the underlying writer, for example to flush it.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// Flush the underlying writer. This doesn't write a flush packet.
    pub fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }

    /// Write a flush packet (`0000`).
    pub fn write_flush(&mut self) -> io::Result<()> {
        self.inner.write_all(b"0000")
    }

    /// Write a delim packet (`0001`).
    pub fn write_delim(&mut self) -> io::Result<()> {
        self.inner.write_all(b"0001")
    }

    /// Write a binary data packet.
    ///
    /// Errors with [`io::ErrorKind::InvalidInput`] if `data` is empty or
    /// longer than [`MAX_DATA`].
    pub fn write_data(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pkt-line data packet must be non-empty",
            ));
        }
        if data.len() > MAX_DATA {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("pkt-line payload {} exceeds max {MAX_DATA}", data.len()),
            ));
        }
        let len = (data.len() + HEADER) as u16;
        let header = format!("{len:04x}");
        self.inner.write_all(header.as_bytes())?;
        self.inner.write_all(data)
    }

    /// Write a text packet, appending an LF unless `text` already ends in
    /// one.
    pub fn write_text(&mut self, text: &str) -> io::Result<()> {
        if text.ends_with('\n') {
            self.write_data(text.as_bytes())
        } else {
            // The LF belongs inside the same packet.
            let mut buf = Vec::with_capacity(text.len() + 1);
            buf.extend_from_slice(text.as_bytes());
            buf.push(b'\n');
            self.write_data(&buf)
        }
    }
}

/// A [`Write`] adapter that sends what's written as packets.
///
/// Used to stream file content in a filter response. It buffers up to
/// [`MAX_DATA`] bytes per packet. [`Write::flush`] sends any buffered
/// data as a shorter packet, but doesn't write a flush packet. Call
/// [`Writer::write_flush`] for that.
pub struct Sink<'a, W: Write> {
    writer: &'a mut Writer<W>,
    buf: Vec<u8>,
}

impl<'a, W: Write> Sink<'a, W> {
    /// Send what's written through `writer`.
    pub fn new(writer: &'a mut Writer<W>) -> Self {
        Self {
            writer,
            buf: Vec::with_capacity(MAX_DATA),
        }
    }
}

impl<W: Write> Write for Sink<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let space = MAX_DATA - self.buf.len();
        let n = buf.len().min(space);
        self.buf.extend_from_slice(&buf[..n]);
        if self.buf.len() == MAX_DATA {
            self.writer.write_data(&self.buf)?;
            self.buf.clear();
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.writer.write_data(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

fn parse_length(header: &[u8; HEADER]) -> io::Result<u16> {
    let s = std::str::from_utf8(header).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "pkt-line length header is not ASCII",
        )
    })?;
    // `from_str_radix` alone would take a sign.
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("pkt-line length header {s:?} is not hex"),
        ));
    }
    Ok(u16::from_str_radix(s, 16).expect("four hex digits"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn write_flush_emits_0000() {
        let mut buf = Vec::new();
        Writer::new(&mut buf).write_flush().unwrap();
        assert_eq!(buf, b"0000");
    }

    #[test]
    fn write_delim_emits_0001() {
        let mut buf = Vec::new();
        Writer::new(&mut buf).write_delim().unwrap();
        assert_eq!(buf, b"0001");
    }

    #[test]
    fn write_data_includes_header_and_payload() {
        let mut buf = Vec::new();
        Writer::new(&mut buf).write_data(b"hi").unwrap();
        // header = 4 + 2 = 6 = "0006"
        assert_eq!(buf, b"0006hi");
    }

    #[test]
    fn write_text_appends_lf() {
        let mut buf = Vec::new();
        Writer::new(&mut buf).write_text("version 1").unwrap();
        // header = 4 + 10 = "000e"
        assert_eq!(buf, b"000eversion 1\n");
    }

    #[test]
    fn write_text_preserves_existing_lf() {
        let mut buf = Vec::new();
        Writer::new(&mut buf).write_text("version 1\n").unwrap();
        assert_eq!(buf, b"000eversion 1\n");
    }

    #[test]
    fn write_data_rejects_oversized_payload() {
        let mut buf = Vec::new();
        let big = vec![b'x'; MAX_DATA + 1];
        let err = Writer::new(&mut buf).write_data(&big).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn write_data_rejects_empty_payload() {
        // 0004 is technically a valid length header (header-only,
        // zero payload), but we reject the empty-data case at write
        // time to keep callers from accidentally emitting an
        // ambiguous packet.
        let mut buf = Vec::new();
        let err = Writer::new(&mut buf).write_data(&[]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn read_flush_packet() {
        let mut r = Reader::new(&b"0000"[..]);
        assert_eq!(r.read_packet().unwrap(), Packet::Flush);
    }

    #[test]
    fn read_delim_packet() {
        let mut r = Reader::new(&b"0001"[..]);
        assert_eq!(r.read_packet().unwrap(), Packet::Delim);
    }

    #[test]
    fn read_data_packet() {
        let mut r = Reader::new(&b"0008data"[..]);
        assert_eq!(r.read_packet().unwrap(), Packet::Data(b"data".to_vec()));
    }

    #[test]
    fn read_text_strips_trailing_lf() {
        let mut r = Reader::new(&b"000eversion 1\n"[..]);
        assert_eq!(
            r.read_text().unwrap(),
            TextPacket::Text("version 1".to_owned()),
        );
    }

    #[test]
    fn read_text_without_trailing_lf() {
        let mut r = Reader::new(&b"000dversion 1"[..]);
        assert_eq!(
            r.read_text().unwrap(),
            TextPacket::Text("version 1".to_owned()),
        );
    }

    #[test]
    fn read_text_flush_and_delim() {
        let mut r = Reader::new(&b"00000001"[..]);
        assert_eq!(r.read_text().unwrap(), TextPacket::Flush);
        assert_eq!(r.read_text().unwrap(), TextPacket::Delim);
    }

    #[test]
    fn read_rejects_reserved_length() {
        let mut r = Reader::new(&b"0002"[..]);
        let err = r.read_packet().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let mut r = Reader::new(&b"0003"[..]);
        let err = r.read_packet().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_rejects_non_hex_header() {
        let mut r = Reader::new(&b"xxxx"[..]);
        let err = r.read_packet().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_rejects_non_utf8_text() {
        // header = 0005 (1 byte payload), payload = 0xff
        let mut r = Reader::new(&b"0005\xff"[..]);
        let err = r.read_text().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_unexpected_eof_in_payload() {
        // header says 8 bytes total but only 2 payload bytes are present
        let mut r = Reader::new(&b"0008ab"[..]);
        let err = r.read_packet().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn read_unexpected_eof_in_header() {
        let mut r = Reader::new(&b"00"[..]);
        let err = r.read_packet().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn round_trip_max_data() {
        let payload = vec![b'a'; MAX_DATA];
        let mut buf = Vec::new();
        Writer::new(&mut buf).write_data(&payload).unwrap();
        let mut r = Reader::new(&buf[..]);
        assert_eq!(r.read_packet().unwrap(), Packet::Data(payload));
    }

    #[test]
    fn round_trip_sequence() {
        // A handshake: the server sends "version=1" and a flush, the
        // client "version 1" and a flush, the server "status 200" and a
        // flush.
        let mut buf = Vec::new();
        {
            let mut w = Writer::new(&mut buf);
            w.write_text("version=1").unwrap();
            w.write_flush().unwrap();
            w.write_text("version 1").unwrap();
            w.write_flush().unwrap();
            w.write_text("status 200").unwrap();
            w.write_flush().unwrap();
        }

        let mut r = Reader::new(&buf[..]);
        assert_eq!(
            r.read_text().unwrap(),
            TextPacket::Text("version=1".to_owned())
        );
        assert_eq!(r.read_text().unwrap(), TextPacket::Flush);
        assert_eq!(
            r.read_text().unwrap(),
            TextPacket::Text("version 1".to_owned())
        );
        assert_eq!(r.read_text().unwrap(), TextPacket::Flush);
        assert_eq!(
            r.read_text().unwrap(),
            TextPacket::Text("status 200".to_owned())
        );
        assert_eq!(r.read_text().unwrap(), TextPacket::Flush);
    }

    #[test]
    fn sink_chunks_at_packet_boundary() {
        let mut buf = Vec::new();
        let mut writer = Writer::new(&mut buf);
        let mut sink = Sink::new(&mut writer);
        // Write one full packet's worth and a little extra, then flush.
        let big = vec![b'x'; MAX_DATA + 100];
        sink.write_all(&big).unwrap();
        sink.flush().unwrap();
        drop(sink);
        writer.write_flush().unwrap();

        // Decode and confirm we got two data packets followed by flush.
        let mut r = Reader::new(Cursor::new(&buf));
        let p1 = r.read_packet().unwrap().into_data().unwrap().unwrap();
        let p2 = r.read_packet().unwrap().into_data().unwrap().unwrap();
        let p3 = r.read_packet().unwrap();
        assert_eq!(p1.len(), MAX_DATA);
        assert_eq!(p2.len(), 100);
        assert_eq!(p3, Packet::Flush);
    }

    #[test]
    fn a_delim_packet_is_an_error_where_none_is_expected() {
        let err = Packet::Delim.into_data().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err = TextPacket::Delim.into_text().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(Packet::Flush.into_data().unwrap(), None);
        assert_eq!(
            TextPacket::Text("a".into()).into_text().unwrap().as_deref(),
            Some("a")
        );
    }

    #[test]
    fn read_rejects_a_signed_length() {
        let err = Reader::new(Cursor::new(b"+00a123456"))
            .read_packet()
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn read_rejects_a_payload_over_the_limit() {
        // 0xffff is 65531 bytes of payload.
        let mut wire = b"ffff".to_vec();
        wire.extend(std::iter::repeat_n(b'x', 0xffff - 4));
        let err = Reader::new(Cursor::new(wire)).read_packet().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn flush_flushes_the_writer_underneath() {
        let mut writer = Writer::new(std::io::BufWriter::new(Vec::new()));
        writer.write_flush().unwrap();
        assert!(writer.get_mut().get_ref().is_empty());
        writer.flush().unwrap();
        assert_eq!(writer.get_mut().get_ref(), b"0000");
    }

    /// A write that fills a partly full packet sends it, and keeps the rest.
    #[test]
    fn sink_fills_a_partly_full_packet() {
        let mut buf = Vec::new();
        let mut writer = Writer::new(&mut buf);
        let mut sink = Sink::new(&mut writer);
        sink.write_all(&[b'x'; 100]).unwrap();
        sink.write_all(&vec![b'y'; MAX_DATA]).unwrap();
        sink.flush().unwrap();
        drop(sink);
        let mut r = Reader::new(Cursor::new(&buf));
        let p1 = r.read_packet().unwrap().into_data().unwrap().unwrap();
        let p2 = r.read_packet().unwrap().into_data().unwrap().unwrap();
        assert_eq!((p1.len(), p2.len()), (MAX_DATA, 100));
    }
}
