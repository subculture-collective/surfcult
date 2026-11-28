//! Programs from Jellyfin for MPV: stream lookups on background threads,
//! and stopping the transcodes they started, so the loop never waits on the
//! network.
//!
//! [`JellyfinStreams`] keeps what its lookups found. A direct-play stream
//! starts at the beginning of the file and the player seeks, so it serves any
//! start position and is kept for half an hour. A transcode starts where it
//! was asked to; it also serves a position up to [`TRANSCODE_SLACK_MS`] later
//! (MPV skips forward), is handed out once and kept for two minutes. A failed
//! lookup is kept for ten seconds, so a program asked for at every step is
//! not asked of Jellyfin at every step.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::jellyfin::{JellyfinClient, JellyfinConfig, JellyfinError, Playback, TranscodeSession};
use crate::library::MediaId;
use crate::player::{PlayerError, Stream, Streams};

/// How many lookups run at once.
const LOOKUP_THREADS: usize = 2;

/// A transcode that starts at `s` serves a start position up to this much
/// after `s`.
pub const TRANSCODE_SLACK_MS: u64 = 10_000;

/// At most this many lookups are kept; past it the oldest go.
const KEPT: usize = 32;

const DIRECT_KEPT: Duration = Duration::from_secs(30 * 60);
const TRANSCODE_KEPT: Duration = Duration::from_secs(2 * 60);
const FAILURE_KEPT: Duration = Duration::from_secs(10);

/// [`JellyfinStreams`] for `config`, with its threads started.
pub fn jellyfin(config: &JellyfinConfig) -> std::io::Result<JellyfinStreams> {
    JellyfinStreams::spawn(JellyfinClient::new(config.clone()), config)
}

/// One program to look up.
struct Ask {
    media: MediaId,
    start_ms: u64,
    /// The viewer is waiting for it.
    urgent: bool,
}

#[derive(Default)]
struct Queue {
    asks: Vec<Ask>,
    closed: bool,
}

impl Queue {
    /// The newest urgent ask, else the oldest prefetch.
    fn next(&mut self) -> Option<Ask> {
        let at = self
            .asks
            .iter()
            .rposition(|ask| ask.urgent)
            .or(if self.asks.is_empty() { None } else { Some(0) })?;
        Some(self.asks.remove(at))
    }
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;

/// A stream that was looked up, and the transcode it starts, if it is one.
struct Looked {
    stream: Stream,
    session: Option<TranscodeSession>,
}

/// What one lookup found.
struct Found {
    media: MediaId,
    start_ms: u64,
    result: Result<Looked, PlayerError>,
    at: Instant,
}

impl Found {
    /// Whether this serves `media` from `start_ms`.
    fn serves(&self, media: &MediaId, start_ms: u64) -> bool {
        let after = start_ms
            .checked_sub(self.start_ms)
            .is_some_and(|after| after <= TRANSCODE_SLACK_MS);
        self.media == *media
            && match &self.result {
                Ok(Looked { session: None, .. }) => true,
                Ok(_) | Err(_) => after,
            }
    }

    fn fresh(&self) -> bool {
        let kept = match &self.result {
            Ok(Looked { session: None, .. }) => DIRECT_KEPT,
            Ok(_) => TRANSCODE_KEPT,
            Err(_) => FAILURE_KEPT,
        };
        self.at.elapsed() < kept
    }
}

/// [`Streams`] from Jellyfin. Lookups run on two threads named
/// `jellyfin-streams`, and transcodes are stopped on one named
/// `jellyfin-stops`; dropping it waits for the stops already asked for, so
/// none is lost at shutdown. See the module documentation for what is kept.
pub struct JellyfinStreams {
    queue: Shared,
    found: Receiver<Found>,
    /// Lookups asked for that have not come back.
    asked: Vec<(MediaId, u64)>,
    kept: Vec<Found>,
    /// The transcodes of the streams handed out.
    sessions: Vec<TranscodeSession>,
    stops: Option<Sender<TranscodeSession>>,
    stopper: Option<JoinHandle<()>>,
}

impl JellyfinStreams {
    /// Starts the threads with `client`, which talks to `config.base_url`.
    pub fn spawn(client: JellyfinClient, config: &JellyfinConfig) -> std::io::Result<Self> {
        let client = Arc::new(client);
        let queue: Shared = Arc::default();
        let (sender, found) = mpsc::channel();
        for _ in 0..LOOKUP_THREADS {
            let (client, queue, sender) = (client.clone(), queue.clone(), sender.clone());
            let base_url = config.base_url.clone();
            let authorization = config.key.authorization_header();
            thread::Builder::new()
                .name("jellyfin-streams".into())
                .spawn(move || {
                    while let Some(ask) = wait_for_ask(&queue) {
                        let result = look_up(&client, &base_url, &authorization, &ask);
                        let found = Found {
                            media: ask.media,
                            start_ms: ask.start_ms,
                            result,
                            at: Instant::now(),
                        };
                        if sender.send(found).is_err() {
                            return;
                        }
                    }
                })?;
        }
        let (stops, stopping) = mpsc::channel::<TranscodeSession>();
        let stopper = thread::Builder::new()
            .name("jellyfin-stops".into())
            .spawn(move || {
                for session in stopping {
                    if let Err(e) = client.stop_transcode(&session) {
                        eprintln!(
                            "surfcult: cannot stop the Jellyfin transcode {}: {e}",
                            session.play_session_id
                        );
                    }
                }
            })?;
        Ok(Self {
            queue,
            found,
            asked: Vec::new(),
            kept: Vec::new(),
            sessions: Vec::new(),
            stops: Some(stops),
            stopper: Some(stopper),
        })
    }

    /// Keeps the lookups that came back.
    fn collect(&mut self) {
        while let Ok(found) = self.found.try_recv() {
            self.keep(found);
        }
        self.kept.retain(Found::fresh);
    }

    fn keep(&mut self, found: Found) {
        self.asked
            .retain(|(media, start)| !(*media == found.media && *start == found.start_ms));
        if self.kept.len() >= KEPT {
            self.kept.remove(0);
        }
        self.kept.push(found);
    }

    fn ready(&self, media: &MediaId, start_ms: u64) -> Option<usize> {
        self.kept
            .iter()
            .rposition(|found| found.serves(media, start_ms) && found.fresh())
    }

    /// Asks for `media` from `start_ms` unless a lookup that may serve it is
    /// running; an urgent ask moves a waiting prefetch to the front.
    fn ask(&mut self, media: &MediaId, start_ms: u64, urgent: bool) {
        let (lock, wake) = &*self.queue;
        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let running = self.asked.iter().any(|(m, s)| {
            m == media
                && start_ms
                    .checked_sub(*s)
                    .is_some_and(|after| after <= TRANSCODE_SLACK_MS)
        });
        if running {
            if urgent && let Some(waiting) = queue.asks.iter_mut().find(|ask| ask.media == *media) {
                waiting.urgent = true;
            }
            return;
        }
        self.asked.push((media.clone(), start_ms));
        queue.asks.push(Ask {
            media: media.clone(),
            start_ms,
            urgent,
        });
        wake.notify_one();
    }

    fn asked_for(&mut self, media: &MediaId, start_ms: u64, urgent: bool) -> bool {
        self.collect();
        if self.ready(media, start_ms).is_some() {
            return true;
        }
        self.ask(media, start_ms, urgent);
        false
    }
}

impl Streams for JellyfinStreams {
    fn prefetch(&mut self, media: &MediaId, start_ms: u64) -> bool {
        self.asked_for(media, start_ms, false)
    }

    fn request(&mut self, media: &MediaId, start_ms: u64) -> bool {
        self.asked_for(media, start_ms, true)
    }

    fn take(&mut self, media: &MediaId, start_ms: u64) -> Result<Stream, PlayerError> {
        self.collect();
        loop {
            if let Some(at) = self.ready(media, start_ms) {
                let found = &self.kept[at];
                return match &found.result {
                    Ok(Looked {
                        stream,
                        session: None,
                    }) => Ok(stream.clone()),
                    Ok(_) | Err(_) => match self.kept.remove(at).result {
                        Ok(looked) => {
                            self.sessions.extend(looked.session);
                            Ok(looked.stream)
                        }
                        Err(e) => Err(e),
                    },
                };
            }
            self.ask(media, start_ms, true);
            match self.found.recv() {
                Ok(found) => self.keep(found),
                Err(_) => {
                    return Err(PlayerError::unreachable(format!(
                        "cannot look up {media}: the lookup threads stopped"
                    )));
                }
            }
        }
    }

    fn stop_all(&mut self) {
        if let Some(stops) = &self.stops {
            for session in self.sessions.drain(..) {
                let _ = stops.send(session);
            }
        }
    }
}

impl Drop for JellyfinStreams {
    fn drop(&mut self) {
        let (lock, wake) = &*self.queue;
        lock.lock().unwrap_or_else(PoisonError::into_inner).closed = true;
        wake.notify_all();
        self.stops = None;
        if let Some(stopper) = self.stopper.take() {
            let _ = stopper.join();
        }
    }
}

/// The next ask, waiting for one; `None` once the streams are dropped.
fn wait_for_ask(queue: &Shared) -> Option<Ask> {
    let (lock, wake) = &**queue;
    let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if queue.closed {
            return None;
        }
        if let Some(ask) = queue.next() {
            return Some(ask);
        }
        queue = wake.wait(queue).unwrap_or_else(PoisonError::into_inner);
    }
}

/// Asks Jellyfin how to play `ask` with [`JellyfinClient::playback`]: the
/// URL, the `Authorization: MediaBrowser Token="..."` header (the key goes
/// nowhere else: not in the URL, MPV's arguments or a log), and where the
/// stream begins. A direct-play file begins at the start of the media, so
/// MPV seeks; a transcode begins at the start position and comes with its
/// session. When Jellyfin does not answer, or answers 502, 503 or 504, the
/// error is [`PlayerError::unreachable`]; any other refusal is about the one
/// item.
fn look_up(
    client: &JellyfinClient,
    base_url: &str,
    authorization: &str,
    ask: &Ask,
) -> Result<Looked, PlayerError> {
    let media = &ask.media;
    let playback = client.playback(media, ask.start_ms).map_err(|e| {
        let message = format!("Jellyfin cannot play {media}: {e}");
        match e {
            // 502 to 504: Jellyfin is starting, or a proxy cannot reach it.
            JellyfinError::Unreachable(_) | JellyfinError::Status(502..=504) => {
                PlayerError::unreachable(message)
            }
            _ => PlayerError::new(message),
        }
    })?;
    let mut stream = Stream::new(playback.url(base_url));
    stream
        .headers
        .push(("Authorization".into(), authorization.to_string()));
    let session = match playback {
        Playback::Transcode { session, .. } => {
            stream.stream_offset_ms = ask.start_ms;
            Some(session)
        }
        Playback::Direct { .. } => None,
    };
    Ok(Looked { stream, session })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::jellyfin::{ApiKey, HttpError, JellyfinHttp};

    const DIRECT_ID: &str = "1e0ff4a8a553696127930e218769b7b7";
    const TRANSCODE_ID: &str = "3282307ad80560f83e46a3022f90087e";
    const KEY: &str = "SENTINEL-KEY-0123456789abcdef";

    /// Answers `PlaybackInfo` with the recorded fixtures, counts the
    /// lookups and records every `DELETE`.
    #[derive(Clone, Default)]
    struct Fake {
        lookups: Arc<AtomicUsize>,
        deleted: Arc<Mutex<Vec<String>>>,
    }

    impl JellyfinHttp for Fake {
        fn get(&self, _: &str, _: &str) -> Result<String, HttpError> {
            Err(HttpError::Unreachable("not in this test".into()))
        }

        fn post_json(&self, path: &str, _: &str, auth: &str) -> Result<String, HttpError> {
            assert_eq!(auth, format!("MediaBrowser Token=\"{KEY}\""));
            self.lookups.fetch_add(1, Ordering::SeqCst);
            let fixture = if path.contains(TRANSCODE_ID) {
                "playback-info-transcode.json"
            } else {
                "playback-info-direct.json"
            };
            let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/jellyfin/");
            Ok(std::fs::read_to_string(format!("{dir}{fixture}")).unwrap())
        }

        fn delete(&self, path: &str, _: &str) -> Result<(), HttpError> {
            self.deleted.lock().unwrap().push(path.to_string());
            Ok(())
        }
    }

    fn config(key: &ApiKey) -> JellyfinConfig {
        JellyfinConfig {
            base_url: "http://jellyfin:8096/".into(),
            key: key.clone(),
            user_id: Some("user".into()),
        }
    }

    fn rig() -> (JellyfinStreams, Fake) {
        let fake = Fake::default();
        let key = ApiKey::new(KEY).unwrap();
        let client = JellyfinClient::with_transport(key.clone(), fake.clone()).with_user_id("user");
        (JellyfinStreams::spawn(client, &config(&key)).unwrap(), fake)
    }

    /// Answers every request with one error.
    struct Failing(HttpError);

    impl JellyfinHttp for Failing {
        fn get(&self, _: &str, _: &str) -> Result<String, HttpError> {
            Err(self.0.clone())
        }

        fn post_json(&self, _: &str, _: &str, _: &str) -> Result<String, HttpError> {
            Err(self.0.clone())
        }

        fn delete(&self, _: &str, _: &str) -> Result<(), HttpError> {
            Err(self.0.clone())
        }
    }

    /// Prefetches until the lookup is ready, for at most five seconds.
    fn wait_ready(streams: &mut JellyfinStreams, media: &MediaId, start_ms: u64) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !streams.prefetch(media, start_ms) {
            assert!(Instant::now() < deadline, "the lookup never finished");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn no_answer_or_a_gateway_error_is_unreachable_and_other_refusals_are_not() {
        let cases = [
            (HttpError::Unreachable("connection refused".into()), true),
            (HttpError::Status(503), true),
            (HttpError::Status(500), false),
            (HttpError::Status(404), false),
        ];
        for (error, unreachable) in cases {
            let key = ApiKey::new(KEY).unwrap();
            let client = JellyfinClient::with_transport(key.clone(), Failing(error.clone()))
                .with_user_id("user");
            let mut streams = JellyfinStreams::spawn(client, &config(&key)).unwrap();
            let refused = streams.take(&MediaId::new(DIRECT_ID), 0).unwrap_err();
            assert_eq!(refused.is_unreachable(), unreachable, "{error:?}");
        }
    }

    #[test]
    fn a_direct_stream_carries_the_key_only_in_its_header_and_begins_at_zero() {
        let (mut streams, fake) = rig();
        let stream = streams.take(&MediaId::new(DIRECT_ID), 600_000).unwrap();
        assert!(stream.url.starts_with("http://jellyfin:8096/Videos/"));
        assert!(!stream.url.contains(KEY));
        assert_eq!(
            stream.headers,
            [(
                "Authorization".to_string(),
                format!("MediaBrowser Token=\"{KEY}\"")
            )]
        );
        assert_eq!(stream.stream_offset_ms, 0);
        assert!(!format!("{stream:?}").contains(KEY));
        streams.stop_all();
        drop(streams);
        assert!(fake.deleted.lock().unwrap().is_empty());
    }

    #[test]
    fn a_prefetched_direct_stream_serves_any_start_without_another_lookup() {
        let (mut streams, fake) = rig();
        let media = MediaId::new(DIRECT_ID);
        assert!(!streams.prefetch(&media, 0));
        wait_ready(&mut streams, &media, 0);
        assert!(streams.request(&media, 1_800_000));
        let first = streams.take(&media, 1_800_000).unwrap();
        let again = streams.take(&media, 60_000).unwrap();
        assert_eq!(first, again);
        assert_eq!(fake.lookups.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_transcode_begins_at_its_start_serves_a_little_later_once_and_is_stopped_once() {
        let (mut streams, fake) = rig();
        let media = MediaId::new(TRANSCODE_ID);
        wait_ready(&mut streams, &media, 600_000);
        // A later start within the slack is served by the same transcode.
        let stream = streams.take(&media, 605_000).unwrap();
        assert!(stream.url.contains("/stream.ts?"));
        assert!(!stream.url.contains(KEY));
        assert_eq!(stream.stream_offset_ms, 600_000);
        assert_eq!(fake.lookups.load(Ordering::SeqCst), 1);
        // It was handed out: a second take looks up again.
        assert!(!streams.prefetch(&media, 605_000));
        streams.stop_all();
        streams.stop_all();
        // Dropping waits for the stops in progress.
        drop(streams);
        let deleted = fake.deleted.lock().unwrap().clone();
        assert_eq!(deleted.len(), 1);
        assert!(deleted[0].starts_with("/Videos/ActiveEncodings?DeviceId=surfcult&PlaySessionId="));
    }

    #[test]
    fn a_start_before_a_transcode_or_past_its_slack_is_not_served_by_it() {
        let (mut streams, _) = rig();
        let media = MediaId::new(TRANSCODE_ID);
        wait_ready(&mut streams, &media, 600_000);
        assert!(!streams.prefetch(&media, 599_000));
        assert!(!streams.prefetch(&media, 600_000 + TRANSCODE_SLACK_MS + 1));
        assert!(streams.prefetch(&media, 600_000 + TRANSCODE_SLACK_MS));
    }

    #[test]
    fn an_urgent_ask_goes_before_waiting_prefetches() {
        let mut queue = Queue::default();
        for (id, urgent) in [("a", false), ("b", true), ("c", false), ("d", true)] {
            queue.asks.push(Ask {
                media: MediaId::new(id),
                start_ms: 0,
                urgent,
            });
        }
        let order: Vec<String> = std::iter::from_fn(|| queue.next())
            .map(|ask| ask.media.to_string())
            .collect();
        assert_eq!(order, ["d", "b", "a", "c"]);
    }
}
