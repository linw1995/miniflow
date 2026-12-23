//! Framed Unix-socket transport and same-user peer verification for Node Actors.

use super::{ActorError, CodecSnafu, ProtocolSnafu, TransportSnafu};
use crate::StreamCancellation;
use serde::{Serialize, de::DeserializeOwned};
use snafu::{ResultExt, ensure};
use std::{
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

const IO_TICK: Duration = Duration::from_millis(50);

fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

pub fn configure_socket(stream: &UnixStream) -> Result<(), ActorError> {
    stream.set_nonblocking(false).context(TransportSnafu)?;
    stream
        .set_read_timeout(Some(IO_TICK))
        .context(TransportSnafu)?;
    stream
        .set_write_timeout(Some(IO_TICK))
        .context(TransportSnafu)?;
    Ok(())
}

/// Verifies that the remote peer on a Unix socket belongs to the same effective UID.
pub fn verify_peer_uid(stream: &UnixStream) -> Result<(), ActorError> {
    use std::os::fd::AsRawFd;
    let expected_uid = unsafe { libc::geteuid() };
    let fd = stream.as_raw_fd();

    #[cfg(target_os = "macos")]
    let peer_uid = {
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;
        let rc = unsafe { libc::getpeereid(fd, &mut uid, &mut gid) };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context(TransportSnafu);
        }
        uid
    };

    #[cfg(target_os = "linux")]
    let peer_uid = {
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut cred).cast::<libc::c_void>(),
                &raw mut len,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error()).context(TransportSnafu);
        }
        cred.uid
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let peer_uid = {
        let _ = fd;
        expected_uid
    };

    ensure!(
        peer_uid == expected_uid,
        ProtocolSnafu {
            reason: format!("actor peer UID {peer_uid} does not match expected UID {expected_uid}"),
        }
    );
    Ok(())
}

pub fn encode_frame(frame: &impl Serialize, limit: usize) -> Result<Vec<u8>, ActorError> {
    struct BoundedFrame(Vec<u8>, usize);
    impl Write for BoundedFrame {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            if input.len() >= self.1.saturating_sub(self.0.len()) {
                return Err(io::Error::other("actor frame exceeds limit"));
            }
            self.0.extend_from_slice(input);
            Ok(input.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = BoundedFrame(Vec::new(), limit);
    serde_json::to_writer(&mut bytes, frame).context(CodecSnafu)?;
    bytes.0.push(b'\n');
    Ok(bytes.0)
}

pub fn write_frame(
    stream: &mut UnixStream,
    frame: &impl Serialize,
    limit: usize,
    cancel: Option<&StreamCancellation>,
) -> Result<(), ActorError> {
    let bytes = encode_frame(frame, limit)?;
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        if let Some(cancel) = cancel
            && let Some(error) = cancel.failure()
        {
            return Err(error.into());
        }
        match stream.write(rest) {
            Ok(0) => {
                return Err(io::Error::from(io::ErrorKind::WriteZero)).context(TransportSnafu);
            }
            Ok(n) => rest = &rest[n..],
            Err(error) if transient(&error) => continue,
            Err(error) => return Err(error).context(TransportSnafu),
        }
    }
    Ok(())
}

pub fn read_frame<T: DeserializeOwned>(
    reader: &mut BufReader<UnixStream>,
    limit: usize,
    cancel: Option<&StreamCancellation>,
) -> Result<Option<T>, ActorError> {
    let mut bytes = Vec::new();
    loop {
        if let Some(cancel) = cancel
            && let Some(error) = cancel.failure()
        {
            return Err(error.into());
        }
        let input = match reader.fill_buf() {
            Ok(input) => input,
            Err(error) if transient(&error) => continue,
            Err(error) => return Err(error).context(TransportSnafu),
        };
        if input.is_empty() {
            ensure!(
                bytes.is_empty(),
                ProtocolSnafu {
                    reason: "incomplete actor RPC frame".to_owned(),
                }
            );
            return Ok(None);
        }
        let newline = input.iter().position(|byte| *byte == b'\n');
        let len = newline.unwrap_or(input.len());
        ensure!(
            bytes.len() + len < limit,
            ProtocolSnafu {
                reason: "actor RPC frame exceeds limit".to_owned(),
            }
        );
        bytes.extend_from_slice(&input[..len]);
        reader.consume(len + usize::from(newline.is_some()));
        if newline.is_some() {
            let value = crate::decode_unique_json(&bytes).context(CodecSnafu)?;
            return Ok(Some(value));
        }
    }
}
