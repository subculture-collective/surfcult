//! Live channels' streams: a livestream URL opened by streamlink and served
//! to the player on a local port.
//!
//! [`LiveFeeds`] follows one feed at a time, the tuned live channel's, and
//! never makes the caller wait: [`LiveFeeds::watch`] starts it and
//! [`LiveFeeds::poll`] says where it is. [`StreamlinkFeeds`] runs
//! streamlink; [`FakeFeeds`] is for tests.
//!
//! streamlink runs as
//!
//! ```text
//! streamlink --player-external-http --player-external-http-interface 127.0.0.1
//!            --player-external-http-port 0 --twitch-disable-ads --hls-live-edge 2
//!            --retry-streams 60 <url> <quality>
//! ```
//!
//! It finds the stream and serves it on a free local port, printing
//! `http://127.0.0.1:<port>/`; the player plays that URL. For an offline
//! channel it prints `Waiting for streams` and checks again every 60
//! seconds, so going live needs no new process. It refreshes Twitch's
//! playlist token and drops ad segments itself, logging
//! `Detected advertisement break of N seconds` when a break starts
//! ([`LiveFeeds::take_break`]). The server keeps running when its client
//! goes, so the player can open the URL again.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::player::Stream;

mod status;
mod vods;
pub use status::{FakeStatuses, LiveStatus, LiveStatuses, NoStatuses, STATUS_EVERY, StatusWorker};
pub use vods::{FakeVods, LiveVods, NoVods, VODS_KEPT, Vod, VodAnswer, VodWorker, twitch_login};

/// How often streamlink checks again for an offline channel's stream, in
/// seconds.
pub const RETRY_SECONDS: u32 = 60;

/// Where the watched feed is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Feed {
    /// streamlink is looking for the stream.
    Starting,
    /// The channel is not live. streamlink checks again every
    /// [`RETRY_SECONDS`].
    Offline,
    /// The stream is served at this local URL.
    Live(Stream),
    /// streamlink could not start, failed or exited, for this reason.
    Failed(String),
}

/// The feed of the tuned live channel.
pub trait LiveFeeds {
    /// Starts following `url` for `channel` at `quality`, unless that
    /// channel's feed runs already. A feed of another channel is stopped.
    fn watch(&mut self, channel: u32, url: &str, quality: &str);

    /// Where the watched feed is; [`Feed::Failed`] when none is watched.
    fn poll(&mut self) -> Feed;

    /// Stops the watched feed, if any.
    fn stop(&mut self);

    /// The length in seconds of an ad break the watched feed found since
    /// the last call. Its segments are dropped, so the stream would freeze
    /// for about that long.
    fn take_break(&mut self) -> Option<u32>;
}

/// [`LiveFeeds`] that runs streamlink, one process for the watched channel.
pub struct StreamlinkFeeds {
    binary: String,
    running: Option<Running>,
}

struct Running {
    channel: u32,
    child: Option<Child>,
    feed: Arc<Mutex<Watched>>,
}

/// What a feed's output said so far.
struct Watched {
    feed: Feed,
    /// An ad break not yet taken, in seconds.
    ad_break: Option<u32>,
}

impl StreamlinkFeeds {
    /// Feeds run by `binary`, such as `streamlink` found on `PATH`.
    pub fn new(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            running: None,
        }
    }
}

impl LiveFeeds for StreamlinkFeeds {
    fn watch(&mut self, channel: u32, url: &str, quality: &str) {
        if self.running.as_ref().is_some_and(|r| r.channel == channel) {
            return;
        }
        self.stop();
        let feed = Arc::new(Mutex::new(Watched {
            feed: Feed::Starting,
            ad_break: None,
        }));
        let spawned = Command::new(&self.binary)
            .args(arguments(url, quality))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let child = match spawned {
            Ok(mut child) => {
                // streamlink logs to stdout and reports errors on stderr.
                let open = Arc::new(AtomicUsize::new(2));
                if let Some(out) = child.stdout.take() {
                    follow(out, feed.clone(), open.clone());
                }
                if let Some(err) = child.stderr.take() {
                    follow(err, feed.clone(), open);
                }
                Some(child)
            }
            Err(e) => {
                lock(&feed).feed = Feed::Failed(format!("cannot start {}: {e}", self.binary));
                None
            }
        };
        self.running = Some(Running {
            channel,
            child,
            feed,
        });
    }

    fn poll(&mut self) -> Feed {
        match &self.running {
            Some(running) => lock(&running.feed).feed.clone(),
            None => Feed::Failed("no live channel is watched".into()),
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.running.take().and_then(|r| r.child) {
            // Already gone when it exited by itself; wait reaps it either way.
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn take_break(&mut self) -> Option<u32> {
        self.running
            .as_ref()
            .and_then(|running| lock(&running.feed).ad_break.take())
    }
}

impl Drop for StreamlinkFeeds {
    fn drop(&mut self) {
        self.stop();
    }
}

/// streamlink's arguments for `url` at `quality`. Both were checked by the
/// config: the URL starts with `http`, so it cannot be read as an option.
fn arguments(url: &str, quality: &str) -> Vec<String> {
    let retry = RETRY_SECONDS.to_string();
    [
        "--player-external-http",
        "--player-external-http-interface",
        "127.0.0.1",
        "--player-external-http-port",
        "0",
        "--twitch-disable-ads",
        "--hls-live-edge",
        "2",
        "--retry-streams",
        &retry,
        url,
        quality,
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Reads `pipe` line by line on its own thread and moves `feed` on. The last
/// of the process's pipes to close marks a feed that had not failed as
/// exited.
fn follow(pipe: impl Read + Send + 'static, feed: Arc<Mutex<Watched>>, open: Arc<AtomicUsize>) {
    let shared = feed.clone();
    let spawned = thread::Builder::new()
        .name("surfcult-streamlink".into())
        .spawn(move || {
            let feed = shared;
            for line in BufReader::new(pipe).lines() {
                let Ok(line) = line else { break };
                if let Some(seconds) = parse_break(&line) {
                    lock(&feed).ad_break = Some(seconds);
                } else if let Some(next) = parse_line(&line) {
                    let mut watched = lock(&feed);
                    if !matches!(watched.feed, Feed::Failed(_)) {
                        watched.feed = next;
                    }
                }
            }
            if open.fetch_sub(1, Ordering::SeqCst) == 1 {
                let mut watched = lock(&feed);
                if !matches!(watched.feed, Feed::Failed(_)) {
                    watched.feed = Feed::Failed("streamlink exited".into());
                }
            }
        });
    if let Err(e) = spawned {
        lock(&feed).feed = Feed::Failed(format!("cannot read streamlink's output: {e}"));
    }
}

/// What one line of streamlink's output says about the feed, if anything.
fn parse_line(line: &str) -> Option<Feed> {
    if line.contains("Waiting for streams") {
        return Some(Feed::Offline);
    }
    if let Some(start) = line.find("http://127.0.0.1:") {
        let url = line[start..].split_whitespace().next()?;
        return Some(Feed::Live(Stream::new(url)));
    }
    line.strip_prefix("error: ")
        .map(|why| Feed::Failed(why.trim().to_string()))
}

/// The length in seconds of the ad break a line of streamlink's output
/// reports, if it reports one.
fn parse_break(line: &str) -> Option<u32> {
    let (_, rest) = line.split_once("Detected advertisement break of ")?;
    rest.split_whitespace().next()?.parse().ok()
}

fn lock(feed: &Mutex<Watched>) -> std::sync::MutexGuard<'_, Watched> {
    feed.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// [`LiveFeeds`] for tests: the feed is whatever [`FakeFeeds::set`] said
/// last, and every call is recorded. Clones share their state, so a test
/// keeps one to steer the feed the TV owns.
#[derive(Clone, Default)]
pub struct FakeFeeds {
    state: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    watching: Option<u32>,
    feed: Option<Feed>,
    ad_break: Option<u32>,
    calls: Vec<FeedCall>,
}

/// A call [`FakeFeeds`] recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedCall {
    Watch {
        channel: u32,
        url: String,
        quality: String,
    },
    Stop,
}

impl FakeFeeds {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the watched feed `feed` from now on. A new
    /// [`LiveFeeds::watch`] starts it at [`Feed::Starting`] again.
    pub fn set(&self, feed: Feed) {
        self.state.lock().unwrap().feed = Some(feed);
    }

    /// Reports an ad break of `seconds` on the watched feed.
    pub fn set_break(&self, seconds: u32) {
        self.state.lock().unwrap().ad_break = Some(seconds);
    }

    /// The calls since the last call to this.
    pub fn take_calls(&self) -> Vec<FeedCall> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
    }

    /// The channel watched now.
    pub fn watching(&self) -> Option<u32> {
        self.state.lock().unwrap().watching
    }
}

impl LiveFeeds for FakeFeeds {
    fn watch(&mut self, channel: u32, url: &str, quality: &str) {
        let mut state = self.state.lock().unwrap();
        if state.watching == Some(channel) {
            return;
        }
        state.watching = Some(channel);
        state.feed = Some(Feed::Starting);
        state.calls.push(FeedCall::Watch {
            channel,
            url: url.into(),
            quality: quality.into(),
        });
    }

    fn poll(&mut self) -> Feed {
        let state = self.state.lock().unwrap();
        match (state.watching, &state.feed) {
            (Some(_), Some(feed)) => feed.clone(),
            _ => Feed::Failed("no live channel is watched".into()),
        }
    }

    fn stop(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.watching = None;
        state.feed = None;
        state.ad_break = None;
        state.calls.push(FeedCall::Stop);
    }

    fn take_break(&mut self) -> Option<u32> {
        self.state.lock().unwrap().ad_break.take()
    }
}

#[cfg(test)]
mod tests;
