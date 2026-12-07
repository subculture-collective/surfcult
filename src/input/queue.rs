//! [`QueueInput`]: keys sent over a channel as Linux key codes, such as the
//! scan codes of Android key events. The Android app sends a code for each
//! press, not for releases or repeats.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use super::{Input, Key, KeyMap};

/// An [`Input`] reading Linux key codes from a channel and mapping them with
/// a [`KeyMap`]. A code the map does not name is ignored.
#[derive(Debug)]
pub struct QueueInput {
    keys: KeyMap,
    codes: Receiver<u16>,
    queued: Vec<Key>,
}

impl QueueInput {
    pub fn new(keys: KeyMap, codes: Receiver<u16>) -> Self {
        Self {
            keys,
            codes,
            queued: Vec::new(),
        }
    }

    fn take(&mut self, code: u16) {
        if let Some(key) = self.keys.key(code) {
            self.queued.push(key);
        }
    }
}

impl Input for QueueInput {
    fn poll(&mut self, _now_ms: i64) -> Vec<Key> {
        while let Ok(code) = self.codes.try_recv() {
            self.take(code);
        }
        std::mem::take(&mut self.queued)
    }

    fn wait(&mut self, timeout: Duration) {
        if !self.queued.is_empty() {
            return;
        }
        match self.codes.recv_timeout(timeout) {
            Ok(code) => self.take(code),
            Err(RecvTimeoutError::Timeout) => {}
            // Nothing can send keys any more: wait as if none came.
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Instant;

    use super::*;
    use crate::input::code_for;

    fn code(name: &str) -> u16 {
        code_for(name).unwrap()
    }

    #[test]
    fn codes_become_keys_in_order_and_unknown_codes_are_ignored() {
        let (send, codes) = mpsc::channel();
        let mut input = QueueInput::new(KeyMap::default(), codes);
        for name in ["KEY_UP", "KEY_KPENTER", "KEY_DOWN"] {
            send.send(code(name)).unwrap();
        }
        send.send(0).unwrap();
        assert_eq!(input.poll(0), [Key::Next, Key::Banner, Key::Previous]);
        assert_eq!(input.poll(0), []);
    }

    #[test]
    fn a_key_ends_the_wait_and_is_kept_for_the_poll() {
        let (send, codes) = mpsc::channel();
        let mut input = QueueInput::new(KeyMap::default(), codes);
        send.send(code("KEY_MENU")).unwrap();
        let started = Instant::now();
        input.wait(Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(input.poll(0), [Key::Menu]);
    }

    #[test]
    fn a_closed_channel_still_waits() {
        let (send, codes) = mpsc::channel::<u16>();
        drop(send);
        let mut input = QueueInput::new(KeyMap::default(), codes);
        let started = Instant::now();
        input.wait(Duration::from_millis(30));
        assert!(started.elapsed() >= Duration::from_millis(30));
    }
}
