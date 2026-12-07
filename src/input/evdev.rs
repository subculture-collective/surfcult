//! Linux input devices, read with `std` and waited on with `poll(2)`.
//!
//! The devices are listed in `/proc/bus/input/devices`. A device is read
//! when its name contains `vc4-hdmi` (the Pi's CEC remote; its event number
//! changes between boots, so it is found by name) or when it has the `kbd`
//! handler (a keyboard). Each one is opened non-blocking as
//! `/dev/input/eventN` and read as a stream of `struct input_event`: on a
//! 64-bit system a 16-byte `timeval`, then `type` (`u16`), `code` (`u16`) and
//! `value` (`i32`), 24 bytes in native byte order. The device list is read
//! again every few seconds, so a remote or keyboard that appears later is
//! picked up and one that goes away is dropped.
//!
//! Between two steps the run loop sits in [`EvdevInput::wait`], a `poll(2)`
//! on the open devices, so a key press ends the wait at once. The keys it
//! reads are handed out by the next [`Input::poll`].
//!
//! Reading needs read access to the device files: on the Pi the user is in
//! the `input` group. The devices are not grabbed, so the console also sees
//! the keys; nothing reads them there.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use super::wake::Signal;
use super::{Input, Key, KeyMap, Wake};

/// The size of one `struct input_event`.
#[cfg(target_pointer_width = "64")]
pub const EVENT_SIZE: usize = 24;
/// The size of one `struct input_event`.
#[cfg(not(target_pointer_width = "64"))]
pub const EVENT_SIZE: usize = 16;

/// Bytes before `type`: the `timeval`.
const TIME_SIZE: usize = EVENT_SIZE - 8;

/// `EV_KEY`, the event type of a key.
const EV_KEY: u16 = 1;

/// `value` of a key event: 0 release, 1 press, 2 auto-repeat.
const PRESS: i32 = 1;

/// Linux's `O_NONBLOCK`, the same on every architecture the Pi and a
/// development machine run.
const O_NONBLOCK: i32 = 0o4000;

/// How often the device list is read again, for hotplug.
const RESCAN_MS: i64 = 3_000;

/// One `struct input_event`, without its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvent {
    pub kind: u16,
    pub code: u16,
    pub value: i32,
}

/// Whether a device is the remote or a keyboard. Only a keyboard can quit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Remote,
    Keyboard,
}

/// One entry of `/proc/bus/input/devices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The `N: Name="..."` value.
    pub name: String,
    /// The `H: Handlers=...` words, such as `kbd` and `event0`.
    pub handlers: Vec<String>,
}

impl Device {
    /// The `eventN` handler, the node under `/dev/input`.
    pub fn event_node(&self) -> Option<&str> {
        self.handlers
            .iter()
            .map(String::as_str)
            .find(|h| h.strip_prefix("event").is_some_and(is_number))
    }

    /// Whether surfcult reads this device, and as what.
    pub fn origin(&self) -> Option<Origin> {
        if self.name.contains("vc4-hdmi") {
            Some(Origin::Remote)
        } else if self.handlers.iter().any(|h| h == "kbd") {
            Some(Origin::Keyboard)
        } else {
            None
        }
    }
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// The devices in the text of `/proc/bus/input/devices`: blocks separated by
/// blank lines, each with an `N:` name line and an `H:` handlers line.
pub fn parse_devices(text: &str) -> Vec<Device> {
    let mut devices = Vec::new();
    let mut name = None;
    let mut handlers = Vec::new();
    for line in text.lines().chain([""]) {
        if line.trim().is_empty() {
            if let Some(name) = name.take() {
                devices.push(Device {
                    name,
                    handlers: std::mem::take(&mut handlers),
                });
            }
            handlers.clear();
        } else if let Some(rest) = line.strip_prefix("N: Name=") {
            name = Some(rest.trim().trim_matches('"').to_string());
        } else if let Some(rest) = line.strip_prefix("H: Handlers=") {
            handlers = rest.split_whitespace().map(str::to_string).collect();
        }
    }
    devices
}

/// The whole events in `bytes`, and how many bytes they took. A trailing
/// partial event is left for the next read.
pub fn parse_events(bytes: &[u8]) -> (Vec<RawEvent>, usize) {
    let events: Vec<RawEvent> = bytes
        .as_chunks::<EVENT_SIZE>()
        .0
        .iter()
        .map(|event| {
            let field = &event[TIME_SIZE..];
            RawEvent {
                kind: u16::from_ne_bytes([field[0], field[1]]),
                code: u16::from_ne_bytes([field[2], field[3]]),
                value: i32::from_ne_bytes([field[4], field[5], field[6], field[7]]),
            }
        })
        .collect();
    let used = events.len() * EVENT_SIZE;
    (events, used)
}

/// The [`Key`] an event from a device of `origin` means, if any. Only key
/// presses count; releases and auto-repeats do not.
pub fn key_for(map: &KeyMap, origin: Origin, event: RawEvent) -> Option<Key> {
    if event.kind != EV_KEY || event.value != PRESS {
        return None;
    }
    match map.key(event.code)? {
        Key::Quit if origin != Origin::Keyboard => None,
        key => Some(key),
    }
}

struct Open {
    file: File,
    origin: Origin,
    name: String,
    pending: Vec<u8>,
}

/// The remote and keyboards, read from `/dev/input`. See the module
/// documentation.
pub struct EvdevInput {
    keys: KeyMap,
    devices_file: PathBuf,
    dev_dir: PathBuf,
    /// Open devices by node name (`event0`).
    open: BTreeMap<String, Open>,
    /// Nodes that could not be opened, so the error is logged once.
    refused: HashSet<String>,
    next_scan_ms: i64,
    /// Keys read and not yet handed out by [`Input::poll`].
    queued: Vec<Key>,
    /// What else ends a wait.
    wake: Option<Wake>,
    /// A failed `poll(2)` was logged.
    wait_failed: bool,
}

impl EvdevInput {
    /// Reads `/proc/bus/input/devices` and `/dev/input`. Devices are opened
    /// on the first poll.
    pub fn new(keys: KeyMap) -> Self {
        Self::at(keys, "/proc/bus/input/devices", "/dev/input")
    }

    /// The same with other paths, for tests.
    pub fn at(keys: KeyMap, devices_file: impl Into<PathBuf>, dev_dir: impl Into<PathBuf>) -> Self {
        Self {
            keys,
            devices_file: devices_file.into(),
            dev_dir: dev_dir.into(),
            open: BTreeMap::new(),
            refused: HashSet::new(),
            next_scan_ms: i64::MIN,
            queued: Vec::new(),
            wake: None,
            wait_failed: false,
        }
    }

    /// Makes a signal on `wake` end [`EvdevInput::wait`] too.
    pub fn set_wake(&mut self, wake: Wake) {
        self.wake = Some(wake);
    }

    /// Waits for `timeout`, or less when a key is pressed, the wake signal
    /// ([`EvdevInput::set_wake`]) arrives or a signal interrupts the wait.
    /// Releases and auto-repeats do not end it. The keys read are kept for
    /// the next [`Input::poll`]; with some kept already it returns at once.
    pub fn wait(&mut self, timeout: Duration) {
        let started = Instant::now();
        while self.queued.is_empty() {
            let left = timeout.saturating_sub(started.elapsed());
            let mut fds: Vec<PollFd<'_>> = self
                .open
                .values()
                .map(|open| open.file.as_fd())
                .chain(self.wake.as_ref().map(AsFd::as_fd))
                .map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN))
                .collect();
            // A timeout too long for the kernel waits without one.
            let limit = Timespec::try_from(left).ok();
            match poll(&mut fds, limit.as_ref()) {
                Ok(0) | Err(Errno::INTR) => return,
                Ok(_) => {}
                Err(e) => {
                    if !self.wait_failed {
                        eprintln!("surfcult: cannot wait for keys: {e}");
                        self.wait_failed = true;
                    }
                    std::thread::sleep(left);
                    return;
                }
            }
            let signal = self.wake.as_mut().map_or(Signal::Quiet, Wake::drain);
            if signal == Signal::Closed {
                self.wake = None;
            }
            // This also drops a device that went away, which would
            // otherwise end every poll at once.
            self.read_devices();
            if signal == Signal::Woken || left.is_zero() {
                return;
            }
        }
    }

    /// The names of the devices being read, by node.
    pub fn devices(&self) -> Vec<(&str, &str)> {
        self.open
            .iter()
            .map(|(node, open)| (node.as_str(), open.name.as_str()))
            .collect()
    }

    /// Opens the devices that appeared since the last scan.
    fn rescan(&mut self) {
        let text = match std::fs::read_to_string(&self.devices_file) {
            Ok(text) => text,
            Err(e) => {
                if self.refused.insert(String::new()) {
                    eprintln!(
                        "surfcult: cannot list input devices in {}: {e}",
                        self.devices_file.display()
                    );
                }
                return;
            }
        };
        let listed = parse_devices(&text);
        let nodes: HashSet<&str> = listed.iter().filter_map(Device::event_node).collect();
        self.refused.retain(|node| nodes.contains(node.as_str()));
        for device in &listed {
            let (Some(node), Some(origin)) = (device.event_node(), device.origin()) else {
                continue;
            };
            if self.open.contains_key(node) || self.refused.contains(node) {
                continue;
            }
            let path = self.dev_dir.join(node);
            match OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(&path)
            {
                Ok(file) => {
                    eprintln!(
                        "surfcult: reading keys from {:?} ({})",
                        device.name,
                        path.display()
                    );
                    self.open.insert(
                        node.to_string(),
                        Open {
                            file,
                            origin,
                            name: device.name.clone(),
                            pending: Vec::new(),
                        },
                    );
                }
                Err(e) => {
                    eprintln!(
                        "surfcult: cannot read keys from {:?} ({}): {e}",
                        device.name,
                        path.display()
                    );
                    self.refused.insert(node.to_string());
                }
            }
        }
    }
}

impl Default for EvdevInput {
    fn default() -> Self {
        Self::new(KeyMap::default())
    }
}

impl EvdevInput {
    /// Reads what the open devices have, without waiting, into the queued
    /// keys, and drops the devices that went away.
    fn read_devices(&mut self) {
        let mut gone = Vec::new();
        for (node, open) in &mut self.open {
            let mut chunk = [0; EVENT_SIZE * 32];
            loop {
                match open.file.read(&mut chunk) {
                    Ok(0) => {
                        gone.push((node.clone(), "end of file".to_string()));
                        break;
                    }
                    Ok(n) => open.pending.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(e) => {
                        gone.push((node.clone(), e.to_string()));
                        break;
                    }
                }
            }
            let (events, used) = parse_events(&open.pending);
            open.pending.drain(..used);
            self.queued.extend(
                events
                    .into_iter()
                    .filter_map(|e| key_for(&self.keys, open.origin, e)),
            );
        }
        for (node, why) in gone {
            if let Some(open) = self.open.remove(&node) {
                eprintln!("surfcult: stopped reading keys from {:?}: {why}", open.name);
            }
        }
    }
}

impl Input for EvdevInput {
    fn poll(&mut self, now_ms: i64) -> Vec<Key> {
        if now_ms >= self.next_scan_ms {
            self.next_scan_ms = now_ms.saturating_add(RESCAN_MS);
            self.rescan();
        }
        self.read_devices();
        std::mem::take(&mut self.queued)
    }

    fn wait(&mut self, timeout: Duration) {
        EvdevInput::wait(self, timeout);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    use super::super::relay;
    use super::*;

    const KEY_ENTER: u16 = 28;
    const KEY_I: u16 = 23;
    const KEY_Q: u16 = 16;
    const KEY_5: u16 = 6;
    const KEY_UP: u16 = 103;
    const KEY_PAGEUP: u16 = 104;
    const KEY_DOWN: u16 = 108;
    const KEY_OK: u16 = 352;
    const KEY_CHANNELUP: u16 = 402;
    const KEY_CHANNELDOWN: u16 = 403;

    const DEVICES: &str = r#"I: Bus=0019 Vendor=0000 Product=0000 Version=0000
N: Name="vc4-hdmi-0"
P: Phys=vc4-hdmi-0/input0
S: Sysfs=/devices/platform/soc/fef00700.hdmi/rc/rc0/input0
U: Uniq=
H: Handlers=kbd event2 
B: PROP=20
B: EV=100017

I: Bus=0003 Vendor=046d Product=c31c Version=0110
N: Name="Logitech USB Keyboard"
P: Phys=usb-0000:01:00.0-1.3/input0
S: Sysfs=/devices/platform/scb/fd500000.pcie/usb1/1-1/1-1.3/input/input1
U: Uniq=
H: Handlers=sysrq kbd leds event0 
B: PROP=0
B: EV=120013

I: Bus=0003 Vendor=046d Product=c077 Version=0111
N: Name="Logitech USB Optical Mouse"
H: Handlers=mouse0 event1 
B: EV=17

I: Bus=0019 Vendor=0000 Product=0000 Version=0000
N: Name="vc4-hdmi-1"
H: Handlers=event3
"#;

    #[test]
    fn finds_the_remote_by_name_and_keyboards_by_handler() {
        let devices = parse_devices(DEVICES);
        let found: Vec<_> = devices
            .iter()
            .map(|d| (d.name.as_str(), d.event_node(), d.origin()))
            .collect();
        assert_eq!(
            found,
            [
                ("vc4-hdmi-0", Some("event2"), Some(Origin::Remote)),
                (
                    "Logitech USB Keyboard",
                    Some("event0"),
                    Some(Origin::Keyboard)
                ),
                ("Logitech USB Optical Mouse", Some("event1"), None),
                ("vc4-hdmi-1", Some("event3"), Some(Origin::Remote)),
            ]
        );
    }

    fn raw(kind: u16, code: u16, value: i32) -> Vec<u8> {
        let mut bytes = vec![0xAB; TIME_SIZE];
        bytes.extend_from_slice(&kind.to_ne_bytes());
        bytes.extend_from_slice(&code.to_ne_bytes());
        bytes.extend_from_slice(&value.to_ne_bytes());
        bytes
    }

    #[test]
    fn parses_whole_events_and_leaves_a_partial_one() {
        let mut bytes = raw(EV_KEY, KEY_UP, 1);
        bytes.extend(raw(0, 0, 0));
        bytes.extend(&raw(EV_KEY, KEY_OK, 0)[..10]);
        let (events, used) = parse_events(&bytes);
        assert_eq!(used, 2 * EVENT_SIZE);
        assert_eq!(
            events,
            [
                RawEvent {
                    kind: EV_KEY,
                    code: KEY_UP,
                    value: 1
                },
                RawEvent {
                    kind: 0,
                    code: 0,
                    value: 0
                },
            ]
        );
    }

    #[test]
    fn only_a_press_counts() {
        let press = |code| RawEvent {
            kind: EV_KEY,
            code,
            value: PRESS,
        };
        let map = KeyMap::default();
        let remote = |code| key_for(&map, Origin::Remote, press(code));
        assert_eq!(remote(KEY_UP), Some(Key::Next));
        assert_eq!(remote(KEY_CHANNELUP), Some(Key::Next));
        assert_eq!(remote(KEY_DOWN), Some(Key::Previous));
        assert_eq!(remote(KEY_CHANNELDOWN), Some(Key::Previous));
        assert_eq!(remote(KEY_OK), Some(Key::Banner));
        assert_eq!(remote(KEY_ENTER), Some(Key::Banner));
        assert_eq!(remote(KEY_I), Some(Key::Banner));
        assert_eq!(remote(168), None); // KEY_REWIND
        assert_eq!(remote(KEY_PAGEUP), Some(Key::Next));
        assert_eq!(remote(KEY_5), Some(Key::Digit(5)));
        // Q quits from a keyboard only.
        assert_eq!(remote(KEY_Q), None);
        assert_eq!(
            key_for(&map, Origin::Keyboard, press(KEY_Q)),
            Some(Key::Quit)
        );
        for value in [0, 2] {
            let event = RawEvent {
                kind: EV_KEY,
                code: KEY_UP,
                value,
            };
            assert_eq!(key_for(&KeyMap::default(), Origin::Remote, event), None);
        }
        // A key code in another event type (EV_MSC) is not a key.
        let msc = RawEvent {
            kind: 4,
            code: KEY_UP,
            value: 1,
        };
        assert_eq!(key_for(&KeyMap::default(), Origin::Remote, msc), None);
    }

    #[test]
    fn reads_listed_devices_and_picks_up_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("devices");
        // Regular files stand in for the device nodes; a read at their end
        // returns 0, which drops the device, so each test write is read once.
        std::fs::write(&list, DEVICES).unwrap();
        let mut bytes = raw(EV_KEY, KEY_DOWN, 1);
        bytes.extend(raw(EV_KEY, KEY_DOWN, 2));
        bytes.extend(raw(EV_KEY, KEY_DOWN, 0));
        std::fs::write(dir.path().join("event2"), &bytes).unwrap();
        let mut input = EvdevInput::at(KeyMap::default(), &list, dir.path());
        assert_eq!(input.poll(0), [Key::Previous]);
        // Its file ended, so it was dropped; with the file gone it stays so.
        assert!(input.devices().is_empty());
        std::fs::remove_file(dir.path().join("event2")).unwrap();
        // event0 (the keyboard) and event3 had no file, so they were refused.
        // Once it appears and the list is read again, it is opened.
        std::fs::write(dir.path().join("event0"), raw(EV_KEY, KEY_Q, 1)).unwrap();
        assert_eq!(input.poll(1_000), []);
        let listed = DEVICES.replace("kbd leds event0", "kbd leds event4");
        std::fs::write(&list, listed).unwrap();
        std::fs::rename(dir.path().join("event0"), dir.path().join("event4")).unwrap();
        assert_eq!(input.poll(RESCAN_MS), [Key::Quit]);
    }

    /// Longer than any test should take, for a wait that must end early.
    const LONG: Duration = Duration::from_secs(30);
    /// A wait that must run to its end.
    const SHORT: Duration = Duration::from_millis(60);

    /// An input reading one remote, whose events the test writes into the
    /// returned socket.
    fn with_remote() -> (EvdevInput, UnixStream, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("devices");
        std::fs::write(&list, "").unwrap();
        let mut input = EvdevInput::at(KeyMap::default(), &list, dir.path());
        assert_eq!(input.poll(0), []);
        let (device, events) = UnixStream::pair().unwrap();
        device.set_nonblocking(true).unwrap();
        input.open.insert(
            "event2".to_string(),
            Open {
                file: File::from(OwnedFd::from(device)),
                origin: Origin::Remote,
                name: "vc4-hdmi-0".to_string(),
                pending: Vec::new(),
            },
        );
        (input, events, dir)
    }

    fn timed(input: &mut EvdevInput, timeout: Duration) -> Duration {
        let started = Instant::now();
        input.wait(timeout);
        started.elapsed()
    }

    #[test]
    fn a_key_press_ends_the_wait() {
        let (mut input, mut events, _dir) = with_remote();
        let remote = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            events.write_all(&raw(EV_KEY, KEY_UP, PRESS)).unwrap();
            events
        });
        assert!(timed(&mut input, LONG) < LONG);
        // A key not yet taken ends the next wait at once.
        assert!(timed(&mut input, LONG) < LONG);
        assert_eq!(input.poll(1), [Key::Next]);
        assert_eq!(input.poll(2), []);
        remote.join().unwrap();
    }

    #[test]
    fn a_release_or_a_repeat_does_not_end_the_wait() {
        let (mut input, mut events, _dir) = with_remote();
        let mut bytes = raw(EV_KEY, KEY_UP, 0);
        bytes.extend(raw(EV_KEY, KEY_UP, 2));
        bytes.extend(raw(0, 0, 0));
        events.write_all(&bytes).unwrap();
        assert!(timed(&mut input, SHORT) >= SHORT);
        assert_eq!(input.poll(1), []);
        // A wait of no time still reads what is there.
        events.write_all(&raw(EV_KEY, KEY_DOWN, PRESS)).unwrap();
        input.wait(Duration::ZERO);
        assert_eq!(input.poll(2), [Key::Previous]);
    }

    #[test]
    fn a_device_that_goes_away_while_waiting_is_dropped() {
        let (mut input, events, _dir) = with_remote();
        drop(events);
        assert!(timed(&mut input, SHORT) >= SHORT);
        assert!(input.devices().is_empty());
    }

    #[test]
    fn a_relayed_message_ends_the_wait() {
        let (mut input, _events, _dir) = with_remote();
        let (send, from) = std::sync::mpsc::channel();
        let (messages, wake) = relay(from).unwrap();
        input.set_wake(wake);
        assert!(timed(&mut input, SHORT) >= SHORT);
        send.send(7).unwrap();
        assert!(timed(&mut input, LONG) < LONG);
        assert_eq!(messages.try_recv(), Ok(7));
        // With the sender gone the wait goes back to its full length.
        drop(send);
        assert_eq!(messages.recv(), Err(std::sync::mpsc::RecvError));
        // The relay's end of the socket may close just after the channel's.
        while input.wake.is_some() {
            input.wait(SHORT);
        }
        assert!(timed(&mut input, SHORT) >= SHORT);
    }
}
