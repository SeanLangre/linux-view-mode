//! SVT Play mode (see `docs/README-svt.md`): Swedish public television's catalogue and live
//! channels, read from the same public GraphQL API svtplay.se itself uses, and played in the
//! CouchTube window (`/svt.html`, hls.js). Nothing needs registering or signing in.
//!
//! What this means in practice:
//! * It is not a documented API. SVT may change it; field names were checked on 2026-12-11.
//! * Most programmes are only available in Sweden (`geoBlockedSweden`). Outside Sweden their
//!   streams are missing and the player says so.
//! * There are no SVT profiles: one resume list is kept for the whole box.
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::{JsonRejection, QueryRejection}},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;

use crate::{
    api::{ApiError, AppState, internal},
    gql::quote,
    helix::{Cache, curl, valid_url},
};

const DEFAULT_GRAPHQL: &str = "https://api.svt.se/contento/graphql";
const DEFAULT_VIDEO_API: &str = "https://api.svt.se/video";
const IMAGE_BASE: &str = "https://www.svtstatic.se/image/wide/600";
const TTL_PAGES: Duration = Duration::from_secs(600);
const TTL_LIVE: Duration = Duration::from_secs(60);
/// Cards per row on the start and category pages.
const ROW_SIZE: u32 = 24;
/// Where this box is, and SVT's local news programme for it (Lokala Nyheter Väst). SVT keeps a
/// region only for signed-in accounts, so it is set here; other regions' ids: search "Lokala nyheter".
const LOCATION: &str = "Göteborg";
const LOCAL_NEWS: &str = "eoVPLV6";

const TEASER: &str = "heading subHeading durationFormatted liveNow images{wide{id changed}} item{ __typename id videoSvtId name }";
const START: &str = "query{ startForSvtPlay { selections { id name selectionType items(maxSize:ROWS){ TEASER } } } }";
const SEARCH: &str = "query($q:String!){ searchPage(query:$q) { flat { hits { teaser { TEASER } } } } }";
const TITLE: &str = "query($id:String!){ listables(ids:[$id]) { __typename id name shortDescription longDescription associatedContent { id name items { TEASER } } } }";
const CATEGORIES: &str = "query{ mainCategories { categories { id heading image{id changed} } } }";
const CATEGORY: &str = "query($id:String!){ categoryPage(id:$id) { heading flat { id name items(maxSize:ROWS){ TEASER } } } }";
const CHANNELS: &str = "query{ channels { channels { id name running { name subHeading start end image{id changed} } } } }";

struct Inner {
    graphql: String,
    video_api: String,
    /// One SVT request at a time, like the Twitch and yt-dlp paths.
    gate: Mutex<()>,
    cache: Cache,
}

#[derive(Clone)]
pub struct Svt(Arc<Inner>);

/// One card on a screen. `kind` says what Enter does: `video` plays `id` (an SVT video id),
/// `title` opens a programme's page, `category` a category page, `channel` plays a live channel.
#[derive(Serialize, Debug, PartialEq, Clone)]
pub struct Card {
    pub kind: &'static str,
    pub id: String,
    pub title: String,
    pub meta: String,
    pub art: String,
    pub length: Option<String>,
    pub live: bool,
    /// Where an unfinished video stopped (seconds); set from the local resume list.
    pub resume: Option<f64>,
    pub completed: bool,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Section {
    pub id: String,
    pub title: String,
    pub cards: Vec<Card>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Screen {
    pub title: String,
    pub description: String,
    pub sections: Vec<Section>,
}

/// What the player page needs: HLS addresses in the order to try, or why there are none.
#[derive(Serialize, Debug, PartialEq)]
pub struct Playable {
    pub title: String,
    pub live: bool,
    pub duration: Option<f64>,
    pub streams: Vec<String>,
    pub error: Option<String>,
    /// Why there is no stream, for the backend's message: -4 only in Sweden, -6 copy-protected,
    /// -7 none right now (not yet published, or expired).
    pub code: Option<i64>,
}

/// SVT video and programme ids are short letters and digits (`eyBd9aj`), sometimes with dashes
/// (`1414831-013`); category ids are lowercase slugs.
pub fn is_id(id: &str) -> bool {
    (3..=40).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Live channels: `ch-svt1`, `ch-barnkanalen`, …
pub fn is_channel(id: &str) -> bool {
    id.len() <= 40 && id.strip_prefix("ch-").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
}

impl Svt {
    pub fn from_env() -> Self {
        let url = |name: &str, default: &str| std::env::var(name).ok().filter(|v| valid_url(v)).unwrap_or_else(|| default.to_owned());
        Self(Arc::new(Inner {
            graphql: url("COUCHTUBE_SVT_GRAPHQL_URL", DEFAULT_GRAPHQL),
            video_api: url("COUCHTUBE_SVT_VIDEO_URL", DEFAULT_VIDEO_API),
            gate: Mutex::new(()),
            cache: Cache::new(),
        }))
    }

    /// Runs one GraphQL query (user text only travels in `variables`) and returns its `data`.
    async fn query(&self, query: &str, variables: Value, ttl: Duration, refresh: bool) -> Result<Value> {
        let query = query.replace("TEASER", TEASER).replace("ROWS", &ROW_SIZE.to_string());
        let body = json!({ "query": query, "variables": variables }).to_string();
        if !refresh && let Some(hit) = self.0.cache.get(&body, ttl) {
            return Ok(hit);
        }
        let _gate = self.0.gate.lock().await;
        let config = format!(
            "silent\nshow-error\nmax-time = 15\nurl = \"{}\"\nrequest = \"POST\"\nheader = \"Content-Type: application/json\"\ndata = \"{}\"\nwrite-out = \"\\n%{{http_code}}\"\n",
            self.0.graphql,
            quote(&body)
        );
        let (status, text) = curl(config).await?;
        if status != 200 {
            bail!("SVT answered HTTP {status}");
        }
        let answer: Value = serde_json::from_str(&text).context("SVT sent something that is not JSON")?;
        if answer["data"].is_null() || answer["errors"].is_array() && answer["data"].as_object().is_none_or(|o| o.values().all(Value::is_null)) {
            bail!("SVT refused the query: {}", answer["errors"][0]["message"].as_str().unwrap_or("no data"));
        }
        let data = answer["data"].clone();
        self.0.cache.put(body, data.clone());
        Ok(data)
    }

    /// The start page: SVT's own rows (recommended, new, popular, …), without the personal ones
    /// that need an SVT account.
    pub async fn start(&self, refresh: bool) -> Result<Screen> {
        let data = self.query(START, json!({}), TTL_PAGES, refresh).await?;
        let sections = list(&data["startForSvtPlay"]["selections"])
            .iter()
            .filter(|s| !matches!(s["selectionType"].as_str(), Some("keepWatching" | "favorites" | "personalRecommendations")))
            .filter_map(section)
            .collect();
        Ok(Screen { title: "SVT Play".into(), description: String::new(), sections })
    }

    pub async fn search(&self, text: &str, refresh: bool) -> Result<Screen> {
        let data = self.query(SEARCH, json!({ "q": text }), TTL_PAGES, refresh).await?;
        let cards = list(&data["searchPage"]["flat"]["hits"]).iter().filter_map(|hit| card(&hit["teaser"])).collect();
        Ok(Screen { title: format!("Search: {text}"), description: String::new(), sections: vec![Section { id: "hits".into(), title: String::new(), cards }] })
    }

    /// A programme's page: its seasons, clips and extras, one section each.
    pub async fn title(&self, id: &str, refresh: bool) -> Result<Option<Screen>> {
        let data = self.query(TITLE, json!({ "id": id }), TTL_PAGES, refresh).await?;
        let Some(item) = list(&data["listables"]).first() else { return Ok(None) };
        let description = [text(item, "longDescription"), text(item, "shortDescription")].into_iter().find(|d| !d.is_empty()).unwrap_or_default();
        let sections = list(&item["associatedContent"]).iter().filter_map(section).collect();
        Ok(Some(Screen { title: text(item, "name"), description, sections }))
    }

    /// The newest local news broadcasts for `LOCATION`, as one row.
    async fn local_news(&self, refresh: bool) -> Result<Option<Section>> {
        let data = self.query(TITLE, json!({ "id": LOCAL_NEWS }), TTL_PAGES, refresh).await?;
        Ok(list(&data["listables"]).first().and_then(local_news))
    }

    pub async fn categories(&self, refresh: bool) -> Result<Screen> {
        let data = self.query(CATEGORIES, json!({}), TTL_PAGES, refresh).await?;
        let cards = list(&data["mainCategories"]["categories"])
            .iter()
            .filter(|c| is_id(&text(c, "id")))
            .map(|c| Card { kind: "category", id: text(c, "id"), title: text(c, "heading"), art: image(&c["image"]), ..blank() })
            .collect();
        Ok(Screen { title: "Categories".into(), description: String::new(), sections: vec![Section { id: "categories".into(), title: String::new(), cards }] })
    }

    pub async fn category(&self, id: &str, refresh: bool) -> Result<Option<Screen>> {
        let data = self.query(CATEGORY, json!({ "id": id }), TTL_PAGES, refresh).await?;
        let page = &data["categoryPage"];
        if !page.is_object() {
            return Ok(None);
        }
        let sections = list(&page["flat"]).iter().filter_map(section).collect();
        Ok(Some(Screen { title: text(page, "heading"), description: String::new(), sections }))
    }

    /// The live channels and what each is showing now.
    pub async fn channels(&self, refresh: bool) -> Result<Screen> {
        let data = self.query(CHANNELS, json!({}), TTL_LIVE, refresh).await?;
        let cards = list(&data["channels"]["channels"])
            .iter()
            .filter(|c| is_channel(&text(c, "id")))
            .map(|c| {
                let running = &c["running"];
                let on = [text(running, "name"), clock(running)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                Card { kind: "channel", id: text(c, "id"), title: text(c, "name"), meta: on, art: image(&running["image"]), live: true, ..blank() }
            })
            .collect();
        Ok(Screen { title: "Live channels".into(), description: String::new(), sections: vec![Section { id: "channels".into(), title: String::new(), cards }] })
    }

    /// The streams of one video or live channel, from SVT's video API. `None` if SVT does not know it.
    pub async fn playable(&self, id: &str) -> Result<Option<Playable>> {
        let config = format!(
            "silent\nshow-error\nmax-time = 15\nurl = \"{}/{}\"\nwrite-out = \"\\n%{{http_code}}\"\n",
            self.0.video_api, id
        );
        let (status, text) = {
            let _gate = self.0.gate.lock().await;
            curl(config).await?
        };
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            bail!("SVT's video API answered HTTP {status}");
        }
        let video: Value = serde_json::from_str(&text).context("SVT sent something that is not JSON")?;
        Ok(Some(playable(&video)))
    }
}

/// HLS first (hls.js plays it in Firefox), H.264 before the HEVC sets, which not every machine decodes.
fn playable(video: &Value) -> Playable {
    const ORDER: [&str; 6] = ["hls-cmaf-avc", "hls-ts-avc", "hls", "hls-cmaf-live", "hls-cmaf-full", "hls-ts-full"];
    let references = list(&video["videoReferences"]);
    let mut streams: Vec<String> = ORDER
        .iter()
        .flat_map(|format| references.iter().filter(move |r| r["format"].as_str() == Some(format)))
        .filter_map(|r| r["url"].as_str())
        .filter(|url| url.starts_with("https://"))
        .map(str::to_owned)
        .collect();
    let mut seen = std::collections::HashSet::new();
    streams.retain(|url| seen.insert(url.clone()));
    let title = [text(video, "programTitle"), text(video, "episodeTitle")]
        .into_iter()
        .filter(|s| !s.is_empty())
        .fold(String::new(), |all, part| if all.is_empty() || all == part { part } else { format!("{all} · {part}") });
    let (error, code) = match streams.is_empty() {
        false => (None, None),
        true if video["rights"]["geoBlockedSweden"].as_bool() == Some(true) => (Some("This programme can only be watched in Sweden."), Some(-4)),
        true if video["rights"]["drmCopyProtection"].as_bool() == Some(true) => (Some("This programme is copy-protected and cannot be played here."), Some(-6)),
        true => (Some("SVT has no stream for this programme right now."), Some(-7)),
    };
    Playable {
        title,
        live: video["live"].as_bool().unwrap_or(false),
        duration: video["contentDuration"].as_f64().filter(|d| *d > 0.0),
        streams,
        error: error.map(str::to_owned),
        code,
    }
}

fn blank() -> Card {
    Card { kind: "video", id: String::new(), title: String::new(), meta: String::new(), art: String::new(), length: None, live: false, resume: None, completed: false }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(value: &Value, key: &str) -> String {
    strip_tags(value[key].as_str().unwrap_or_default()).trim().to_owned()
}

/// Search answers mark the matched words with `<em>`; cards show plain text.
fn strip_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut inside = false;
    for c in text.chars() {
        match c {
            '<' => inside = true,
            '>' if inside => inside = false,
            _ if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

/// A picture on SVT's image server, built from its numeric id and change stamp only.
fn image(image: &Value) -> String {
    let id = match &image["id"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return String::new(),
    };
    let changed = image["changed"].as_u64();
    if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
        return String::new();
    }
    match changed {
        Some(changed) => format!("{IMAGE_BASE}/{id}/{changed}"),
        None => format!("{IMAGE_BASE}/{id}"),
    }
}

/// `21:00–22:30` from a broadcast's start and end (local time as SVT writes it).
fn clock(running: &Value) -> String {
    let time = |key: &str| running[key].as_str().and_then(|t| t.get(11..16)).map(str::to_owned);
    match (time("start"), time("end")) {
        (Some(start), Some(end)) => format!("{start}–{end}"),
        _ => String::new(),
    }
}

fn section(selection: &Value) -> Option<Section> {
    let cards: Vec<Card> = list(&selection["items"]).iter().filter_map(card).collect();
    (!cards.is_empty()).then(|| Section { id: text(selection, "id"), title: text(selection, "name"), cards })
}

/// Broadcasts are only named by their time ("Igår 19:55"), so the programme's name becomes the
/// title (it must still make sense in Continue watching) and the time goes below it.
fn local_news(programme: &Value) -> Option<Section> {
    let name = text(programme, "name");
    let cards: Vec<Card> = list(&programme["associatedContent"])
        .iter()
        .filter(|s| text(s, "id").starts_with("productionPeriod-"))
        .flat_map(|s| list(&s["items"]))
        .filter_map(card)
        .take(ROW_SIZE as usize)
        .map(|c| Card { meta: c.title, title: name.clone(), ..c })
        .collect();
    (!cards.is_empty()).then(|| Section { id: "local-news".into(), title: format!("Local news · {LOCATION}"), cards })
}

/// A teaser becomes a card: programmes and series open their page, everything else plays.
fn card(teaser: &Value) -> Option<Card> {
    let item = &teaser["item"];
    let kind = match item["__typename"].as_str()? {
        "TvSeries" | "TvShow" | "KidsTvShow" => "title",
        "Episode" | "Single" | "Clip" | "Trailer" | "Variant" => "video",
        _ => return None,
    };
    let id = if kind == "title" { text(item, "id") } else { text(item, "videoSvtId") };
    if !is_id(&id) {
        return None;
    }
    let heading = text(teaser, "heading");
    Some(Card {
        kind,
        id,
        title: if heading.is_empty() { text(item, "name") } else { heading },
        meta: text(teaser, "subHeading"),
        art: image(&teaser["images"]["wide"]),
        length: teaser["durationFormatted"].as_str().filter(|d| !d.is_empty()).map(str::to_owned),
        live: teaser["liveNow"].as_bool().unwrap_or(false),
        resume: None,
        completed: false,
    })
}

// ---- routes ---------------------------------------------------------------------------------

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/svt/start", get(start))
        .route("/svt/search", get(search))
        .route("/svt/title/{id}", get(title))
        .route("/svt/categories", get(categories))
        .route("/svt/category/{id}", get(category))
        .route("/svt/channels", get(channels))
        .route("/svt/video/{id}", get(video))
        .route("/svt/play", post(play))
}

#[derive(Deserialize)]
struct Refresh {
    #[serde(default)]
    refresh: bool,
    q: Option<String>,
}

fn params(query: Result<Query<Refresh>, QueryRejection>) -> Result<Refresh, ApiError> {
    query.map(|Query(q)| q).map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid query"))
}

fn upstream(err: anyhow::Error) -> ApiError {
    tracing::warn!("SVT request failed: {err:#}");
    ApiError::new(StatusCode::BAD_GATEWAY, "could not reach SVT Play, try again")
}

fn checked(id: &str) -> Result<(), ApiError> {
    if is_id(id) { Ok(()) } else { Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid id")) }
}

/// Marks the video cards the box has started: `resume` for unfinished ones, `completed` for the rest.
async fn with_progress(state: &AppState, mut screen: Screen) -> Result<Json<Screen>, ApiError> {
    let ids = screen.sections.iter().flat_map(|s| &s.cards).filter(|c| c.kind == "video").map(|c| c.id.clone()).collect();
    let progress = state.profiles.db.svt_progress_for(ids).await.map_err(internal)?;
    for card in screen.sections.iter_mut().flat_map(|s| &mut s.cards) {
        if let Some(&(position, duration, completed)) = progress.get(&card.id).filter(|_| card.kind == "video") {
            card.completed = completed;
            card.resume = (!completed && position >= 5.0 && duration.is_none_or(|d| position < d - 5.0)).then_some(position);
        }
    }
    Ok(Json(screen))
}

/// The start page, with **Continue watching** (kept on this box) and the local news as the first rows.
async fn start(State(state): State<AppState>, query: Result<Query<Refresh>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    let refresh = params(query)?.refresh;
    let mut screen = state.svt.start(refresh).await.map_err(upstream)?;
    // Home still opens without the local news.
    match state.svt.local_news(refresh).await {
        Ok(Some(news)) => screen.sections.insert(0, news),
        Ok(None) => tracing::warn!("SVT has no local news for {LOCATION} (programme {LOCAL_NEWS})"),
        Err(err) => tracing::warn!("could not load SVT's local news: {err:#}"),
    }
    let continuing = state.profiles.db.svt_continue().await.map_err(internal)?;
    if !continuing.is_empty() {
        let cards = continuing
            .into_iter()
            .map(|(id, title, art)| Card { kind: "video", id, title, art, ..blank() })
            .collect();
        screen.sections.insert(0, Section { id: "continue".into(), title: "Continue watching".into(), cards });
    }
    with_progress(&state, screen).await
}

async fn search(State(state): State<AppState>, query: Result<Query<Refresh>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    let params = params(query)?;
    let text = params.q.unwrap_or_default();
    let text = text.trim();
    if text.is_empty() || text.chars().count() > 100 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "search text must be 1-100 characters"));
    }
    let screen = state.svt.search(text, params.refresh).await.map_err(upstream)?;
    with_progress(&state, screen).await
}

async fn title(State(state): State<AppState>, Path(id): Path<String>, query: Result<Query<Refresh>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    checked(&id)?;
    let screen = state.svt.title(&id, params(query)?.refresh).await.map_err(upstream)?;
    with_progress(&state, screen.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "SVT Play has no such programme"))?).await
}

async fn categories(State(state): State<AppState>, query: Result<Query<Refresh>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    Ok(Json(state.svt.categories(params(query)?.refresh).await.map_err(upstream)?))
}

async fn category(State(state): State<AppState>, Path(id): Path<String>, query: Result<Query<Refresh>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    checked(&id)?;
    let screen = state.svt.category(&id, params(query)?.refresh).await.map_err(upstream)?;
    with_progress(&state, screen.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "SVT Play has no such category"))?).await
}

async fn channels(State(state): State<AppState>, query: Result<Query<Refresh>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    Ok(Json(state.svt.channels(params(query)?.refresh).await.map_err(upstream)?))
}

/// For the player page: the streams of a video or live channel.
async fn video(State(state): State<AppState>, Path(id): Path<String>) -> Result<Json<Playable>, ApiError> {
    checked(&id)?;
    let Some(mut playable) = state.svt.playable(&id).await.map_err(upstream)? else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "SVT Play has no such video"));
    };
    // SVT calls a channel "Kanaler · svt1"; show its name and what is on instead.
    if is_channel(&id) {
        playable.live = true;
        if let Ok(channels) = state.svt.channels(false).await
            && let Some(card) = channels.sections.iter().flat_map(|s| &s.cards).find(|c| c.id == id)
        {
            playable.title = [card.title.as_str(), card.meta.split(" · ").next().unwrap_or_default()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · ");
        }
    }
    Ok(Json(playable))
}

/// What to play: a `video` (from its saved position unless `start` says otherwise) or a live
/// `channel`. `title` and `art` are only kept for the Continue watching row.
#[derive(Deserialize)]
struct PlayRequest {
    video: Option<String>,
    channel: Option<String>,
    start: Option<f64>,
    title: Option<String>,
    art: Option<String>,
}

async fn play(State(state): State<AppState>, body: Result<Json<PlayRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {video} or {channel} JSON"))?;
    let bad = |what| ApiError::new(StatusCode::BAD_REQUEST, what);
    let _transition = state.transition.lock().await;
    let started = match (&request.video, &request.channel) {
        (Some(video), None) => {
            checked(video)?;
            if request.start.is_some_and(|s| !s.is_finite() || !(0.0..=1_000_000.0).contains(&s)) {
                return Err(bad("invalid start position"));
            }
            let title: String = request.title.unwrap_or_default().chars().take(200).collect();
            // Only SVT's own image server; anything else is dropped.
            let art = request.art.filter(|a| a.starts_with(&format!("{IMAGE_BASE}/")) && a.len() < 120 && a[IMAGE_BASE.len()..].bytes().all(|b| b.is_ascii_digit() || b == b'/')).unwrap_or_default();
            state.playback.play_svt(video, request.start, &title, &art).await
        }
        (None, Some(channel)) => {
            if !is_channel(channel) {
                return Err(bad("invalid channel"));
            }
            state.playback.play_svt_channel(channel).await
        }
        _ => return Err(bad("send exactly one of video or channel")),
    };
    started.map_err(|err| {
        tracing::error!("could not start SVT playback: {err:#}");
        ApiError::new(StatusCode::BAD_GATEWAY, "could not start the player, check the server log")
    })?;
    Ok(Json(json!({ "status": "starting" })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teasers_become_cards_that_play_or_open_a_page() {
        let episode = json!({
            "heading": "<em>Rederiet</em> live", "subHeading": "Ikväll 20:00", "durationFormatted": "59 min", "liveNow": false,
            "images": {"wide": {"id": "54930974", "changed": 1789134375}},
            "item": {"__typename": "Episode", "id": "1414831-013", "videoSvtId": "jBwwY73", "name": "Semifinal 1"}
        });
        let card = card(&episode).unwrap();
        assert_eq!((card.kind, card.id.as_str(), card.title.as_str()), ("video", "jBwwY73", "Rederiet live"));
        assert_eq!(card.art, "https://www.svtstatic.se/image/wide/600/54930974/1789134375");
        assert_eq!(card.length.as_deref(), Some("59 min"));

        let series = json!({"heading": "Rederiet", "item": {"__typename": "TvSeries", "id": "jpmQYgn", "videoSvtId": "eyBd9aj"}, "images": {"wide": {"id": "1\"/x", "changed": 1}}});
        let card = super::card(&series).unwrap();
        assert_eq!((card.kind, card.id.as_str(), card.art.as_str()), ("title", "jpmQYgn", ""));

        // Unknown kinds and odd ids are left out.
        assert!(super::card(&json!({"item": {"__typename": "Playlist", "id": "abc"}})).is_none());
        assert!(super::card(&json!({"item": {"__typename": "Single", "videoSvtId": "../x"}})).is_none());
        assert!(super::card(&json!(null)).is_none());
    }

    #[test]
    fn local_news_is_named_by_programme_and_skips_extras() {
        let episode = |id: &str, time: &str| json!({"heading": time, "subHeading": "4 min", "item": {"__typename": "Episode", "videoSvtId": id}});
        let row = local_news(&json!({"name": "Lokala Nyheter Väst", "associatedContent": [
            {"id": "productionPeriod-eoVPLV6-2027", "items": [episode("aaa1", "Idag 07:07")]},
            {"id": "clips-eoVPLV6", "items": [episode("ccc1", "Klipp")]},
            {"id": "productionPeriod-eoVPLV6-2026", "items": [episode("bbb1", "Igår 19:55")]}
        ]})).unwrap();
        assert_eq!(row.title, "Local news · Göteborg");
        let cards: Vec<_> = row.cards.iter().map(|c| (c.id.as_str(), c.title.as_str(), c.meta.as_str())).collect();
        assert_eq!(cards, [("aaa1", "Lokala Nyheter Väst", "Idag 07:07"), ("bbb1", "Lokala Nyheter Väst", "Igår 19:55")]);
        assert!(local_news(&json!({"name": "x", "associatedContent": []})).is_none());
    }

    #[test]
    fn streams_prefer_h264_hls_and_explain_when_there_are_none() {
        let video = json!({
            "programTitle": "Rederiet", "episodeTitle": "1. Farlig kryssning", "contentDuration": 2566, "live": false,
            "rights": {"geoBlockedSweden": true},
            "videoReferences": [
                {"format": "dash-avc", "url": "https://x/dash-avc.mpd"},
                {"format": "hls-cmaf-full", "url": "https://x/full.m3u8"},
                {"format": "hls", "url": "https://x/ts-avc.m3u8"},
                {"format": "hls-ts-avc", "url": "https://x/ts-avc.m3u8"},
                {"format": "hls-cmaf-avc", "url": "http://x/insecure.m3u8"}
            ]
        });
        let playable = playable(&video);
        assert_eq!(playable.title, "Rederiet · 1. Farlig kryssning");
        assert_eq!(playable.streams, ["https://x/ts-avc.m3u8", "https://x/full.m3u8"]);
        assert_eq!(playable.duration, Some(2566.0));
        assert!(playable.error.is_none());

        let abroad = super::playable(&json!({"programTitle": "Rederiet", "rights": {"geoBlockedSweden": true}, "videoReferences": []}));
        assert!(abroad.streams.is_empty());
        assert_eq!(abroad.error.as_deref(), Some("This programme can only be watched in Sweden."));
        assert_eq!(abroad.code, Some(-4));
    }

    #[test]
    fn ids_and_channels_are_checked() {
        for good in ["eyBd9aj", "1414831-013", "drama", "livsstil-och-reality"] {
            assert!(is_id(good), "{good}");
        }
        for bad in ["", "ab", "a/b", "a b", "a?b", "é1234"] {
            assert!(!is_id(bad), "{bad:?}");
        }
        assert!(is_channel("ch-svt1") && is_channel("ch-barnkanalen"));
        for bad in ["svt1", "ch-", "ch-SVT1", "ch-svt1/x"] {
            assert!(!is_channel(bad), "{bad:?}");
        }
    }

    #[test]
    fn channel_times_and_tags() {
        assert_eq!(clock(&json!({"start": "2026-12-11T22:40:00+01:00", "end": "2026-12-12T00:50:00+01:00"})), "22:40–00:50");
        assert_eq!(clock(&json!({})), "");
        assert_eq!(strip_tags("Bakom <em>Rederiet</em>"), "Bakom Rederiet");
    }
}
