//! Where a program comes from: the [`Stream`] the player opens, and the
//! [`Streams`] that look streams up away from the loop's thread.
//!
//! Looking a program up can take a network round trip (Jellyfin's
//! `PlaybackInfo`), so it is not the player's job: the caller asks
//! [`Streams`] ahead of time, and hands the player a stream that is ready.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;

use crate::library::MediaId;

use super::{PlayerError, VirtualClock};

/// Where MPV reads a program from.
#[derive(Clone, PartialEq, Eq)]
pub struct Stream {
    /// A URL or local path. It must not hold a key.
    pub url: String,
    /// HTTP headers to send with every request for `url`, such as
    /// `Authorization: MediaBrowser Token="KEY"`.
    pub headers: Vec<(String, String)>,
    /// The media position, in milliseconds, at which the stream begins: 0 for
    /// a file or a direct-play stream, the start position for a transcode
    /// that Jellyfin starts there.
    pub stream_offset_ms: u64,
}

impl Stream {
    /// A stream that begins at the start of the media.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: Vec::new(),
            stream_offset_ms: 0,
        }
    }
}

/// Prints header names only, so a key never lands in a log.
impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(n, _)| n.as_str()).collect();
        f.debug_struct("Stream")
            .field("url", &self.url)
            .field("headers", &names)
            .field("stream_offset_ms", &self.stream_offset_ms)
            .finish()
    }
}

/// Looks up the stream for a program, from a media id and the media position
/// it should start at, and stops the transcodes the streams it handed out
/// started.
///
/// [`Streams::prefetch`] and [`Streams::request`] return at once; the lookup
/// runs in the background and they say whether it has finished. A
/// [`Streams::take`] after one of them returns `true` does not wait.
/// [`JellyfinStreams`](crate::run::JellyfinStreams) is the adapter that asks
/// Jellyfin on background threads; [`FakeStreams`] stands in for it in
/// tests.
pub trait Streams {
    /// Starts looking up `media` from `start_ms`, unless that lookup has
    /// started already. Returns whether its result is ready.
    fn prefetch(&mut self, media: &MediaId, start_ms: u64) -> bool;

    /// [`Streams::prefetch`] for a program the viewer is waiting for: it goes
    /// before every prefetch that has not started.
    fn request(&mut self, media: &MediaId, start_ms: u64) -> bool;

    /// The stream for `media` from `start_ms`, waiting for its lookup if it
    /// has not finished. A transcode it hands out is stopped by the next
    /// [`Streams::stop_all`]. An error is
    /// [`PlayerError::is_unreachable`] when the source did not answer.
    fn take(&mut self, media: &MediaId, start_ms: u64) -> Result<Stream, PlayerError>;

    /// Stops the transcodes of the streams handed out so far, without
    /// waiting for the source to answer.
    fn stop_all(&mut self);
}

/// [`Streams`] for tests, on a [`VirtualClock`]: a lookup is ready
/// `lookup_ms` (500 ms by default) after a program is first asked for, and
/// [`Streams::take`] never waits. Each stream is `fake://<media id>`.
pub struct FakeStreams {
    clock: VirtualClock,
    lookup_ms: i64,
    asked: HashMap<MediaId, i64>,
    failing: HashMap<MediaId, PlayerError>,
    stops: Rc<Cell<usize>>,
}

impl FakeStreams {
    pub fn new(clock: VirtualClock) -> Self {
        Self {
            clock,
            lookup_ms: 500,
            asked: HashMap::new(),
            failing: HashMap::new(),
            stops: Rc::default(),
        }
    }

    /// Lookups that take `lookup_ms`.
    pub fn with_lookup_ms(mut self, lookup_ms: i64) -> Self {
        self.lookup_ms = lookup_ms;
        self
    }

    /// Looking up `media` fails with `error`.
    pub fn failing(mut self, media: &str, error: PlayerError) -> Self {
        self.failing.insert(MediaId::new(media), error);
        self
    }

    /// How many times [`Streams::stop_all`] has been called, also after the
    /// streams were handed to their owner.
    pub fn stops(&self) -> Rc<Cell<usize>> {
        self.stops.clone()
    }
}

impl Streams for FakeStreams {
    fn prefetch(&mut self, media: &MediaId, _: u64) -> bool {
        let now = self.clock.now();
        let asked = *self.asked.entry(media.clone()).or_insert(now);
        now >= asked.saturating_add(self.lookup_ms)
    }

    fn request(&mut self, media: &MediaId, start_ms: u64) -> bool {
        self.prefetch(media, start_ms)
    }

    fn take(&mut self, media: &MediaId, _: u64) -> Result<Stream, PlayerError> {
        self.asked.remove(media);
        match self.failing.get(media) {
            Some(error) => Err(error.clone()),
            None => Ok(Stream::new(format!("fake://{media}"))),
        }
    }

    fn stop_all(&mut self) {
        self.stops.set(self.stops.get() + 1);
    }
}
