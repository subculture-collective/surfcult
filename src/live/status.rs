//! What each live channel is showing, for the guide and the banner:
//! `streamlink --json <url>` for every live channel, every few minutes.
//!
//! For a live channel streamlink prints the stream's metadata (title,
//! author, category) with its streams; for an offline one, an `error` that
//! says it found no playable streams. Any other answer (a network error, an
//! unknown site, streamlink missing) keeps what was known before.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// How often every live channel is checked.
pub const STATUS_EVERY: Duration = Duration::from_secs(5 * 60);

/// A live channel's stream as last checked.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveStatus {
    pub live: bool,
    /// The stream's title; empty when offline or not given.
    pub title: String,
    /// The channel's owner, such as `LofiGirl`.
    pub author: String,
    /// What is being streamed, such as `Music`.
    pub category: String,
}

/// The live channels' statuses as the TV reads them.
pub trait LiveStatuses {
    /// `channel`'s status as last checked; `None` before the first answer.
    fn status(&self, channel: u32) -> Option<LiveStatus>;

    /// Checks `channel` again soon, as when the viewer tunes to it.
    fn check(&mut self, channel: u32);

    /// Whether a status changed since the last call.
    fn changed(&mut self) -> bool;
}

/// [`LiveStatuses`] with nothing known, for a TV without a status worker.
pub struct NoStatuses;

impl LiveStatuses for NoStatuses {
    fn status(&self, _channel: u32) -> Option<LiveStatus> {
        None
    }

    fn check(&mut self, _channel: u32) {}

    fn changed(&mut self) -> bool {
        false
    }
}

#[derive(Default)]
struct Known {
    statuses: HashMap<u32, LiveStatus>,
    changed: bool,
}

/// [`LiveStatuses`] that checks each live channel on its own thread with
/// streamlink, at once, every `every` and when asked. The thread ends when
/// the worker is dropped, after the check it is doing.
pub struct StatusWorker {
    known: Arc<Mutex<Known>>,
    requests: Sender<u32>,
}

impl StatusWorker {
    /// Starts checking `channels`, each a number and its URL, with `binary`.
    pub fn start(binary: String, channels: Vec<(u32, String)>, every: Duration) -> Self {
        let known = Arc::new(Mutex::new(Known::default()));
        let (requests, received) = mpsc::channel();
        let shared = known.clone();
        let spawned = thread::Builder::new()
            .name("surfcult-live-status".into())
            .spawn(move || run(&binary, &channels, every, &received, &shared));
        if let Err(e) = spawned {
            eprintln!("surfcult: cannot start the live status thread: {e}");
        }
        Self { known, requests }
    }
}

impl LiveStatuses for StatusWorker {
    fn status(&self, channel: u32) -> Option<LiveStatus> {
        lock(&self.known).statuses.get(&channel).cloned()
    }

    fn check(&mut self, channel: u32) {
        // A send fails only when the thread is gone; nothing more to do then.
        let _ = self.requests.send(channel);
    }

    fn changed(&mut self) -> bool {
        std::mem::take(&mut lock(&self.known).changed)
    }
}

fn run(
    binary: &str,
    channels: &[(u32, String)],
    every: Duration,
    requests: &Receiver<u32>,
    known: &Mutex<Known>,
) {
    let check = |number: u32| {
        let Some((_, url)) = channels.iter().find(|(n, _)| *n == number) else {
            return;
        };
        if let Some(status) = ask(binary, url) {
            let mut known = lock(known);
            if known.statuses.get(&number) != Some(&status) {
                known.statuses.insert(number, status);
                known.changed = true;
            }
        }
    };
    loop {
        for (number, _) in channels {
            check(*number);
        }
        let due = Instant::now() + every;
        loop {
            match requests.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(number) => check(number),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// `url`'s status from `streamlink --json`, or `None` when streamlink gave
/// no usable answer.
fn ask(binary: &str, url: &str) -> Option<LiveStatus> {
    let output = Command::new(binary)
        .args(["--json", url])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    parse(&String::from_utf8_lossy(&output.stdout))
}

/// The status in streamlink's `--json` answer.
fn parse(json: &str) -> Option<LiveStatus> {
    let value: Value = serde_json::from_str(json).ok()?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return error
            .contains("No playable streams")
            .then(LiveStatus::default);
    }
    value.get("streams")?;
    let text = |key: &str| {
        value
            .pointer(&format!("/metadata/{key}"))
            .and_then(Value::as_str)
            .map(drawable)
            .unwrap_or_default()
    };
    Some(LiveStatus {
        live: true,
        title: text("title"),
        author: text("author"),
        category: text("category"),
    })
}

/// `text` without emoji and with its spaces collapsed, as the banner's and
/// the guide's fonts can draw it.
pub(super) fn drawable(text: &str) -> String {
    let kept: String = text.chars().filter(|c| !is_emoji(*c)).collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `c` is an emoji or one of its joiners and selectors, which the
/// banner's and the guide's fonts cannot draw.
fn is_emoji(c: char) -> bool {
    matches!(
        u32::from(c),
        0x1_F000..=0x1_FAFF | 0x2600..=0x27BF | 0xFE00..=0xFE0F | 0x200D
    )
}

fn lock(known: &Mutex<Known>) -> std::sync::MutexGuard<'_, Known> {
    known
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// [`LiveStatuses`] for tests: statuses are what [`FakeStatuses::set`] said,
/// and checks are recorded. Clones share their state.
#[derive(Clone, Default)]
pub struct FakeStatuses {
    state: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    known: Known,
    checks: Vec<u32>,
}

impl FakeStatuses {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, channel: u32, status: LiveStatus) {
        let mut state = self.state.lock().unwrap();
        state.known.statuses.insert(channel, status);
        state.known.changed = true;
    }

    /// The channels asked to be checked since the last call.
    pub fn take_checks(&self) -> Vec<u32> {
        std::mem::take(&mut self.state.lock().unwrap().checks)
    }
}

impl LiveStatuses for FakeStatuses {
    fn status(&self, channel: u32) -> Option<LiveStatus> {
        self.state
            .lock()
            .unwrap()
            .known
            .statuses
            .get(&channel)
            .cloned()
    }

    fn check(&mut self, channel: u32) {
        self.state.lock().unwrap().checks.push(channel);
    }

    fn changed(&mut self) -> bool {
        std::mem::take(&mut self.state.lock().unwrap().known.changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_answer_gives_its_metadata_and_an_offline_one_none() {
        let live = r#"{"plugin": "twitch", "metadata": {"id": "1", "author": "LofiGirl",
            "category": "Music", "title": "lofi hip hop radio 📚  beats to relax/study to"},
            "streams": {"best": {}}}"#;
        assert_eq!(
            parse(live),
            Some(LiveStatus {
                live: true,
                // The fonts have no emoji.
                title: "lofi hip hop radio beats to relax/study to".into(),
                author: "LofiGirl".into(),
                category: "Music".into(),
            })
        );
        let offline = r#"{"error": "No playable streams found on this URL: https://twitch.tv/x"}"#;
        assert_eq!(parse(offline), Some(LiveStatus::default()));
        // Metadata may be missing or null.
        let bare = r#"{"plugin": "hls", "metadata": {"title": null}, "streams": {"live": {}}}"#;
        assert_eq!(
            parse(bare),
            Some(LiveStatus {
                live: true,
                ..LiveStatus::default()
            })
        );
    }

    #[test]
    fn any_other_answer_says_nothing() {
        assert_eq!(parse(r#"{"error": "Unable to open URL: timed out"}"#), None);
        assert_eq!(parse(r#"{"plugin": "twitch"}"#), None);
        assert_eq!(parse("not json"), None);
        assert_eq!(parse(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_worker_checks_each_channel_and_again_when_asked() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        let binary = dir.path().join("streamlink");
        // Live for the URL ending in /on, offline otherwise; counts its runs.
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\necho x >> '{}'\ncase \"$2\" in\n*/on) echo '{{\"metadata\": {{\"title\": \"Up\"}}, \"streams\": {{}}}}' ;;\n*) echo '{{\"error\": \"No playable streams found\"}}' ;;\nesac\n",
                count.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut worker = StatusWorker::start(
            binary.to_str().unwrap().to_string(),
            vec![(40, "https://x/on".into()), (41, "https://x/off".into())],
            Duration::from_secs(3600),
        );
        let runs = || {
            std::fs::read_to_string(&count)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };
        let wait = |done: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(5);
            while !done() && Instant::now() < until {
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait(&|| worker.status(41).is_some());
        assert_eq!(
            worker.status(40).map(|s| (s.live, s.title)),
            Some((true, "Up".into()))
        );
        assert_eq!(worker.status(41), Some(LiveStatus::default()));
        assert!(worker.changed());
        assert!(!worker.changed());

        worker.check(41);
        wait(&|| runs() == 3);
        assert_eq!(runs(), 3);
        // The same answer again is no change.
        thread::sleep(Duration::from_millis(50));
        assert!(!worker.changed());
    }
}
