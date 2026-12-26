//! The agent service's connection: a named pipe.
//!
//! - Only this user can open it (its access list), and not over the network.
//! - Its name is random, new at every start, and stands in a file of the agent directory that
//!   only this user can read: another user's program can't be there first under the name. The
//!   name must also be new (`first_pipe_instance`).
//! - `--mcp` checks who made the pipe before it sends anything, and doesn't let the other end
//!   act as this user.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};

use super::acl::{self, Descriptor};
use crate::error::{DbError, DbResult};

const PREFIX: &str = r"\\.\pipe\dbcubby-";
const ERROR_PIPE_BUSY: i32 = 231;

pub enum Stream {
    Server(NamedPipeServer),
    Client(NamedPipeClient),
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(s) => Pin::new(s).poll_read(cx, buf),
            Stream::Client(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Server(s) => Pin::new(s).poll_write(cx, buf),
            Stream::Client(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(s) => Pin::new(s).poll_flush(cx),
            Stream::Client(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(s) => Pin::new(s).poll_shutdown(cx),
            Stream::Client(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// The file with the pipe's name; also what is shown as the service's place.
pub fn endpoint(agent_dir: &Path) -> PathBuf {
    agent_dir.join("mcp.pipe")
}

/// One more end for a client to connect to, with the same access list as the first.
fn instance(name: &str, first: bool) -> io::Result<NamedPipeServer> {
    let d = Descriptor::pipe()?;
    let mut attributes = d.attributes();
    // SAFETY: the attributes and the descriptor they point to live through the call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
    }
}

pub struct Listener {
    name: String,
    waiting: Option<NamedPipeServer>,
}

/// Starts listening. The directory was checked by `ensure_private_dir`.
pub fn listen(agent_dir: &Path) -> DbResult<Listener> {
    let file = endpoint(agent_dir);
    let failed = |e: io::Error| DbError::internal(tr!(AGENT_CANT_LISTEN_PATH_E, path = file.display(), e));
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|e| failed(io::Error::other(e.to_string())))?;
    let name = format!("{PREFIX}{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let first = instance(&name, true).map_err(failed)?;
    let tmp = agent_dir.join("mcp.pipe.tmp");
    std::fs::write(&tmp, &name).and_then(|()| super::replace_file(&tmp, &file)).map_err(failed)?;
    Ok(Listener { name, waiting: Some(first) })
}

impl Listener {
    /// The next connection; `None` for one that failed. Who may connect is the pipe's access
    /// list's to say. The next end is made before this one is handed out, so there is always
    /// one to connect to and the name never becomes free.
    pub async fn accept(&mut self) -> Option<Stream> {
        let server = match self.waiting.take().map_or_else(|| instance(&self.name, false), Ok) {
            Ok(s) => s,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                return None;
            }
        };
        let connected = server.connect().await;
        self.waiting = instance(&self.name, false).ok();
        connected.ok().map(|()| Stream::Server(server))
    }
}

/// Removes what [`listen`] left in the directory. The pipe goes with its last handle.
pub fn remove(agent_dir: &Path) {
    let _ = std::fs::remove_file(endpoint(agent_dir));
}

/// Connects to the app; only to a pipe this user's program made, named in a directory only
/// we can write to.
pub async fn connect(agent_dir: &Path) -> Option<Stream> {
    let access = super::dir_access(agent_dir).ok()?;
    if !access.mine || !access.private {
        return None;
    }
    let name = String::from_utf8(super::read_file(&endpoint(agent_dir)).ok()?).ok()?;
    let id = name.strip_prefix(PREFIX)?;
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    for _ in 0..20 {
        // Without more, tokio lets the server identify this user but not act as them.
        match ClientOptions::new().open(&name) {
            Ok(c) => return acl::pipe_is_trusted(&c, false).then_some(Stream::Client(c)),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(_) => return None,
        }
    }
    None
}

/// An ssh-agent's pipe: Windows' own service (SYSTEM) or a program of this user (1Password
/// uses the same name).
pub async fn connect_ssh_agent(name: &Path) -> io::Result<Stream> {
    for _ in 0..40 {
        match ClientOptions::new().open(name) {
            Ok(c) if acl::pipe_is_trusted(&c, true) => return Ok(Stream::Client(c)),
            Ok(_) => return Err(io::ErrorKind::PermissionDenied.into()),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

/// Windows' Unix sockets aren't what database servers on Windows listen on.
pub async fn connect_unix(_: &Path) -> io::Result<Stream> {
    Err(io::Error::new(io::ErrorKind::Unsupported, trs!(PLATFORM_NO_UNIX_SOCKETS)))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    #[tokio::test]
    async fn several_clients_one_after_another() {
        let d = std::env::temp_dir().join(format!("win_pipe_{}", uuid::Uuid::new_v4().simple()));
        super::super::create_private_dir(&d).unwrap();
        assert!(connect(&d).await.is_none(), "nobody listens");
        let mut l = listen(&d).unwrap();
        for i in 0..3u8 {
            let (server, client) = tokio::join!(l.accept(), connect(&d));
            let (mut server, mut client) = (server.unwrap(), client.unwrap());
            client.write_all(&[i, 7]).await.unwrap();
            let mut got = [0u8; 2];
            server.read_exact(&mut got).await.unwrap();
            assert_eq!(got, [i, 7]);
        }
        drop(l);
        assert!(connect(&d).await.is_none(), "a name left behind leads nowhere");
        remove(&d);
        assert!(!endpoint(&d).exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
