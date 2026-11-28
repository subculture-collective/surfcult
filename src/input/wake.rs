//! A way to end [`EvdevInput::wait`](super::EvdevInput::wait) early for
//! something other than a key: a message on a channel.
//!
//! The wait is a `poll(2)` on file descriptors, which cannot watch a
//! channel. [`relay`] moves a channel's messages through a thread that also
//! writes a byte to a socket the wait does watch.

use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::thread;

/// The listening end of a wake-up signal, made by [`relay`].
#[derive(Debug)]
pub struct Wake(UnixStream);

/// What [`Wake::drain`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Signal {
    Woken,
    Quiet,
    /// Nothing can signal any more. The socket stays readable from then on,
    /// so it must not be watched again.
    Closed,
}

impl Wake {
    /// Takes the signals sent since the last call, without waiting.
    pub(super) fn drain(&mut self) -> Signal {
        let mut signal = Signal::Quiet;
        let mut bytes = [0; 64];
        loop {
            match self.0.read(&mut bytes) {
                Ok(0) => return Signal::Closed,
                Ok(_) => signal = Signal::Woken,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return signal,
                Err(_) => return Signal::Closed,
            }
        }
    }
}

impl AsFd for Wake {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// Passes the messages of `from` on to the returned channel, in order, on a
/// thread named `surfcult-wake`, and signals the [`Wake`] after each one. The
/// thread ends when every sender of `from` or the returned receiver is gone.
pub fn relay<T: Send + 'static>(from: Receiver<T>) -> io::Result<(Receiver<T>, Wake)> {
    let (mut signal, wake) = UnixStream::pair()?;
    signal.set_nonblocking(true)?;
    wake.set_nonblocking(true)?;
    let (to, relayed) = mpsc::channel();
    thread::Builder::new()
        .name("surfcult-wake".to_string())
        .spawn(move || {
            for message in from {
                if to.send(message).is_err() {
                    return;
                }
                // A full socket already holds a signal, so a failed write
                // loses nothing.
                let _ = signal.write(&[1]);
            }
        })?;
    Ok((relayed, Wake(wake)))
}
