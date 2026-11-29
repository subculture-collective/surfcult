//! The web admin: one page in the Cable Grid design
//! (`docs/design/cable-grid.md#web-admin`), compiled into the binary, and
//! the `/guide` read it draws its guide from.
//!
//! The page, its script, its stylesheet, the fonts and the mark hold no
//! data, so they are served without the bearer token. The page asks for the
//! token when a read answers `401` and sends it with every read; `/guide`,
//! like the other reads, needs it. Each file has a strong `ETag`, so a
//! browser that has this build's copy gets `304` and no body.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};

use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use super::{ApiError, AppState, read_store};
use crate::config::Config;
use crate::guide::{self, Window};
use crate::library::{Collection, ItemQuery, MediaId, MediaItem, MediaKind};
use crate::library::{MediaSource, Plays, SourceError};
use crate::overlay::cell_title;
use crate::store::{Store, StoreError};

/// The guide window when a request gives no `to`: three hours.
pub const DEFAULT_GUIDE_MS: i64 = 3 * 60 * 60 * 1000;
/// The longest guide window one request may ask for: a day.
pub const MAX_GUIDE_MS: i64 = 24 * 60 * 60 * 1000;

const INDEX: &[u8] = include_bytes!("../../assets/web/index.html");
const SCRIPT: &[u8] = include_bytes!("../../assets/web/admin.js");
const STYLE: &[u8] = include_bytes!("../../assets/web/admin.css");
const MARK: &[u8] = include_bytes!("../../assets/brand/mark.svg");
const FAVICON: &[u8] = include_bytes!("../../assets/brand/favicon.svg");
const ARCHIVO: &[u8] = include_bytes!("../../assets/fonts/ArchivoNarrow-Bold.ttf");
const VCR: &[u8] = include_bytes!("../../assets/fonts/VCR_OSD_MONO_1.001.ttf");

/// The page and what it loads, none of it behind the token.
pub(super) fn pages() -> Router<AppState> {
    Router::new()
        .route("/", asset("text/html; charset=utf-8", INDEX))
        .route("/admin.js", asset("text/javascript; charset=utf-8", SCRIPT))
        .route("/admin.css", asset("text/css; charset=utf-8", STYLE))
        .route("/mark.svg", asset("image/svg+xml", MARK))
        .route("/favicon.svg", asset("image/svg+xml", FAVICON))
        .route("/fonts/archivo-narrow-bold.ttf", asset("font/ttf", ARCHIVO))
        .route("/fonts/vcr-osd-mono.ttf", asset("font/ttf", VCR))
}

/// The route to one compiled-in file. Its `ETag` is worked out here, once,
/// not at each request.
fn asset(content_type: &'static str, body: &'static [u8]) -> MethodRouter<AppState> {
    let tag = etag(body);
    get(move |request: HeaderMap| {
        std::future::ready(file(&request, content_type, tag.clone(), body))
    })
}

/// A strong `ETag`: a hash of the bytes, so it changes when a build changes
/// the file.
fn etag(body: &[u8]) -> HeaderValue {
    let mut hasher = DefaultHasher::new();
    hasher.write(body);
    HeaderValue::from_str(&format!("\"{:016x}\"", hasher.finish()))
        .expect("quoted hex is a valid header value")
}

/// The file, or `304` without it when the browser has these bytes already.
fn file(
    request: &HeaderMap,
    content_type: &'static str,
    tag: HeaderValue,
    body: &'static [u8],
) -> Response {
    let cached = has_copy(request, &tag);
    let headers = [
        (header::ETAG, tag),
        // A new build changes these files; the browser checks each time.
        (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
    ];
    if cached {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    // The static bytes are the response body as they are, with no copy.
    (headers, [(header::CONTENT_TYPE, content_type)], body).into_response()
}

/// Whether `If-None-Match` names `tag`, or any copy (`*`). The comparison is
/// weak, as HTTP asks for this header: a proxy that compresses an answer
/// sends its tag back as `W/"..."`.
fn has_copy(request: &HeaderMap, tag: &HeaderValue) -> bool {
    request
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|named| {
            named == "*" || named.strip_prefix("W/").unwrap_or(named).as_bytes() == tag.as_bytes()
        })
}

#[derive(Debug, Deserialize)]
pub(super) struct GuideQuery {
    from: Option<i64>,
    to: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct GuideBody {
    pub(super) from_ms: i64,
    pub(super) to_ms: i64,
    pub(super) now_ms: i64,
    /// The TV's time zone, an IANA name such as `America/Chicago`, so the
    /// page shows the times the TV shows.
    pub(super) timezone: String,
    pub(super) channels: Vec<GuideChannel>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct GuideChannel {
    pub(super) number: u32,
    pub(super) name: String,
    pub(super) cells: Vec<GuideCellBody>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct GuideCellBody {
    pub(super) start_ms: i64,
    pub(super) end_ms: i64,
    /// `Series: Episode` for an episode, the main artists of a music
    /// channel's hour, or `UNKNOWN PROGRAM`.
    pub(super) title: String,
    pub(super) movie: bool,
    pub(super) genres: Vec<String>,
}

/// Every channel's programs overlapping `[from, to)`, with titles: the
/// guide's cells, so a program cut by breaks is one cell, breaks are left
/// out and a music channel's songs are hour blocks. `from` defaults to now and `to` to three hours after it; the window
/// may be at most a day.
pub(super) async fn guide(
    State(state): State<AppState>,
    query: Result<Query<GuideQuery>, QueryRejection>,
) -> Result<Json<GuideBody>, ApiError> {
    let Query(query) =
        query.map_err(|rejection| ApiError::new(StatusCode::BAD_REQUEST, rejection.body_text()))?;
    let now_ms = (state.now)();
    let from_ms = query.from.unwrap_or(now_ms);
    let to_ms = query
        .to
        .unwrap_or_else(|| from_ms.saturating_add(DEFAULT_GUIDE_MS));
    if to_ms
        .checked_sub(from_ms)
        .is_none_or(|window| window <= 0 || window > MAX_GUIDE_MS)
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "`to` must be after `from`, and at most a day after it",
        ));
    }
    let config = state.config();
    let channels: Vec<(u32, String)> = config
        .channels
        .iter()
        .map(|c| (c.number, c.name.clone()))
        .collect();
    let window = Window { from_ms, to_ms };
    let rows = read_store(&state, move |store| {
        titled_rows(store, store, &config, window)
    })
    .await
    .map_err(|message| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, message))?;
    let channels = channels
        .into_iter()
        .map(|(number, name)| GuideChannel {
            number,
            name,
            cells: rows
                .iter()
                .find(|(n, _)| *n == number)
                .map(|(_, cells)| cells.clone())
                .unwrap_or_default(),
        })
        .collect();
    Ok(Json(GuideBody {
        from_ms,
        to_ms,
        now_ms,
        timezone: state.config().timezone.name().to_string(),
        channels,
    }))
}

/// Each channel's number and titled cells for `window`, reading each item
/// from `media` once however often it is on.
pub(super) fn titled_rows(
    store: &Store,
    media: &impl MediaSource,
    config: &Config,
    window: Window,
) -> Result<Vec<(u32, Vec<GuideCellBody>)>, StoreError> {
    let media = ResolveOnce::new(media);
    let all: Vec<_> = config.channels.iter().collect();
    let rows = guide::listings(store, &media, &all, config.timezone, window)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let cells = row
                .cells
                .iter()
                .map(|cell| GuideCellBody {
                    start_ms: cell.start_ms,
                    end_ms: cell.end_ms,
                    title: cell_title(cell, &media),
                    movie: media
                        .resolve(&cell.media_id)
                        .is_ok_and(|item| item.kind == MediaKind::Movie),
                    genres: cell.genres.clone(),
                })
                .collect();
            (row.channel, cells)
        })
        .collect())
}

/// A [`MediaSource`] that keeps each [`resolve`](MediaSource::resolve) answer
/// for as long as it lives, one request. The guide asks for an item several
/// times (its genres, its title, whether it is a film), a program can be on
/// many times, and each read from the library cache is four queries on the
/// connection every other store read waits for.
pub(super) struct ResolveOnce<'a, M> {
    media: &'a M,
    items: RefCell<HashMap<MediaId, Result<MediaItem, SourceError>>>,
}

impl<'a, M: MediaSource> ResolveOnce<'a, M> {
    pub(super) fn new(media: &'a M) -> Self {
        Self {
            media,
            items: RefCell::default(),
        }
    }
}

impl<M: MediaSource> MediaSource for ResolveOnce<'_, M> {
    fn list_items(&self) -> Result<Vec<MediaItem>, SourceError> {
        self.media.list_items()
    }

    fn resolve(&self, id: &MediaId) -> Result<MediaItem, SourceError> {
        if let Some(item) = self.items.borrow().get(id) {
            return item.clone();
        }
        let item = self.media.resolve(id);
        self.items.borrow_mut().insert(id.clone(), item.clone());
        item
    }

    fn list_collections(&self) -> Result<Vec<Collection>, SourceError> {
        self.media.list_collections()
    }

    fn query_items(&self, query: &ItemQuery<'_>) -> Result<Vec<MediaItem>, SourceError> {
        self.media.query_items(query)
    }

    fn series_episodes(&self, plays: Plays, name: &str) -> Result<Vec<MediaItem>, SourceError> {
        self.media.series_episodes(plays, name)
    }
}
