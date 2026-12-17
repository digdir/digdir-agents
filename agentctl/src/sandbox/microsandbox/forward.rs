//! Guest TCP dialing transport for the Microsandbox Backend.

use sandbox_microsandbox::{GuestTcpDialer, GuestTcpStream};

use crate::Error;

/// Dials TCP connections from inside one agent sandbox.
///
/// The dialer multiplexes streams over a single sandbox connection, so opening
/// many concurrent connections through one dialer is cheap. It stops working
/// when the sandbox runtime restarts; create a replacement when a connect fails.
pub struct GuestDialer(pub(super) GuestTcpDialer);

/// One open TCP stream dialed from inside an agent sandbox.
pub struct GuestConnection(GuestTcpStream);

impl GuestDialer {
    /// Opens one TCP connection dialed from inside the guest.
    ///
    /// # Errors
    ///
    /// Returns an error when the stream cannot be opened or the guest dial is
    /// rejected.
    pub async fn connect(&self, host: &str, port: u16) -> Result<GuestConnection, Error> {
        Ok(GuestConnection(self.0.connect(host, port).await?))
    }
}

impl GuestConnection {
    /// Pipes bytes between a host socket and the guest connection until either
    /// side closes.
    ///
    /// # Errors
    ///
    /// Returns an error when either side of the relay fails.
    pub async fn relay(self, stream: tokio::net::TcpStream) -> Result<(), Error> {
        self.0.relay(stream).await.map_err(Error::from)
    }

    /// Pipes bytes between a host reader/writer pair, such as this process's
    /// standard input and output, and the guest connection until both sides
    /// close.
    ///
    /// # Errors
    ///
    /// Returns an error when either side of the relay fails.
    pub async fn relay_io<R, W>(self, reader: R, writer: W) -> Result<(), Error>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        self.0.relay_io(reader, writer).await.map_err(Error::from)
    }
}
