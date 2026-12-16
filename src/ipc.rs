//! Local IPC transport between the MCP bridge/CLI and the daemon.
//!
//! Unix uses a filesystem Unix domain socket; Windows uses a named pipe.
//! Messages are newline-delimited JSON (one compact JSON-RPC message per line).

use std::io;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Maximum accepted NDJSON message size.
pub const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

#[cfg(unix)]
const SOCKET_FILE: &str = "daemon.sock";

/// Where the daemon listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    #[cfg(windows)]
    NamedPipe(String),
}

impl Endpoint {
    /// Endpoint belonging to a data directory.
    pub fn for_data_dir(data_dir: &Path) -> Self {
        #[cfg(unix)]
        {
            Self::Unix(data_dir.join(SOCKET_FILE))
        }
        #[cfg(windows)]
        {
            let absolute = std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
            let hash = fnv1a(absolute.to_string_lossy().as_bytes());
            Self::NamedPipe(format!(r"\\.\pipe\mementofs-{hash:016x}"))
        }
    }

    /// Stable, human-readable form used in discovery/status output.
    pub fn describe(&self) -> String {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => format!("unix:{}", path.display()),
            #[cfg(windows)]
            Self::NamedPipe(name) => format!("pipe:{name}"),
        }
    }
}

#[cfg(windows)]
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

/// A connected IPC stream, type-erased across platforms.
pub struct IpcStream(Box<dyn AsyncStream>);

impl IpcStream {
    fn new<S: AsyncStream + 'static>(stream: S) -> Self {
        Self(Box::new(stream))
    }
}

impl AsyncRead for IpcStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut *self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

/// Listening endpoint of the daemon.
pub struct IpcListener {
    #[cfg(unix)]
    listener: tokio::net::UnixListener,
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(windows)]
    name: String,
    #[cfg(windows)]
    pending: tokio::net::windows::named_pipe::NamedPipeServer,
}

impl IpcListener {
    /// Bind the endpoint. On Unix a stale socket file is removed after
    /// confirming that nothing is listening on it.
    pub async fn bind(endpoint: &Endpoint) -> io::Result<Self> {
        match endpoint {
            #[cfg(unix)]
            Endpoint::Unix(path) => {
                if path.exists() {
                    match tokio::net::UnixStream::connect(path).await {
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::AddrInUse,
                                "another mementofs daemon is already listening",
                            ));
                        }
                        Err(_) => {
                            std::fs::remove_file(path)?;
                        }
                    }
                }
                let listener = tokio::net::UnixListener::bind(path)?;
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                }
                Ok(Self {
                    listener,
                    path: path.clone(),
                })
            }
            #[cfg(windows)]
            Endpoint::NamedPipe(name) => {
                use tokio::net::windows::named_pipe::ServerOptions;
                let pending = ServerOptions::new()
                    .first_pipe_instance(true)
                    .create(name)?;
                Ok(Self {
                    name: name.clone(),
                    pending,
                })
            }
        }
    }

    /// Accept one client. On Unix the peer's uid must match the socket owner.
    pub async fn accept(&mut self) -> io::Result<IpcStream> {
        match self {
            #[cfg(unix)]
            Self { listener, path } => {
                use std::os::unix::fs::MetadataExt;

                let (stream, _) = listener.accept().await?;
                let peer = stream.peer_cred()?;
                let owner = std::fs::metadata(path)?.uid();
                if peer.uid() != owner {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "IPC peer uid does not match the data directory owner",
                    ));
                }
                Ok(IpcStream::new(stream))
            }
            #[cfg(windows)]
            Self { name, pending } => {
                use tokio::net::windows::named_pipe::ServerOptions;

                pending.connect().await?;
                let next = ServerOptions::new().create(name)?;
                let connected = std::mem::replace(pending, next);
                Ok(IpcStream::new(connected))
            }
        }
    }
}

/// Connect to the daemon.
pub async fn connect(endpoint: &Endpoint) -> io::Result<IpcStream> {
    match endpoint {
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let stream = tokio::net::UnixStream::connect(path).await?;
            Ok(IpcStream::new(stream))
        }
        #[cfg(windows)]
        Endpoint::NamedPipe(name) => {
            use tokio::net::windows::named_pipe::ClientOptions;

            const ERROR_PIPE_BUSY: i32 = 231;
            loop {
                match ClientOptions::new().open(name) {
                    Ok(client) => return Ok(IpcStream::new(client)),
                    Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
}

/// Read one NDJSON message. Returns `None` at end of stream.
pub async fn read_message<R>(reader: &mut R) -> io::Result<Option<String>>
where
    R: AsyncBufRead + Unpin,
{
    let mut buffer = Vec::new();
    let read = reader.read_until(b'\n', &mut buffer).await?;
    if read == 0 {
        return Ok(None);
    }
    if buffer.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC message exceeds the size limit",
        ));
    }
    while matches!(buffer.last(), Some(b'\n') | Some(b'\r')) {
        buffer.pop();
    }
    String::from_utf8(buffer)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "IPC message is not valid utf-8"))
}

/// Write one NDJSON message and flush it.
pub async fn write_message<W>(writer: &mut W, message: &str) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    if message.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC message exceeds the size limit",
        ));
    }
    writer.write_all(message.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{BufReader, duplex};

    #[tokio::test]
    async fn ndjson_round_trip_trims_line_endings() {
        let (client, server) = duplex(1024);
        let mut client = client;
        let mut server = BufReader::new(server);

        write_message(&mut client, r#"{"jsonrpc":"2.0","id":1}"#)
            .await
            .unwrap();
        let line = read_message(&mut server).await.unwrap().unwrap();
        assert_eq!(line, r#"{"jsonrpc":"2.0","id":1}"#);

        // A CRLF writer is tolerated.
        use tokio::io::AsyncWriteExt;
        client.write_all(b"{\"id\":2}\r\n").await.unwrap();
        let line = read_message(&mut server).await.unwrap().unwrap();
        assert_eq!(line, r#"{"id":2}"#);
    }

    #[tokio::test]
    async fn eof_returns_none() {
        let (client, server) = duplex(16);
        drop(client);
        let mut server = BufReader::new(server);
        assert_eq!(read_message(&mut server).await.unwrap(), None);
    }

    #[test]
    fn endpoint_description_is_stable() {
        let dir = std::path::Path::new("/tmp/mementofs-test");
        let endpoint = Endpoint::for_data_dir(dir);
        let described = endpoint.describe();
        assert!(described.starts_with("unix:") || described.starts_with("pipe:"));
    }
}
