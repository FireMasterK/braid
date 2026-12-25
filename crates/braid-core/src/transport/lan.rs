//! The TCP listener peers dial into.

use std::net::SocketAddr;

use anyhow::{Context, Result};
use tokio::net::{TcpListener, TcpStream};

/// Accepts inbound KDE Connect connections.
#[derive(Debug)]
pub struct LanListener {
    listener: TcpListener,
    local_addr: SocketAddr,
}

impl LanListener {
    /// Bind the listener.
    ///
    /// `SO_REUSEADDR` is set so a restart does not fail on sockets left in
    /// `TIME_WAIT`, which matters because the port is fixed by the protocol.
    pub async fn bind(port: u16) -> Result<Self> {
        let listener = bind_with_reuse(port)
            .await
            .with_context(|| format!("binding the KDE Connect listener on port {port}"))?;
        let local_addr = listener.local_addr()?;
        Ok(Self { listener, local_addr })
    }

    /// The address actually bound.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The port actually bound. Zero when the kernel chose one.
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Wait for the next connection.
    pub async fn accept(&self) -> Result<TcpStream> {
        let (stream, address) = self.listener.accept().await?;
        tracing::trace!(%address, "accepted a connection");
        Ok(stream)
    }
}

async fn bind_with_reuse(port: u16) -> Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    // The protocol fixes the port, so a second instance cannot bind it. Failing
    // fast with a clear error beats silently listening on a different port.
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())?;
    socket.listen(128)?;

    let listener: std::net::TcpListener = socket.into();
    listener.set_nonblocking(true)?;
    Ok(TcpListener::from_std(listener)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn accepts_a_connection() {
        let listener = LanListener::bind(0).await.unwrap();
        let port = listener.port();
        assert_ne!(port, 0);

        let dialler = tokio::spawn(async move { TcpStream::connect(("127.0.0.1", port)).await });
        let accepted = listener.accept().await.unwrap();
        assert!(accepted.peer_addr().is_ok());
        dialler.await.unwrap().unwrap();
    }
}
