use std::{path::PathBuf, rc::Rc, time::Duration};

use futures_util::{FutureExt as _, StreamExt as _, stream::FuturesUnordered};
use sandbox::LocalFuture;

use crate::Error;

use super::{Connector, Server, client::Connection};

pub(super) const MAX_CONCURRENT_CONNECTIONS: usize = 128;
const CONNECTION_DRAIN_TIMEOUT: Duration = Duration::from_mins(1);
type ConnectionFuture = futures_util::future::LocalBoxFuture<'static, ()>;

async fn drain_connections(connections: &mut FuturesUnordered<ConnectionFuture>, timeout: Duration) {
    if tokio::time::timeout(timeout, async { while connections.next().await.is_some() {} })
        .await
        .is_err()
    {
        tracing::warn!("cancelled Control API calls that did not finish during the shutdown drain");
    }
}

/// Connector for the fixed per-user Control API socket path.
pub(super) struct PathConnector {
    path: PathBuf,
}

impl PathConnector {
    #[must_use]
    pub(super) const fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

/// How much a connection's socket holds each way. A stream's bytes cross it in pieces of at most this, and agentd
/// passes each piece it reads on to the sandbox as one message, so macOS's default of 8 KiB costs it four times the
/// messages of a read of 32 KiB, and halved the throughput towards a guest.
#[cfg(unix)]
const SOCKET_BUFFER: usize = 256 * 1024;

/// Gives `stream` buffers of [`SOCKET_BUFFER`], or leaves it as it is where the system refuses.
#[cfg(unix)]
fn enlarge_buffers(stream: &tokio::net::UnixStream) {
    let sized = rustix::net::sockopt::set_socket_send_buffer_size(stream, SOCKET_BUFFER)
        .and_then(|()| rustix::net::sockopt::set_socket_recv_buffer_size(stream, SOCKET_BUFFER));
    if let Err(error) = sized {
        tracing::debug!(%error, "could not enlarge a Control API connection's buffers");
    }
}

#[cfg(unix)]
impl Connector for PathConnector {
    fn connect(&self) -> LocalFuture<'_, Result<Box<dyn Connection>, Error>> {
        Box::pin(async move {
            let stream = tokio::net::UnixStream::connect(&self.path).await?;
            enlarge_buffers(&stream);
            Ok(Box::new(stream) as Box<dyn Connection>)
        })
    }
}

#[cfg(target_os = "windows")]
impl Connector for PathConnector {
    fn connect(&self) -> LocalFuture<'_, Result<Box<dyn Connection>, Error>> {
        Box::pin(async move {
            let stream = WindowsStream::new(win_uds::net::AsyncStream::connect(&self.path).await?);
            Ok(Box::new(stream) as Box<dyn Connection>)
        })
    }
}

/// A connection over a Windows Unix socket, whose shutdown ends what this side sends, as it does on Unix.
///
/// The stream it wraps only flushes when shut down. The other side would then never learn that this one has finished
/// sending, so a guest's server that answers once its client has sent everything would wait forever, and a connection
/// both sides have closed would stay open in `agentd`.
#[cfg(target_os = "windows")]
struct WindowsStream(tokio_util::compat::Compat<win_uds::net::AsyncStream>);

#[cfg(target_os = "windows")]
impl WindowsStream {
    fn new(stream: win_uds::net::AsyncStream) -> Self {
        use tokio_util::compat::FuturesAsyncReadCompatExt as _;

        Self(stream.compat())
    }
}

#[cfg(target_os = "windows")]
impl tokio::io::AsyncRead for WindowsStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

#[cfg(target_os = "windows")]
impl tokio::io::AsyncWrite for WindowsStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(context, buffer)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::ready!(std::pin::Pin::new(&mut self.0).poll_flush(context))?;
        std::task::Poll::Ready(self.0.get_ref().get_ref().shutdown(std::net::Shutdown::Write))
    }
}

#[cfg(unix)]
pub(crate) async fn serve(server: Rc<Server>, path: &std::path::Path) -> Result<(), Error> {
    use std::os::unix::fs::FileTypeExt;

    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("local API socket has no parent directory".into()))?;
    std::fs::create_dir_all(parent)?;
    crate::local::home::secure_directory(parent)?;
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => return Err(Error::Invalid("local API path exists and is not a socket".into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::Io(error)),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    crate::local::home::secure_file(path)?;
    let mut connections = FuturesUnordered::<ConnectionFuture>::new();

    loop {
        if server.is_draining() {
            break;
        }
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONCURRENT_CONNECTIONS => {
                let (stream, _) = accepted?;
                enlarge_buffers(&stream);
                let connection_server = server.clone();
                connections.push(async move {
                    if let Err(error) = connection_server.serve_connection(stream).await {
                        connection_server.report(&error);
                    }
                }.boxed_local());
            }
            Some(()) = connections.next(), if !connections.is_empty() => {}
            () = server.shutdown_requested() => break,
        }
    }
    drain_connections(&mut connections, CONNECTION_DRAIN_TIMEOUT).await;
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) async fn serve(server: Rc<Server>, path: &std::path::Path) -> Result<(), Error> {
    let parent = path
        .parent()
        .ok_or_else(|| Error::Invalid("local API socket has no parent directory".into()))?;
    std::fs::create_dir_all(parent)?;
    crate::local::home::secure_directory(parent)?;
    sweep_quarantined_socket_directories(parent);
    match std::fs::symlink_metadata(path) {
        Ok(_) => {
            // Windows leaves the AF_UNIX path behind after an abnormal exit.
            // Refuse a path with a live listener, but remove an unreachable
            // entry before binding. agentd holds the exclusive home lock while
            // calling this function, so another daemon cannot race recovery.
            if win_uds::net::AsyncStream::connect(path).await.is_ok() {
                return Err(Error::Invalid("local API path is already occupied".into()));
            }
            // afd.sys can keep a stale socket file undeletable and unbindable
            // until reboot. Renaming its directory aside still works then, so
            // quarantine it and recreate the directory before binding.
            if std::fs::remove_file(path).is_err() {
                quarantine_socket_directory(parent)?;
                std::fs::create_dir_all(parent)?;
                crate::local::home::secure_directory(parent)?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::Io(error)),
    }
    // The socket inherits the user-only ACL from the home directory secured
    // above; icacls cannot open an AF_UNIX socket reparse point (error 1920).
    let listener = win_uds::net::AsyncListener::bind(path)?;
    let _cleanup = SocketCleanup(path.to_path_buf());
    let mut connections = FuturesUnordered::<ConnectionFuture>::new();

    loop {
        if server.is_draining() {
            break;
        }
        tokio::select! {
            accepted = listener.accept(), if connections.len() < MAX_CONCURRENT_CONNECTIONS => {
                let (stream, _) = accepted?;
                let connection_server = server.clone();
                connections.push(async move {
                    if let Err(error) = connection_server.serve_connection(WindowsStream::new(stream)).await {
                        connection_server.report(&error);
                    }
                }.boxed_local());
            }
            Some(()) = connections.next(), if !connections.is_empty() => {}
            () = server.shutdown_requested() => break,
        }
    }
    drain_connections(&mut connections, CONNECTION_DRAIN_TIMEOUT).await;
    Ok(())
}

#[cfg(target_os = "windows")]
const QUARANTINE_INFIX: &str = ".stale-";
#[cfg(target_os = "windows")]
const QUARANTINE_ATTEMPTS: u32 = 1000;

/// Renames the socket directory to an unused `<name>.stale-<n>` sibling.
#[cfg(target_os = "windows")]
fn quarantine_socket_directory(directory: &std::path::Path) -> Result<(), Error> {
    let name = directory
        .file_name()
        .ok_or_else(|| Error::Invalid("local API socket directory has no name".into()))?;
    for attempt in 0..QUARANTINE_ATTEMPTS {
        let mut candidate = name.to_os_string();
        candidate.push(format!("{QUARANTINE_INFIX}{attempt}"));
        let candidate = directory.with_file_name(candidate);
        if candidate.exists() {
            continue;
        }
        match std::fs::rename(directory, &candidate) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(Error::Io(error)),
        }
    }
    Err(Error::Invalid(
        "no free quarantine name for the local API socket directory".into(),
    ))
}

/// Best-effort removal of quarantined socket directories; stale `AF_UNIX`
/// files become deletable again after a reboot.
#[cfg(target_os = "windows")]
fn sweep_quarantined_socket_directories(directory: &std::path::Path) {
    let (Some(parent), Some(name)) = (directory.parent(), directory.file_name().and_then(|name| name.to_str())) else {
        return;
    };
    let prefix = format!("{name}{QUARANTINE_INFIX}");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_str().is_some_and(|name| name.starts_with(&prefix)) {
            let _ignored = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(target_os = "windows")]
struct SocketCleanup(PathBuf);

#[cfg(target_os = "windows")]
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ignored = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_drain_is_bounded_by_its_deadline() {
        let mut connections = FuturesUnordered::new();
        connections.push(std::future::pending::<()>().boxed_local());

        tokio::time::timeout(
            Duration::from_millis(100),
            drain_connections(&mut connections, Duration::ZERO),
        )
        .await
        .expect("bounded drain");
        assert_eq!(connections.len(), 1);
        drop(connections);
    }
}
