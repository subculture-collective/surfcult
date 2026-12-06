//! A Twitch channel's past broadcasts, for a live channel with
//! `offline = "vods"` to play while the stream is offline.
//!
//! [`VodWorker`] lists the channel's recent archives with one query to
//! Twitch's GraphQL endpoint, the one its web player and streamlink use,
//! and keeps the list for half an hour. It resolves the one asked for with
//! `streamlink --stream-url https://www.twitch.tv/videos/<id> <quality>`,
//! which prints an HLS URL the player opens itself. Both run on the
//! worker's thread, so the loop never waits.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::player::Stream;

/// How many of the most recent archives are played, newest first.
pub const VODS_KEPT: usize = 10;

/// How long a channel's list of archives is kept before it is asked again.
const LIST_KEPT: Duration = Duration::from_secs(30 * 60);

const GQL_URL: &str = "https://gql.twitch.tv/gql";
/// The public client ID of Twitch's web player, which streamlink uses too.
const GQL_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TIMEOUT: Duration = Duration::from_secs(15);

/// A past broadcast ready to play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vod {
    pub stream: Stream,
    pub title: String,
}

/// The answer to [`LiveVods::want`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VodAnswer {
    pub channel: u32,
    pub index: usize,
    /// `None` when the channel has no archive at `index`, or it could not
    /// be listed or resolved.
    pub vod: Option<Vod>,
}

/// Past broadcasts as the TV asks for them.
pub trait LiveVods {
    /// Asks for the `index`-th most recent archive of Twitch channel
    /// `login`, for `channel`, resolved at `quality`.
    fn want(&mut self, channel: u32, login: &str, quality: &str, index: usize);

    /// An answer that has come in, if any.
    fn take(&mut self) -> Option<VodAnswer>;
}

/// The Twitch login a channel URL such as `https://www.twitch.tv/lofigirl`
/// names, or `None` for any other URL.
pub fn twitch_login(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let rest = rest
        .strip_prefix("www.")
        .or_else(|| rest.strip_prefix("m."))
        .unwrap_or(rest);
    let login = rest.strip_prefix("twitch.tv/")?.trim_end_matches('/');
    let valid = !login.is_empty()
        && login.len() <= 25
        && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then_some(login)
}

/// [`LiveVods`] with nothing to play, for a TV without a worker.
pub struct NoVods;

impl LiveVods for NoVods {
    fn want(&mut self, _channel: u32, _login: &str, _quality: &str, _index: usize) {}

    fn take(&mut self) -> Option<VodAnswer> {
        None
    }
}

struct Request {
    channel: u32,
    login: String,
    quality: String,
    index: usize,
}

/// [`LiveVods`] that lists and resolves archives on its own thread. The
/// thread ends when the worker is dropped, after the request it is on.
pub struct VodWorker {
    requests: Sender<Request>,
    answers: Receiver<VodAnswer>,
}

impl VodWorker {
    /// Starts the worker, which resolves archives with streamlink `binary`.
    pub fn start(binary: String) -> Self {
        let (requests, received) = mpsc::channel::<Request>();
        let (answer, answers) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("surfcult-live-vods".into())
            .spawn(move || {
                let agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(TIMEOUT))
                    .build()
                    .into();
                let mut lists: HashMap<String, (Instant, Vec<(String, String)>)> = HashMap::new();
                for request in received {
                    let kept = lists
                        .get(&request.login)
                        .filter(|(at, _)| at.elapsed() < LIST_KEPT)
                        .map(|(_, list)| list.clone());
                    let list = match kept {
                        Some(list) => list,
                        None => match archives(&agent, &request.login) {
                            Ok(list) => {
                                lists.insert(request.login.clone(), (Instant::now(), list.clone()));
                                list
                            }
                            Err(e) => {
                                eprintln!(
                                    "surfcult: cannot list {}'s past broadcasts: {e}",
                                    request.login
                                );
                                Vec::new()
                            }
                        },
                    };
                    let vod = list.get(request.index).and_then(|(id, title)| {
                        resolve(&binary, id, &request.quality).map(|stream| Vod {
                            stream,
                            title: title.clone(),
                        })
                    });
                    let sent = answer.send(VodAnswer {
                        channel: request.channel,
                        index: request.index,
                        vod,
                    });
                    if sent.is_err() {
                        return;
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!("surfcult: cannot start the past broadcasts thread: {e}");
        }
        Self { requests, answers }
    }
}

impl LiveVods for VodWorker {
    fn want(&mut self, channel: u32, login: &str, quality: &str, index: usize) {
        // A send fails only when the thread is gone; nothing more to do then.
        let _ = self.requests.send(Request {
            channel,
            login: login.to_string(),
            quality: quality.to_string(),
            index,
        });
    }

    fn take(&mut self) -> Option<VodAnswer> {
        self.answers.try_recv().ok()
    }
}

/// `login`'s most recent finished archives as IDs and titles, newest first.
fn archives(agent: &ureq::Agent, login: &str) -> Result<Vec<(String, String)>, String> {
    let query = json!({
        "query": format!(
            "query($login: String!) {{ user(login: $login) {{ videos(first: {VODS_KEPT}, \
             type: ARCHIVE, sort: TIME) {{ edges {{ node {{ id title status }} }} }} }} }}"
        ),
        "variables": { "login": login },
    });
    let mut response = agent
        .post(GQL_URL)
        .header("Client-ID", GQL_CLIENT_ID)
        .header("Content-Type", "application/json")
        .send(query.to_string())
        .map_err(|e| e.to_string())?;
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    parse_archives(&body)
}

/// The finished archives in a GraphQL answer.
fn parse_archives(body: &str) -> Result<Vec<(String, String)>, String> {
    let value: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let user = value
        .pointer("/data/user")
        .ok_or_else(|| "an answer without data".to_string())?;
    let edges = user
        .pointer("/videos/edges")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    Ok(edges
        .iter()
        .filter_map(|edge| {
            let node = edge.get("node")?;
            // A broadcast still recording is the stream itself.
            if node.get("status").and_then(Value::as_str) != Some("RECORDED") {
                return None;
            }
            let id = node.get("id")?.as_str()?;
            let title = node.get("title").and_then(Value::as_str).unwrap_or("");
            id.chars()
                .all(|c| c.is_ascii_digit())
                .then(|| (id.to_string(), super::status::drawable(title)))
        })
        .collect())
}

/// The HLS URL of archive `id` at `quality`, from streamlink.
fn resolve(binary: &str, id: &str, quality: &str) -> Option<Stream> {
    let output = Command::new(binary)
        .args([
            "--stream-url",
            &format!("https://www.twitch.tv/videos/{id}"),
            quality,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if output.status.success() && url.starts_with("https://") && !url.contains(char::is_whitespace)
    {
        Some(Stream::new(url))
    } else {
        eprintln!("surfcult: cannot open past broadcast {id}");
        None
    }
}

/// [`LiveVods`] for tests: answers are what [`FakeVods::answer`] queued,
/// and requests are recorded. Clones share their state.
#[derive(Clone, Default)]
pub struct FakeVods {
    state: std::sync::Arc<std::sync::Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    wanted: Vec<(u32, String, usize)>,
    answers: std::collections::VecDeque<VodAnswer>,
}

impl FakeVods {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues `answer` for the next [`LiveVods::take`].
    pub fn answer(&self, answer: VodAnswer) {
        self.state.lock().unwrap().answers.push_back(answer);
    }

    /// The requests since the last call, as channel, login and index.
    pub fn take_wanted(&self) -> Vec<(u32, String, usize)> {
        std::mem::take(&mut self.state.lock().unwrap().wanted)
    }
}

impl LiveVods for FakeVods {
    fn want(&mut self, channel: u32, login: &str, _quality: &str, index: usize) {
        self.state
            .lock()
            .unwrap()
            .wanted
            .push((channel, login.to_string(), index));
    }

    fn take(&mut self) -> Option<VodAnswer> {
        self.state.lock().unwrap().answers.pop_front()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_twitch_channel_url_names_its_login() {
        assert_eq!(twitch_login("https://twitch.tv/lofigirl"), Some("lofigirl"));
        assert_eq!(twitch_login("https://www.twitch.tv/Tfue/"), Some("Tfue"));
        assert_eq!(twitch_login("https://m.twitch.tv/eslcs"), Some("eslcs"));
        for other in [
            "https://twitch.tv/",
            "https://twitch.tv/videos/123",
            "https://youtube.com/@x/live",
            "https://twitch.tv.evil/x",
        ] {
            assert_eq!(twitch_login(other), None, "{other}");
        }
    }

    #[test]
    fn the_answer_lists_finished_archives_newest_first() {
        let body = r#"{"data":{"user":{"videos":{"edges":[
            {"node":{"id":"3","title":"Now","status":"RECORDING"}},
            {"node":{"id":"2","title":"Last night 🎮","status":"RECORDED"}},
            {"node":{"id":"1","title":null,"status":"RECORDED"}}]}}}}"#;
        assert_eq!(
            parse_archives(body),
            Ok(vec![
                ("2".into(), "Last night".into()),
                ("1".into(), String::new())
            ])
        );
        assert_eq!(parse_archives(r#"{"data":{"user":null}}"#), Ok(vec![]));
        assert!(parse_archives(r#"{"errors":[]}"#).is_err());
        assert!(parse_archives("not json").is_err());
    }
}
