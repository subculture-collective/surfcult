use std::path::Path;
use std::time::{Duration, Instant};

use super::*;

#[test]
fn lines_say_where_the_feed_is() {
    assert_eq!(
        parse_line("[cli][info] Waiting for streams, retrying every 60.0 second(s)"),
        Some(Feed::Offline)
    );
    assert_eq!(
        parse_line("[cli][info]  http://127.0.0.1:39011/"),
        Some(Feed::Live(Stream::new("http://127.0.0.1:39011/")))
    );
    assert_eq!(
        parse_line("error: No playable streams found on this URL: https://twitch.tv/x"),
        Some(Feed::Failed(
            "No playable streams found on this URL: https://twitch.tv/x".into()
        ))
    );
    assert_eq!(
        parse_line("[cli][info] Found matching plugin twitch for URL https://twitch.tv/x"),
        None
    );
    assert_eq!(
        parse_line("[cli][info] Starting server, access with one of:"),
        None
    );
}

#[test]
fn a_line_may_report_an_ad_break() {
    assert_eq!(
        parse_break("[plugins.twitch][info] Detected advertisement break of 90 seconds"),
        Some(90)
    );
    assert_eq!(
        parse_break("[plugins.twitch][info] Detected advertisement break of 1 second"),
        Some(1)
    );
    assert_eq!(
        parse_break("[plugins.twitch][info] Will skip ad segments"),
        None
    );
}

#[test]
fn the_arguments_serve_the_stream_on_a_local_port() {
    assert_eq!(
        arguments("https://twitch.tv/x", "720p,best").join(" "),
        "--player-external-http --player-external-http-interface 127.0.0.1 \
         --player-external-http-port 0 --twitch-disable-ads --hls-live-edge 2 \
         --retry-streams 60 https://twitch.tv/x 720p,best"
    );
}

/// A script in `dir` that stands in for streamlink: it writes its arguments
/// to `args`, then runs `body`.
fn script(dir: &Path, body: &str) -> String {
    let path = dir.join("streamlink");
    let args = dir.join("args");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n{body}\n",
            args.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_str().unwrap().to_string()
}

/// Polls `feeds` until it leaves [`Feed::Starting`], for at most 5 seconds.
fn settled(feeds: &mut StreamlinkFeeds) -> Feed {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let feed = feeds.poll();
        if feed != Feed::Starting || Instant::now() > until {
            return feed;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_live_channel_is_served_until_the_feed_stops() {
    let dir = tempfile::tempdir().unwrap();
    let binary = script(
        dir.path(),
        "echo '[cli][info] Starting server, access with one of:'\n\
         echo '[cli][info]  http://127.0.0.1:39011/'\n\
         echo '[plugins.twitch][info] Detected advertisement break of 30 seconds'\n\
         exec sleep 30",
    );
    let mut feeds = StreamlinkFeeds::new(binary);

    feeds.watch(40, "https://twitch.tv/x", "best");
    assert_eq!(
        settled(&mut feeds),
        Feed::Live(Stream::new("http://127.0.0.1:39011/"))
    );
    let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
    assert!(args.ends_with("60\nhttps://twitch.tv/x\nbest\n"), "{args}");

    // The break comes on the line after the URL.
    let until = Instant::now() + Duration::from_secs(5);
    let mut ad_break = feeds.take_break();
    while ad_break.is_none() && Instant::now() < until {
        thread::sleep(Duration::from_millis(10));
        ad_break = feeds.take_break();
    }
    assert_eq!(ad_break, Some(30));
    assert_eq!(feeds.take_break(), None);

    // Watching the same channel again keeps the process.
    feeds.watch(40, "https://twitch.tv/x", "best");
    assert!(matches!(feeds.poll(), Feed::Live(_)));

    let started = Instant::now();
    feeds.stop();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(feeds.poll(), Feed::Failed(_)));
}

#[test]
fn an_offline_channel_waits_and_an_error_or_exit_fails() {
    let dir = tempfile::tempdir().unwrap();
    let offline = script(
        dir.path(),
        "echo '[cli][info] Waiting for streams, retrying every 60.0 second(s)'\nexec sleep 30",
    );
    let mut feeds = StreamlinkFeeds::new(offline);
    feeds.watch(40, "https://twitch.tv/x", "best");
    assert_eq!(settled(&mut feeds), Feed::Offline);
    feeds.stop();

    let dir = tempfile::tempdir().unwrap();
    let error = script(dir.path(), "echo 'error: Unable to open URL' >&2\nexit 1");
    let mut feeds = StreamlinkFeeds::new(error);
    feeds.watch(41, "https://twitch.tv/y", "best");
    assert_eq!(
        settled(&mut feeds),
        Feed::Failed("Unable to open URL".into())
    );

    let dir = tempfile::tempdir().unwrap();
    let exits = script(dir.path(), "exit 0");
    let mut feeds = StreamlinkFeeds::new(exits);
    feeds.watch(42, "https://twitch.tv/z", "best");
    assert_eq!(
        settled(&mut feeds),
        Feed::Failed("streamlink exited".into())
    );
}

#[test]
fn a_missing_streamlink_fails_the_feed() {
    let mut feeds = StreamlinkFeeds::new("/nonexistent/streamlink");
    feeds.watch(40, "https://twitch.tv/x", "best");
    match feeds.poll() {
        Feed::Failed(why) => assert!(
            why.starts_with("cannot start /nonexistent/streamlink"),
            "{why}"
        ),
        other => panic!("expected a failure, got {other:?}"),
    }
}
