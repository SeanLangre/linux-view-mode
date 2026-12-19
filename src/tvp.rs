//! TVP mode (see `docs/README-tvp.md`): the live channels of Polish public television that can be
//! watched outside Poland, read from the same public API vod.tvp.pl itself uses, and played on the
//! SVT Play player page (`/svt.html?tvp=<id>`, hls.js). Nothing needs registering or signing in.
//!
//! It is not a documented API; its answers were checked from Sweden on 2026-12-19. TVP's other
//! channels and most of its programmes are refused outside Poland (`GEOIP_FILTER_FAILED`).
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::{JsonRejection, QueryRejection}},
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    api::{ApiError, AppState},
    gql::quote,
    helix::{Cache, curl, valid_url},
    svt::{Card, Playable, Screen, Section},
};

const DEFAULT_API: &str = "https://vod.tvp.pl/api/products";
const TTL_GUIDE: Duration = Duration::from_secs(60);
/// The channels shown, by TVP's id. `/lives?lang=pl&platform=BROWSER` lists all of them.
const CHANNELS: [(&str, &str); 3] = [("399699", "TVP Info"), ("399723", "TVP Polonia"), ("399731", "TVP World")];

struct Inner {
    api: String,
    cache: Cache,
}

#[derive(Clone)]
pub struct Tvp(Arc<Inner>);

fn name(id: &str) -> Option<&'static str> {
    CHANNELS.iter().find(|(known, _)| *known == id).map(|(_, name)| *name)
}

/// Only the channels listed here can be played.
pub fn is_channel(id: &str) -> bool {
    name(id).is_some()
}

impl Tvp {
    pub fn from_env() -> Self {
        let api = std::env::var("COUCHTUBE_TVP_URL").ok().filter(|v| valid_url(v)).unwrap_or_else(|| DEFAULT_API.to_owned());
        Self(Arc::new(Inner { api, cache: Cache::new() }))
    }

    /// `path` is built here from known ids and times only, never from user text.
    async fn get(&self, path: &str) -> Result<(u16, Value)> {
        // `globoff`: the guide's `liveId[]` is not a curl pattern.
        let config = format!(
            "silent\nshow-error\ngloboff\nmax-time = 15\nurl = \"{}/{path}&lang=pl&platform=BROWSER\"\nwrite-out = \"\\n%{{http_code}}\"\n",
            self.0.api
        );
        let (status, text) = curl(config).await?;
        Ok((status, serde_json::from_str(&text).with_context(|| format!("TVP sent something that is not JSON (HTTP {status})"))?))
    }

    /// What every channel is showing now.
    async fn guide(&self, refresh: bool) -> Result<Value> {
        if !refresh && let Some(hit) = self.0.cache.get("guide", TTL_GUIDE) {
            return Ok(hit);
        }
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let ids: String = CHANNELS.iter().map(|(id, _)| format!("liveId[]={id}&")).collect();
        let (status, guide) = self.get(&format!("lives/programmes?{ids}since={}&till={}", timestamp(now), timestamp(now + 60))).await?;
        if status != 200 || !guide.is_array() {
            bail!("TVP's guide answered HTTP {status}: {}", guide["code"].as_str().unwrap_or("no list"));
        }
        self.0.cache.put("guide".into(), guide.clone());
        Ok(guide)
    }

    /// The channels, with what is on. They are still listed (and play) when the guide is missing.
    pub async fn channels(&self, refresh: bool) -> Screen {
        let guide = self.guide(refresh).await.unwrap_or_else(|err| {
            tracing::warn!("could not load TVP's guide: {err:#}");
            Value::Null
        });
        let cards = CHANNELS.iter().map(|(id, name)| card(id, name, &guide)).collect();
        Screen { title: "TVP".into(), description: String::new(), sections: vec![Section { id: "channels".into(), title: String::new(), cards }] }
    }

    /// The streams of one channel; the addresses carry a token for this box, so they are never cached.
    async fn playable(&self, id: &str, name: &str) -> Result<Playable> {
        let (status, answer) = self.get(&format!("{id}/videos/playlist?videoType=LIVE")).await?;
        let mut playable = playable(name, status, &answer)?;
        let mut streams = vec![];
        for address in &playable.streams {
            match final_address(address).await {
                Ok(address) => streams.push(address),
                Err(err) => tracing::warn!("a {name} stream did not open: {err:#}"),
            }
        }
        if streams.is_empty() && !playable.streams.is_empty() {
            bail!("no {name} stream opened");
        }
        playable.streams = streams;
        Ok(playable)
    }
}

/// Where TVP's stream address leads. TVP's own redirect only admits pages on vod.tvp.pl, but the
/// CDN it picks admits any page, so the redirect is followed here and the browser gets the result.
async fn final_address(address: &str) -> Result<String> {
    let config = format!(
        "silent\nshow-error\ngloboff\nmax-time = 10\nlocation\nmax-redirs = 5\nproto = \"=https\"\nproto-redir = \"=https\"\nurl = \"{}\"\nwrite-out = \"\\n%{{url_effective}}\\n%{{http_code}}\"\n",
        quote(address)
    );
    let (status, text) = curl(config).await?;
    let (manifest, address) = text.trim_end().rsplit_once('\n').context("no address after the stream's list")?;
    if status != 200 || !manifest.trim_start().starts_with("#EXTM3U") || !address.starts_with("https://") {
        bail!("HTTP {status}");
    }
    Ok(address.to_owned())
}

fn playable(name: &str, status: u16, answer: &Value) -> Result<Playable> {
    let refused = answer["code"].as_str();
    if status != 200 && refused != Some("GEOIP_FILTER_FAILED") {
        bail!("TVP answered HTTP {status}: {}", refused.unwrap_or("no reason"));
    }
    let streams: Vec<String> = answer["sources"]["HLS"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["src"].as_str())
        .filter(|url| url.starts_with("https://"))
        .map(str::to_owned)
        .collect();
    let (error, code) = match (refused, streams.is_empty()) {
        (Some(_), _) => (Some("TVP only shows this channel in Poland right now."), Some(-4)),
        (None, true) => (Some("TVP has no stream for this channel right now."), Some(-7)),
        (None, false) => (None, None),
    };
    Ok(Playable { title: name.to_owned(), live: true, duration: None, streams, error: error.map(str::to_owned), code })
}

fn card(id: &str, name: &str, guide: &Value) -> Card {
    let on = guide.as_array().into_iter().flatten().find(|p| p["live"]["id"].as_u64().is_some_and(|live| live.to_string() == id)).unwrap_or(&Value::Null);
    let time = |key: &str| on[key].as_str().and_then(|t| t.get(11..16));
    let clock = match (time("since"), time("till")) {
        (Some(since), Some(till)) => format!("{since}–{till}"),
        _ => String::new(),
    };
    let meta = [on["title"].as_str().unwrap_or_default().trim(), &clock].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
    Card { kind: "channel", id: id.to_owned(), title: name.to_owned(), meta, art: image(&on["images"]["16x9"][0]), length: None, live: true, resume: None, completed: false }
}

/// A picture on TVP's own servers, at the size of a card.
fn image(image: &Value) -> String {
    let path = image["templateUrl"].as_str().unwrap_or_default().replace("{width:315}", "640").replace("{height:177}", "360");
    let host = path.strip_prefix("//").and_then(|rest| rest.split('/').next()).unwrap_or_default();
    if host.ends_with(".tvp.pl") { format!("https:{path}") } else { String::new() }
}

/// `2026-12-19T16:50%2B0000`: UTC in the one form TVP's guide accepts, ready for an address.
fn timestamp(unix: u64) -> String {
    // Days to a calendar date, with years starting in March so that leap days come last.
    let days = unix / 86_400 + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let shifted = (5 * day + 2) / 153;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    format!(
        "{:04}-{month:02}-{:02}T{:02}:{:02}%2B0000",
        year + era * 400 + u64::from(month <= 2),
        day - (153 * shifted + 2) / 5 + 1,
        unix % 86_400 / 3_600,
        unix % 3_600 / 60
    )
}

// ---- routes ---------------------------------------------------------------------------------

pub fn routes() -> Router<AppState> {
    Router::new().route("/tvp/channels", get(channels)).route("/tvp/video/{id}", get(video)).route("/tvp/play", post(play))
}

#[derive(Deserialize)]
struct Refresh {
    #[serde(default)]
    refresh: bool,
}

async fn channels(State(state): State<AppState>, query: Result<Query<Refresh>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid query"))?;
    Ok(Json(state.tvp.channels(query.refresh).await))
}

/// For the player page: a channel's streams, titled with what is on.
async fn video(State(state): State<AppState>, Path(id): Path<String>) -> Result<Json<Playable>, ApiError> {
    let name = name(&id).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such TVP channel"))?;
    let (playable, guide) = tokio::join!(state.tvp.playable(&id, name), state.tvp.guide(false));
    let mut playable = playable.map_err(|err| {
        tracing::warn!("TVP request failed: {err:#}");
        ApiError::new(StatusCode::BAD_GATEWAY, "could not reach TVP, try again")
    })?;
    if let Ok(guide) = guide {
        let on = card(&id, name, &guide).meta;
        if !on.is_empty() {
            playable.title = format!("{name} · {on}");
        }
    }
    Ok(Json(playable))
}

#[derive(Deserialize)]
struct PlayRequest {
    channel: String,
}

async fn play(State(state): State<AppState>, body: Result<Json<PlayRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {channel} JSON"))?;
    if !is_channel(&request.channel) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid channel"));
    }
    let _transition = state.transition.lock().await;
    state.playback.play_tvp_channel(&request.channel).await.map_err(|err| {
        tracing::error!("could not start TVP playback: {err:#}");
        ApiError::new(StatusCode::BAD_GATEWAY, "could not start the player, check the server log")
    })?;
    Ok(Json(json!({ "status": "starting" })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_times_are_utc_calendar_dates() {
        assert_eq!(timestamp(0), "1970-01-01T00:00%2B0000");
        assert_eq!(timestamp(951_782_400), "2000-02-29T00:00%2B0000");
        assert_eq!(timestamp(1_798_761_599), "2026-12-31T23:59%2B0000");
        assert_eq!(timestamp(1_798_761_600), "2027-01-01T00:00%2B0000");
    }

    #[test]
    fn a_channel_shows_what_is_on_or_just_its_name() {
        let guide = json!([
            {"title": "Sprawdzamy", "live": {"id": 399699}, "since": "2026-12-19T17:42:00+01:00", "till": "2026-12-19T17:59:00+01:00"},
            {"title": "M jak miłość", "live": {"id": 399723}, "since": "2026-12-19T17:25:00+01:00", "till": "2026-12-19T18:20:00+01:00",
             "images": {"16x9": [{"templateUrl": "//s3.tvp.pl/a_width_{width:315}_height_{height:177}.jpg"}]}}
        ]);
        let polonia = card("399723", "TVP Polonia", &guide);
        assert_eq!((polonia.title.as_str(), polonia.meta.as_str()), ("TVP Polonia", "M jak miłość · 17:25–18:20"));
        assert_eq!(polonia.art, "https://s3.tvp.pl/a_width_640_height_360.jpg");
        let bare = card("399731", "TVP World", &Value::Null);
        assert_eq!((bare.title.as_str(), bare.meta.as_str(), bare.art.as_str()), ("TVP World", "", ""));
        assert_eq!(image(&json!({"templateUrl": "//evil.example/x.tvp.pl"})), "");
    }

    #[test]
    fn streams_are_hls_and_a_refusal_abroad_is_explained() {
        let ok = playable("TVP Info", 200, &json!({"sources": {"DASH": [{"src": "https://x/d"}], "HLS": [{"src": "https://x/h"}, {"src": "http://x/h"}]}})).unwrap();
        assert_eq!((ok.streams, ok.code, ok.live), (vec!["https://x/h".to_owned()], None, true));
        assert_eq!(playable("TVP 1", 403, &json!({"code": "GEOIP_FILTER_FAILED"})).unwrap().code, Some(-4));
        assert_eq!(playable("TVP 1", 200, &json!({"sources": {}})).unwrap().code, Some(-7));
        assert!(playable("TVP 1", 500, &json!({})).is_err());
    }
}
