//! One bounded JSON exchange per connection over a dedicated Unix socket.

use std::{
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, anyhow, ensure};
use serde::Serialize;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    runtime::{Builder, Runtime},
    sync::Semaphore,
    time::timeout,
};

const MAX_FRAME: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(10);
const FAILURE_REPLY: &[u8] = b"{\"ok\":false}\n";

/// Serves requests using the kernel-reported UID as the caller identity.
pub(crate) fn serve<F>(socket: &Path, handler: F) -> Result<()>
where
    F: Fn(u32, Option<i32>, Value) -> Result<Value> + Send + Sync + 'static,
{
    runtime()?.block_on(async { serve_listener(bind(socket)?, handler).await })
}

/// Authenticates the peer before sending the request.
pub(crate) fn request(socket: &Path, server_uid: u32, input: &Value) -> Result<Value> {
    request_inner(socket, server_uid, input, None)
}

/// Send a permit that retains the archive operation lock through the writer's commit.
pub(super) fn request_with_lease(
    socket: &Path,
    server_uid: u32,
    input: &Value,
    lease: &File,
) -> Result<Value> {
    request_inner(socket, server_uid, input, Some(lease))
}

fn request_inner(
    socket: &Path,
    server_uid: u32,
    input: &Value,
    lease: Option<&File>,
) -> Result<Value> {
    let exchange = || {
        runtime()?.block_on(async {
            timeout(
                EXCHANGE_TIMEOUT,
                exchange_request(socket, server_uid, input, lease),
            )
            .await
            .map_err(|_| anyhow!("consolidation exchange timed out"))?
        })
    };
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::scope(|scope| {
            std::thread::Builder::new()
                .spawn_scoped(scope, exchange)
                .map_err(|_| anyhow!("could not start consolidation transport"))?
                .join()
                .map_err(|_| anyhow!("consolidation exchange failed"))?
        });
    }
    exchange()
}

fn runtime() -> Result<Runtime> {
    Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| anyhow!("could not initialize consolidation transport"))
}

fn bind(path: &Path) -> Result<UnixListener> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("consolidation socket requires a preprovisioned directory"))?;
    let directory = fs::symlink_metadata(parent)
        .map_err(|_| anyhow!("could not inspect consolidation socket directory"))?;
    ensure!(
        directory.is_dir()
            && (directory.uid() == 0 || directory.uid() == rustix::process::geteuid().as_raw())
            && directory.permissions().mode() & 0o022 == 0,
        "consolidation socket directory must be owned by the service user or root and protected against group and other writes"
    );

    // Binding fails if any entry already occupies the path.
    let listener =
        UnixListener::bind(path).map_err(|_| anyhow!("could not bind consolidation socket"))?;
    let initial_mode = fs::symlink_metadata(path)
        .map_err(|_| anyhow!("could not inspect consolidation socket"))?
        .permissions()
        .mode();
    // Reject a listener that could already have queued connections from other users.
    ensure!(
        initial_mode & 0o002 == 0,
        "unsafe consolidation socket umask"
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))
        .map_err(|_| anyhow!("could not set consolidation socket permissions"))?;
    Ok(listener)
}

async fn serve_listener<F>(listener: UnixListener, handler: F) -> Result<()>
where
    F: Fn(u32, Option<i32>, Value) -> Result<Value> + Send + Sync + 'static,
{
    serve_listener_inner(listener, false, move |uid, pid, input, _| {
        handler(uid, pid, input)
    })
    .await
}

/// Serve the protected notes RPC. A received lease stays owned by the handler
/// even if this socket closes or the request times out while the writer executes.
pub(crate) async fn serve_leased_listener<F>(listener: UnixListener, handler: F) -> Result<()>
where
    F: Fn(u32, Value, File) -> Result<Value> + Send + Sync + 'static,
{
    serve_listener_inner(listener, true, move |uid, _, input, lease| {
        handler(
            uid,
            input,
            lease.ok_or_else(|| anyhow!("missing archive lease"))?,
        )
    })
    .await
}

async fn serve_listener_inner<F>(listener: UnixListener, leased: bool, handler: F) -> Result<()>
where
    F: Fn(u32, Option<i32>, Value, Option<File>) -> Result<Value> + Send + Sync + 'static,
{
    let capacity = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let handler = Arc::new(handler);
    loop {
        let permit = capacity
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow!("consolidation listener closed"))?;
        let (mut stream, _) = listener
            .accept()
            .await
            .map_err(|_| anyhow!("could not accept consolidation connection"))?;
        let permit = Arc::new(permit);
        let handler = handler.clone();
        tokio::spawn(async move {
            let _ = timeout(EXCHANGE_TIMEOUT, async {
                let response = async {
                    let peer = stream.peer_cred()?;
                    let uid = peer.uid();
                    let pid = peer.pid();
                    let lease = if leased {
                        Some(receive_lease(&stream).await?)
                    } else {
                        None
                    };
                    let input = read_frame(&mut stream).await?;
                    // Keep the slot occupied if the exchange times out while the handler runs.
                    let handler_permit = permit.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        let _permit = handler_permit;
                        handler(uid, pid, input, lease)
                    })
                    .await??;
                    encode_frame(&Success {
                        ok: true,
                        result: &result,
                    })
                }
                .await;
                let _ = stream
                    .write_all(response.as_deref().unwrap_or(FAILURE_REPLY))
                    .await;
            })
            .await;
        });
    }
}

/// Authenticate the server before writing and unwrap one successful transport
/// result. A conflicting outer error invalidates a structured archive reply.
async fn exchange_request(
    socket: &Path,
    server_uid: u32,
    input: &Value,
    lease: Option<&File>,
) -> Result<Value> {
    let exchange = async {
        let mut stream = UnixStream::connect(socket).await?;
        ensure!(stream.peer_cred()?.uid() == server_uid);
        let frame = encode_frame(input)?;
        if let Some(lease) = lease {
            send_lease(&stream, lease).await?;
        }
        stream.write_all(&frame).await?;
        let reply = read_frame(&mut stream).await?;
        ensure!(reply.get("ok").and_then(Value::as_bool) == Some(true));
        if input["request"]["op"] == "read_v1" {
            ensure!(reply.get("error").is_none(), "ambiguous archive reply");
        }
        let Value::Object(mut object) = reply else {
            return Err(anyhow!("invalid reply"));
        };
        object
            .remove("result")
            .ok_or_else(|| anyhow!("missing result"))
    };
    exchange
        .await
        .map_err(|_| anyhow!("consolidation exchange failed"))
}

/// Transfer the same open-file description, retaining its flock after the sender closes.
#[cfg(target_os = "linux")]
async fn send_lease(stream: &UnixStream, lease: &File) -> Result<()> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
    use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd};
    use tokio::io::Interest;

    let written = stream
        .async_io(Interest::WRITABLE, || {
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut ancillary = SendAncillaryBuffer::new(&mut space);
            let fds = [lease.as_fd()];
            if !ancillary.push(SendAncillaryMessage::ScmRights(&fds)) {
                return Err(io::Error::other("could not attach archive lease"));
            }
            sendmsg(
                stream,
                &[IoSlice::new(b"L")],
                &mut ancillary,
                SendFlags::NOSIGNAL,
            )
            .map_err(io::Error::from)
        })
        .await?;
    ensure!(written == 1, "could not transfer archive lease");
    Ok(())
}

#[cfg(target_os = "linux")]
async fn receive_lease(stream: &UnixStream) -> Result<File> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, recvmsg};
    use std::{io::IoSliceMut, mem::MaybeUninit};
    use tokio::io::Interest;

    let fd = stream
        .async_io(Interest::READABLE, || {
            let mut byte = [0];
            let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut ancillary = RecvAncillaryBuffer::new(&mut space);
            let received = recvmsg(
                stream,
                &mut [IoSliceMut::new(&mut byte)],
                &mut ancillary,
                RecvFlags::CMSG_CLOEXEC,
            )?;
            let invalid = || io::Error::other("invalid archive lease");
            if received.bytes != 1 || byte != *b"L" || received.flags.contains(ReturnFlags::CTRUNC)
            {
                return Err(invalid());
            }
            let mut messages = ancillary.drain();
            let Some(RecvAncillaryMessage::ScmRights(mut fds)) = messages.next() else {
                return Err(invalid());
            };
            let fd = fds.next().ok_or_else(invalid)?;
            if fds.next().is_some() || messages.next().is_some() {
                return Err(invalid());
            }
            Ok(fd)
        })
        .await?;
    Ok(File::from(fd))
}

#[cfg(not(target_os = "linux"))]
async fn send_lease(_: &UnixStream, _: &File) -> Result<()> {
    Err(anyhow!("the consolidation notes writer requires Linux"))
}

#[cfg(not(target_os = "linux"))]
async fn receive_lease(_: &UnixStream) -> Result<File> {
    Err(anyhow!("the consolidation notes writer requires Linux"))
}

/// Reject ambiguous requests and replies before a duplicate can replace the
/// operation, selected session, or authorization fields in a JSON object.
async fn read_frame(stream: &mut UnixStream) -> Result<Value> {
    let mut reader = BufReader::new(stream);
    let mut frame = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        ensure!(!chunk.is_empty(), "incomplete JSON frame");
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let count = newline.unwrap_or(chunk.len());
        ensure!(count <= MAX_FRAME - frame.len(), "oversized JSON frame");
        frame.extend_from_slice(&chunk[..count]);
        if newline.is_some() {
            let mut parser = serde_json::Deserializer::from_slice(&frame);
            let value = super::policy::strict_json(&mut parser)?;
            parser.end()?;
            return Ok(value);
        }
        reader.consume(count);
    }
}

#[derive(Serialize)]
struct Success<'a> {
    ok: bool,
    result: &'a Value,
}

fn encode_frame(value: &impl Serialize) -> Result<Vec<u8>> {
    struct Frame(Vec<u8>);

    impl Write for Frame {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.len() > MAX_FRAME - self.0.len() {
                return Err(io::Error::other("oversized JSON frame"));
            }
            self.0.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut frame = Frame(Vec::new());
    serde_json::to_writer(&mut frame, value)?;
    frame.0.push(b'\n');
    Ok(frame.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncReadExt;

    #[test]
    fn authenticates_peers_and_serves_alongside_an_idle_connection() -> Result<()> {
        runtime()?.block_on(async {
            let dir = tempfile::Builder::new()
                .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
                .tempdir()?;
            let socket = dir.path().join("s");
            let listener = bind(&socket)?;
            assert_eq!(fs::metadata(&socket)?.permissions().mode() & 0o777, 0o660);
            assert!(bind(&socket).is_err());
            let server = tokio::spawn(serve_listener(listener, |uid, _, input| {
                ensure!(input != json!("fail"), "private handler detail");
                Ok(json!({ "uid": uid, "input": input }))
            }));

            let _idle = UnixStream::connect(&socket).await?;
            let uid = rustix::process::geteuid().as_raw();
            let input = json!({ "uid": uid ^ 1 });
            let client_socket = socket.clone();
            let client_input = input.clone();
            let result = tokio::task::spawn_blocking(move || {
                assert!(request(&client_socket, uid ^ 1, &client_input).is_err());
                request(&client_socket, uid, &client_input)
            })
            .await??;
            assert_eq!(result, json!({ "uid": uid, "input": input }));

            let mut failing = UnixStream::connect(&socket).await?;
            failing.write_all(b"\"fail\"\n").await?;
            let mut reply = Vec::new();
            timeout(EXCHANGE_TIMEOUT, failing.read_to_end(&mut reply)).await??;
            assert_eq!(reply, FAILURE_REPLY);
            server.abort();
            Ok(())
        })
    }

    /// An in-flight writer retains the flock even after the archive closes its copy.
    #[cfg(target_os = "linux")]
    #[test]
    fn leased_writer_keeps_archive_lock_after_sender_closes() -> Result<()> {
        runtime()?.block_on(async {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("archive.lock");
            let archive = File::create(&path)?;
            fs2::FileExt::try_lock_exclusive(&archive)?;
            let (sender, receiver) = UnixStream::pair()?;
            send_lease(&sender, &archive).await?;
            drop(sender);
            drop(archive);
            let waiting_archive = File::open(&path)?;
            assert!(fs2::FileExt::try_lock_exclusive(&waiting_archive).is_err());
            let writer = receive_lease(&receiver).await?;
            assert!(fs2::FileExt::try_lock_exclusive(&waiting_archive).is_err());
            drop(writer);
            fs2::FileExt::try_lock_exclusive(&waiting_archive)?;
            Ok(())
        })
    }

    /// An ambiguous operation cannot fall through to a legacy maintenance path.
    #[test]
    fn refuses_ambiguous_frames_before_dispatch() -> Result<()> {
        runtime()?.block_on(async {
            for frame in [
                r#"{"request":{"op":"read_v1","op":"read"}}"#,
                r#"{"request":{"args":{"session":"a","\u0073ession":"b"}}}"#,
                r#"{"ok":false,"ok":true}"#,
                r#"{} {}"#,
            ] {
                let (mut writer, mut reader) = UnixStream::pair()?;
                writer.write_all(format!("{frame}\n").as_bytes()).await?;
                assert!(read_frame(&mut reader).await.is_err());
            }
            Ok(())
        })
    }

    #[test]
    fn bounds_both_frame_directions_and_requires_a_newline() -> Result<()> {
        runtime()?.block_on(async {
            let (mut writer, mut reader) = UnixStream::pair()?;
            writer.write_all(b"{}").await?;
            writer.shutdown().await?;
            assert!(read_frame(&mut reader).await.is_err());

            let value = json!("x".repeat(MAX_FRAME - 2));
            let exact = encode_frame(&value)?;
            assert_eq!(exact.len(), MAX_FRAME + 1);
            assert!(encode_frame(&json!("x".repeat(MAX_FRAME - 1))).is_err());

            let (mut writer, mut reader) = UnixStream::pair()?;
            let (sent, received) = tokio::join!(writer.write_all(&exact), read_frame(&mut reader));
            sent?;
            assert_eq!(received?, value);

            let (mut writer, mut reader) = UnixStream::pair()?;
            let oversized = vec![b'x'; MAX_FRAME + 1];
            let (sent, received) =
                tokio::join!(writer.write_all(&oversized), read_frame(&mut reader));
            sent?;
            assert!(received.is_err());
            Ok(())
        })
    }
}
