//! Packet framing over any byte stream.
//!
//! KDE Connect channels are newline-delimited JSON in both directions. A
//! write half serialises packets; a read half buffers bytes and yields whole
//! packets, discarding anything that fails to parse so a single malformed line
//! does not tear the channel down.

use anyhow::{Context, Result};
use braid_proto::{LineDecoder, Packet};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// How many bytes are read from the socket at a time.
const READ_CHUNK: usize = 16 * 1024;

/// Serialises packets onto an [`AsyncWrite`].
#[derive(Debug)]
pub struct PacketWriter<W> {
    inner: W,
}

impl<W: AsyncWrite + Unpin> PacketWriter<W> {
    /// Wrap a write half.
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    /// Write one packet and flush it.
    ///
    /// Flushing matters: a peer waiting for a pairing answer has nothing else to
    /// read, so a packet left in a buffer looks like a hang.
    pub async fn send(&mut self, packet: &Packet) -> Result<()> {
        let bytes = packet.to_bytes().context("encoding a packet")?;
        self.inner.write_all(&bytes).await.context("writing a packet")?;
        self.inner.flush().await.context("flushing a packet")?;
        Ok(())
    }

    /// Flush any buffered bytes.
    pub async fn flush(&mut self) -> Result<()> {
        self.inner.flush().await.context("flushing")
    }

    /// Access the underlying stream, used to shut it down.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// Unwrap the underlying stream.
    pub fn into_inner(self) -> W {
        self.inner
    }
}

/// Yields whole packets from an [`AsyncRead`].
#[derive(Debug)]
pub struct PacketReader<R> {
    inner: R,
    decoder: LineDecoder,
    /// Complete lines decoded but not yet turned into packets.
    decoded: Vec<Vec<u8>>,
    /// How far into `decoded` we have already looked.
    cursor: usize,
    buffer: Vec<u8>,
    exhausted: bool,
}

impl<R: AsyncRead + Unpin> PacketReader<R> {
    /// Wrap a read half.
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            decoder: LineDecoder::new(),
            decoded: Vec::new(),
            cursor: 0,
            buffer: vec![0; READ_CHUNK],
            exhausted: false,
        }
    }

    /// The next packet, or `None` once the peer closes the channel.
    pub async fn recv(&mut self) -> Result<Option<Packet>> {
        loop {
            // A single read can complete several lines, so consume them one at
            // a time and remember where we stopped.
            while self.cursor < self.decoded.len() {
                let line = std::mem::take(&mut self.decoded[self.cursor]);
                self.cursor += 1;
                if line.is_empty() {
                    continue;
                }
                match Packet::parse(&line) {
                    Ok(packet) => return Ok(Some(packet)),
                    Err(error) => {
                        // A peer that sends one bad line may still send good
                        // ones, so log and keep reading rather than closing.
                        tracing::debug!(%error, "discarding an unparsable packet line");
                    }
                }
            }

            // Everything decoded so far has been consumed.
            self.decoded.clear();
            self.cursor = 0;

            if self.exhausted {
                return Ok(None);
            }

            let read = match self.inner.read(&mut self.buffer).await {
                Ok(read) => read,
                // Peers rarely send TLS `close_notify`; rustls reports the EOF
                // as an error, but for our purposes the channel simply ended.
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    tracing::trace!(%error, "the peer closed the channel");
                    self.exhausted = true;
                    continue;
                }
                Err(error) => return Err(error).context("reading from the channel"),
            };
            if read == 0 {
                self.exhausted = true;
                continue;
            }

            self.decoder
                .push(&self.buffer[..read], &mut self.decoded)
                .context("framing a packet line")?;
        }
    }

    /// The number of bytes buffered without a terminating newline.
    pub fn buffered(&self) -> usize {
        self.decoder.buffered()
    }

    /// Unwrap the underlying stream.
    pub fn into_inner(self) -> R {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use braid_proto::Packet;

    #[tokio::test]
    async fn packets_round_trip() {
        let (client, server) = tokio::io::duplex(4096);
        let mut writer = PacketWriter::new(client);

        let mut ping = Packet::new("kdeconnect.ping");
        ping.id = 7;
        writer.send(&ping).await.unwrap();
        writer.send(&Packet::new("kdeconnect.battery.request")).await.unwrap();

        let mut reader = PacketReader::new(server);
        let first = reader.recv().await.unwrap().unwrap();
        assert_eq!(first.packet_type, "kdeconnect.ping");
        assert_eq!(first.id, 7);

        let second = reader.recv().await.unwrap().unwrap();
        assert_eq!(second.packet_type, "kdeconnect.battery.request");

        drop(writer);
        assert!(reader.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn reassembles_packets_split_across_reads() {
        let (mut client, server) = tokio::io::duplex(64);

        let line = br#"{"id":1,"type":"kdeconnect.ping","body":{}}"#;
        tokio::spawn(async move {
            for chunk in line.chunks(7) {
                client.write_all(chunk).await.unwrap();
                client.flush().await.unwrap();
                tokio::task::yield_now().await;
            }
            client.write_all(b"\n").await.unwrap();
            client.flush().await.unwrap();
        });

        let mut reader = PacketReader::new(server);
        let packet = reader.recv().await.unwrap().unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.ping");
    }

    #[tokio::test]
    async fn skips_malformed_lines_and_keeps_going() {
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(b"this is not json\n{\"id\":3,\"type\":\"kdeconnect.ping\",\"body\":{}}\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        drop(client);

        let mut reader = PacketReader::new(server);
        let packet = reader.recv().await.unwrap().unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.ping");
        assert_eq!(packet.id, 3);
    }

    #[tokio::test]
    async fn an_empty_line_is_ignored() {
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(b"\n\n{\"id\":4,\"type\":\"kdeconnect.ping\",\"body\":{}}\n\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        drop(client);

        let mut reader = PacketReader::new(server);
        assert_eq!(reader.recv().await.unwrap().unwrap().id, 4);
        assert!(reader.recv().await.unwrap().is_none());
    }
}
