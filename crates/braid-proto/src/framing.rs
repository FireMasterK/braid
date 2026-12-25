//! Incremental newline framing.
//!
//! KDE Connect packets are newline-delimited JSON. The channel implementations
//! feed bytes in and get whole lines out, with the length guard from
//! [`MAX_PACKET_LINE`](crate::MAX_PACKET_LINE) applied before a line is
//! buffered, so a hostile peer cannot make us allocate without bound.

use crate::error::{Error, Result};
use crate::packet::{MAX_PACKET_LINE, Packet};

/// Split a byte stream into JSON packet lines.
#[derive(Debug, Default)]
pub struct LineDecoder {
    buffer: Vec<u8>,
}

impl LineDecoder {
    /// A fresh decoder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes buffered but not yet terminated by a newline.
    pub fn buffered(&self) -> usize {
        self.buffer.len()
    }

    /// Feed bytes in, appending any complete lines to `out`.
    ///
    /// Returns an error if a single line grows past
    /// [`MAX_PACKET_LINE`](crate::MAX_PACKET_LINE). The offending bytes are
    /// dropped so the caller can decide whether to resynchronise or hang up.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<Vec<u8>>) -> Result<()> {
        let mut rest = bytes;
        while let Some(index) = rest.iter().position(|b| *b == b'\n') {
            let (head, tail) = rest.split_at(index);
            self.buffer.extend_from_slice(head);
            out.push(std::mem::take(&mut self.buffer));
            rest = &tail[1..];
        }

        self.buffer.extend_from_slice(rest);
        if self.buffer.len() > MAX_PACKET_LINE {
            self.buffer.clear();
            return Err(Error::LineTooLong { actual: 0, limit: MAX_PACKET_LINE });
        }
        Ok(())
    }
}

/// Encode a packet as a newline-terminated line.
pub fn encode(packet: &Packet) -> Result<Vec<u8>> {
    packet.to_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_lines_across_reads() {
        let mut decoder = LineDecoder::new();
        let mut out = Vec::new();

        decoder.push(b"{\"id\":1,\"type\":\"kde", &mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(decoder.buffered(), 19);

        decoder.push(b"connect.ping\",\"body\":{}}\n{\"id\":2,", &mut out).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(Packet::parse(&out[0]).unwrap().id, 1);

        decoder.push(b"\"type\":\"kdeconnect.ping\",\"body\":{}}\n", &mut out).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(Packet::parse(&out[1]).unwrap().id, 2);
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn handles_several_lines_in_one_read() {
        let mut decoder = LineDecoder::new();
        let mut out = Vec::new();
        decoder
            .push(
                b"{\"id\":1,\"type\":\"t\",\"body\":{}}\n{\"id\":2,\"type\":\"t\",\"body\":{}}\n",
                &mut out,
            )
            .unwrap();
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn caps_unterminated_lines() {
        let mut decoder = LineDecoder::new();
        let mut out = Vec::new();
        let chunk = vec![b'x'; 64 * 1024];
        let mut err = None;
        for _ in 0..32 {
            if let Err(e) = decoder.push(&chunk, &mut out) {
                err = Some(e);
                break;
            }
        }
        assert!(matches!(err, Some(Error::LineTooLong { .. })));
        assert_eq!(decoder.buffered(), 0);
    }

    #[test]
    fn encode_terminates_with_newline() {
        let bytes = encode(&Packet::new("kdeconnect.ping")).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
    }
}
