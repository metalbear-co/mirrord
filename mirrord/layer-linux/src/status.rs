//! The channel on which the supervisor reports the program's state to the wrapper.
//!
//! The channel is a `SOCK_SEQPACKET` socket pair. Each message is one record, a [`Status`] from
//! the supervisor or an [`Answer`] from the wrapper, encoded with `bincode`. The supervisor sends:
//!
//! 1. [`Status::Started`] once it has forked the program, with a pidfd of the program, so that the
//!    wrapper can forward signals to the program without racing with the reuse of its pid. The
//!    pidfd travels with the record as `SCM_RIGHTS`. The wrapper answers with
//!    [`Answer::Forwarded`] once it has forwarded the signals that it received before, so that
//!    they reach the program before it runs, see [`crate::wrapper`].
//! 2. [`Status::SessionStarted`] once the intproxy has started the program's session, so that the
//!    wrapper can tell that mirrord is ready. The wrapper answers with [`Answer::SessionReported`]
//!    once it has printed `Ready!`. Only then does the supervisor start the program, so that
//!    `Ready!` comes before the program's output, see [`crate::wrapper`].
//! 3. [`Status::Stopped`] and [`Status::Continued`] when the program stops and continues, so that
//!    the wrapper can mirror the program's state for the shell's job control.
//! 4. [`Status::Exited`] or [`Status::Signaled`] as soon as the program exits.
//! 5. [`Status::Message`] at any time, with an error or a warning for the user, because the
//!    supervisor's own stderr is `/dev/null` once the program runs. A message doesn't end the
//!    run: the program's exit status, or the end of the channel, follows.

use std::{
    io::{self, IoSlice, IoSliceMut},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
};

use nix::{
    errno::Errno,
    sys::socket::{
        self, AddressFamily, ControlMessage, ControlMessageOwned, MsgFlags, SockFlag, SockType,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{Interest, unix::AsyncFd};

#[cfg(test)]
mod tests;

/// A message from the supervisor to the wrapper, see the module docs.
#[derive(Debug, Serialize, Deserialize)]
pub enum Status {
    /// The supervisor forked the program. A pidfd of the program comes with the record, see
    /// [`SupervisorEnd::send`].
    Started {
        /// The program's pid.
        pid: libc::pid_t,
    },

    /// The intproxy started the program's session. The supervisor starts the program once the
    /// wrapper answers with [`Answer::SessionReported`].
    SessionStarted,

    /// The program was stopped by a signal.
    Stopped {
        /// The signal that stopped the program.
        signal: libc::c_int,
    },

    /// The program was continued.
    Continued,

    /// The program exited.
    Exited {
        /// The program's exit code.
        code: i32,
    },

    /// The program was killed by a signal.
    Signaled {
        /// The signal that killed the program.
        signal: libc::c_int,
    },

    /// An error or a warning for the user, of at most [`MAX_MESSAGE`] bytes.
    Message(String),
}

/// The wrapper's answer to a status that the supervisor waits on, see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    /// The wrapper forwarded the signals that it received before [`Status::Started`].
    Forwarded,

    /// The wrapper handled [`Status::SessionStarted`]: it printed `Ready!`, if `mirrord exec` asked
    /// for it with `MIRRORD_LAYER_READY`.
    SessionReported,
}

/// The longest text of a [`Status::Message`]. [`SupervisorEnd::report_to_user`] cuts longer
/// texts.
const MAX_MESSAGE: usize = 4096;

/// An error of the status channel.
#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    /// The socket failed. [`WrapperEnd::try_recv`] fails with `EAGAIN` when no record is pending.
    #[error(transparent)]
    Socket(#[from] Errno),

    /// The runtime failed to wait for the socket, see [`SupervisorEnd::wait_answer`].
    #[error(transparent)]
    Wait(#[from] io::Error),

    #[error("failed to encode a message for the status channel")]
    Encode(#[from] bincode::error::EncodeError),

    #[error("received an invalid message on the status channel")]
    Decode(#[from] bincode::error::DecodeError),

    /// The other end closed the channel, for example because its process was killed.
    #[error("the status channel was closed")]
    Closed,

    #[error("the wrapper answered {received:?} rather than {expected:?}")]
    UnexpectedAnswer {
        /// The answer that the supervisor waited for.
        expected: Answer,

        /// The answer that came instead.
        received: Answer,
    },
}

/// Creates the two ends of the channel, with `FD_CLOEXEC`.
pub fn pair() -> Result<(WrapperEnd, SupervisorEnd), Errno> {
    let (wrapper, supervisor) = socket::socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )?;

    Ok((
        WrapperEnd {
            socket: Socket(wrapper),
        },
        SupervisorEnd {
            socket: Socket(supervisor),
        },
    ))
}

/// The wrapper's end of the channel, which receives the statuses and sends the answers.
#[derive(Debug)]
pub struct WrapperEnd {
    socket: Socket,
}

impl WrapperEnd {
    /// Waits for the next status, and returns it with the descriptor that came with it. Returns
    /// [`None`] once the supervisor's end is closed.
    pub fn recv(&self) -> Result<Option<(Status, Option<OwnedFd>)>, ChannelError> {
        self.socket.recv_record(MsgFlags::empty())
    }

    /// Like [`Self::recv`], but fails with `EAGAIN` when no status is pending.
    pub fn try_recv(&self) -> Result<Option<(Status, Option<OwnedFd>)>, ChannelError> {
        self.socket.recv_record(MsgFlags::MSG_DONTWAIT)
    }

    /// Sends the answer to a status that the supervisor waits on, see the module docs.
    pub fn send_answer(&self, answer: Answer) -> Result<(), ChannelError> {
        self.socket.send_record(&answer, None)
    }
}

impl AsFd for WrapperEnd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.0.as_fd()
    }
}

/// The supervisor's end of the channel, which sends the statuses and receives the answers.
#[derive(Debug)]
pub struct SupervisorEnd {
    socket: Socket,
}

impl SupervisorEnd {
    /// Sends the status, with `fd`, which is the program's pidfd for a [`Status::Started`]. Fails
    /// with `EPIPE` when the wrapper's end is closed, without raising `SIGPIPE`.
    pub fn send(&self, status: &Status, fd: Option<BorrowedFd<'_>>) -> Result<(), ChannelError> {
        self.socket.send_record(status, fd)
    }

    /// Reports an error, or a warning, to the user through the wrapper, which prints it, because
    /// the supervisor's stderr is `/dev/null` once the program runs. Prints the message on the
    /// supervisor's stderr when the wrapper doesn't get it.
    ///
    /// A message longer than [`MAX_MESSAGE`] is cut at a character boundary, so that its record
    /// fits in the wrapper's buffer.
    pub fn report_to_user(&self, message: &str) {
        let mut text = message.to_owned();
        text.truncate(text.floor_char_boundary(MAX_MESSAGE));
        if let Err(error) = self.send(&Status::Message(text), None) {
            tracing::warn!(%error, "failed to report a message to the wrapper");
            eprintln!("mirrord: {message}");
        }
    }

    /// Waits for the wrapper's answer, which must be `expected`. Fails when the wrapper closed its
    /// end, for example because it was killed.
    pub fn recv_answer(&self, expected: Answer) -> Result<(), ChannelError> {
        Self::check_answer(self.socket.recv_record(MsgFlags::empty())?, expected)
    }

    /// Like [`Self::recv_answer`], but waits on the runtime, so that the supervisor keeps
    /// reporting the program's stops and continues meanwhile. The wrapper can only answer once the
    /// supervisor has continued it after a stop of the program, see [`crate::wrapper`].
    pub async fn wait_answer(&self, expected: Answer) -> Result<(), ChannelError> {
        // SAFETY: the registration lives in this function, while `self` keeps the socket open.
        let socket =
            unsafe { AsyncFd::register_with_interest(self.socket.0.as_fd(), Interest::READABLE) }
                .map_err(io::Error::from)?;
        loop {
            let mut ready = socket.readable().await?;
            match self.socket.recv_record(MsgFlags::MSG_DONTWAIT) {
                Err(ChannelError::Socket(Errno::EAGAIN)) => ready.clear_ready(),
                received => return Self::check_answer(received?, expected),
            }
        }
    }

    /// Checks that a received answer is `expected`.
    fn check_answer(
        received: Option<(Answer, Option<OwnedFd>)>,
        expected: Answer,
    ) -> Result<(), ChannelError> {
        match received {
            Some((answer, _)) if answer == expected => Ok(()),
            Some((received, _)) => Err(ChannelError::UnexpectedAnswer { expected, received }),
            None => Err(ChannelError::Closed),
        }
    }
}

impl From<OwnedFd> for SupervisorEnd {
    fn from(socket: OwnedFd) -> Self {
        Self {
            socket: Socket(socket),
        }
    }
}

impl AsFd for SupervisorEnd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.0.as_fd()
    }
}

/// The socket of one end of the channel, which sends and receives the records of both ends.
#[derive(Debug)]
struct Socket(OwnedFd);

impl Socket {
    /// Sends `message` as one record, with `fd` as `SCM_RIGHTS`.
    fn send_record<T: Serialize>(
        &self,
        message: &T,
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<(), ChannelError> {
        let record = bincode::serde::encode_to_vec(message, bincode::config::standard())?;
        let fds = fd.map(|fd| [fd.as_raw_fd()]);
        let rights = fds.as_ref().map(|fds| ControlMessage::ScmRights(fds));

        socket::sendmsg::<()>(
            self.0.as_raw_fd(),
            &[IoSlice::new(&record)],
            rights.as_slice(),
            MsgFlags::MSG_NOSIGNAL,
            None,
        )?;

        Ok(())
    }

    /// Receives one record, and the descriptor that came with it. Returns [`None`] once the other
    /// end is closed.
    fn recv_record<T: DeserializeOwned>(
        &self,
        flags: MsgFlags,
    ) -> Result<Option<(T, Option<OwnedFd>)>, ChannelError> {
        /// The longest record that the channel receives: a [`Status::Message`] of
        /// [`MAX_MESSAGE`] bytes, with room for the bytes that the encoding adds to the text.
        const MAX_RECORD: usize = MAX_MESSAGE + 64;

        let mut buffer = [0u8; MAX_RECORD];
        let mut rights_buffer = nix::cmsg_space!(RawFd);

        // The descriptor is taken before the record is decoded, so that it's closed when the
        // record is invalid.
        let (len, fd) = loop {
            let mut iov = [IoSliceMut::new(&mut buffer)];
            let received = socket::recvmsg::<()>(
                self.0.as_raw_fd(),
                &mut iov,
                Some(&mut rights_buffer),
                MsgFlags::MSG_CMSG_CLOEXEC | flags,
            );
            match received {
                Ok(received) => {
                    let fd = received
                        .cmsgs()?
                        .find_map(|message| match message {
                            ControlMessageOwned::ScmRights(fds) => fds.first().copied(),
                            _ => None,
                        })
                        // SAFETY: the kernel installed the descriptor for this process alone.
                        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
                    break (received.bytes, fd);
                }
                Err(Errno::EINTR) => {}
                Err(errno) => return Err(errno.into()),
            }
        };
        if len == 0 {
            return Ok(None);
        }

        let record = buffer.get(..len).unwrap_or_default();
        let (message, _) = bincode::serde::decode_from_slice(record, bincode::config::standard())?;

        Ok(Some((message, fd)))
    }
}
