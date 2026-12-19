//! HTTP handlers under `/api`.

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::{JsonRejection, QueryRejection}},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    db::Profile,
    profiles::{self, Profiles},
};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct AppState {
    pub playback: crate::playback::Playback,
    pub feeds: crate::feeds::Feeds,
    pub profiles: Profiles,
    pub remote: crate::remote::Remote,
    pub twitch: crate::twitch::Source,
    pub svt: crate::svt::Svt,
    pub tvp: crate::tvp::Tvp,
    pub movies: crate::movies::Movies,
    pub twitch_adblock: Arc<crate::twitch_adblock::Adblock>,
    pub music: crate::music::Music,
    pub thumbs: crate::thumbs::Thumbs,
    pub transition: Arc<Mutex<()>>,
}

use crate::player::Status;
use crate::ytdlp::{self, Video};

const DEFAULT_LIMIT: u32 = 24;
const MAX_LIMIT: u32 = 50;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/profiles", get(list_profiles).post(create_profile))
        .route("/profiles/{id}", axum::routing::delete(remove_profile))
        .route("/profiles/{id}/select", post(select_profile))
        .route("/profiles/{id}/subtitles", axum::routing::put(set_subtitles))
        .route("/profiles/{id}/signin", post(signin))
        .route("/profiles/{id}/status", get(login_status))
        .route("/system/exit", post(exit_to_desktop))
        .route("/system/youtube-tv", post(youtube_tv))
        .route("/system/tv", get(tv_power_available).post(tv_power))
        .route("/system/wake", post(wake_tv))
        .route("/pairing", get(pairing).post(start_pairing).delete(cancel_pairing))
        .route("/pairing/confirm", post(confirm_pairing))
        .route("/pairing/reject", post(reject_pairing))
        .route("/remote", get(remote_info).put(set_remote))
        .route("/remote/pair", post(remote_pair))
        .route("/remote/confirm", post(remote_confirm))
        .route("/remote/reject", post(remote_reject))
        .route("/remote/devices", axum::routing::delete(remote_forget))
        .route("/play", post(play))
        .route("/stop", post(stop))
        .route("/status", get(status))
        .route("/player/report", post(player_report))
        .route("/feed/{kind}", get(feed))
        .route("/check", get(check))
        .route("/queue", get(queue).post(enqueue).delete(clear_queue))
        .route("/queue/{id}", axum::routing::delete(remove_queue))
        .route("/foryou/dismiss", post(dismiss))
        .route("/watched", post(set_watched))
        .route("/seeds", get(seeds).post(add_seed))
        .route("/seeds/{id}", axum::routing::delete(remove_seed))
        .route("/next", post(next))
        .route("/search", get(search))
        .route("/channel/{id}", get(channel))
        .route("/video/{id}/channel", get(video_channel))
        .route("/video/{id}/similar", get(similar))
        .route("/thumb/{id}", get(thumb))
        .route("/version", get(version))
        .merge(crate::twitch::routes())
        .merge(crate::twitch_adblock::routes())
        .merge(crate::music::routes())
        .merge(crate::svt::routes())
        .merge(crate::tvp::routes())
        .merge(crate::movies::routes())
        // Without this, unknown /api paths would fall through to the frontend's index.html.
        .fallback(|| async { ApiError::new(StatusCode::NOT_FOUND, "no such endpoint") })
        .with_state(state)
}

/// Reject requests whose `Host` isn't this server on loopback, so a web page can't reach the API
/// through DNS rebinding.
pub async fn require_local_host(
    State(port): State<u16>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let host = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok());
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if host.is_some_and(|host| allowed.iter().any(|a| a.eq_ignore_ascii_case(host))) {
        next.run(request).await
    } else {
        ApiError::new(StatusCode::FORBIDDEN, "unexpected Host header").into_response()
    }
}

/// A YouTube thumbnail, saved on disk the first time it is needed. Browsers keep it for a week.
async fn thumb(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.thumbs.get(&id).await {
        Ok((bytes, kind)) => (
            [
                (axum::http::header::CONTENT_TYPE, kind),
                (axum::http::header::CACHE_CONTROL, "public, max-age=604800"),
            ],
            bytes,
        )
            .into_response(),
        Err(err) => {
            tracing::debug!(video_id=%id, "no thumbnail: {err:#}");
            ApiError::new(StatusCode::NOT_FOUND, "no thumbnail for this video").into_response()
        }
    }
}

/// Marks a list that was served from an old copy while a new one is fetched, so the screen asks again.
fn stale_marker<T: serde::Serialize>(stale: bool, body: T) -> Response {
    let mut response = Json(body).into_response();
    if stale {
        response.headers_mut().insert("x-cache", axum::http::HeaderValue::from_static("stale"));
    }
    response
}

/// Which build is running: the package version and the git commit it was built from
/// (`-dirty` when tracked files had uncommitted changes).
async fn version() -> Json<serde_json::Value> {
    Json(json!({ "version": env!("CARGO_PKG_VERSION"), "commit": env!("COUCHTUBE_COMMIT") }))
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

#[derive(Deserialize)]
struct SearchParams {
    #[serde(default)]
    q: String,
    limit: Option<u32>,
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    page: u32,
    #[serde(default)]
    refresh: bool,
}

async fn search(
    State(state): State<AppState>,
    params: Result<Query<SearchParams>, QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(params) = params
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "limit must be a positive whole number"))?;
    let query = ytdlp::clean_query(&params.q)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "empty search query"))?;
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let account = {
        let _transition = state.transition.lock().await;
        state.profiles.active().await.map_err(internal)?
    };
    let mut videos = state
        .feeds
        .search(&account, &query, limit, params.refresh)
        .await
        .map_err(|err| {
            tracing::error!("search for {query:?} failed: {err:#}");
            ApiError::new(StatusCode::BAD_GATEWAY, "search failed, try again")
        })?;
    annotate(&state, &account.profile.id, &mut videos).await;
    Ok(stale_marker(state.feeds.served_stale(&account.profile.id), videos))
}

/// The channel a video belongs to, for videos whose listing did not say (**C** on the keyboard).
async fn video_channel(Path(id): Path<String>) -> Result<Json<serde_json::Value>, ApiError> {
    if !ytdlp::is_video_id(&id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid video id"));
    }
    match ytdlp::video_info(&id).await {
        Ok(ytdlp::VideoInfo { channel_id: Some(channel_id), channel, .. }) if ytdlp::is_channel_id(&channel_id) => {
            Ok(Json(serde_json::json!({ "channel_id": channel_id, "channel": channel })))
        }
        Ok(_) => Err(ApiError::new(StatusCode::NOT_FOUND, "this video has no channel")),
        Err(err) => {
            tracing::error!("channel of video {id} failed: {err:#}");
            Err(ApiError::new(StatusCode::BAD_GATEWAY, "could not look up the channel, try again"))
        }
    }
}

#[derive(Deserialize)]
struct SimilarQuery {
    #[serde(default)]
    by: crate::discover::SimilarBy,
    #[serde(default)]
    refresh: bool,
}

/// Videos like this one from other creators (**M** on the keyboard).
async fn similar(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<SimilarQuery>,
) -> Result<Response, ApiError> {
    if !ytdlp::is_video_id(&id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid video id"));
    }
    let (account, guest) = {
        let _transition = state.transition.lock().await;
        let account = state.profiles.active().await.map_err(internal)?;
        let guest = state.profiles.account("guest").await.map_err(internal)?.ok_or_else(|| internal(anyhow::anyhow!("guest profile missing")))?;
        (account, guest)
    };
    let mut videos = state
        .feeds
        .similar(&account.profile.id, &guest, &id, query.by, query.refresh)
        .await
        .map_err(|err| {
            tracing::error!("videos like {id} failed: {err:#}");
            ApiError::new(StatusCode::BAD_GATEWAY, "could not find similar videos, try again")
        })?;
    annotate(&state, &account.profile.id, &mut videos).await;
    // The search is cached under Guest.
    Ok(stale_marker(state.feeds.served_stale("guest"), videos))
}

async fn channel(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<PageQuery>,
) -> Result<Response, ApiError> {
    if !ytdlp::is_channel_id(&id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid channel id"));
    }

    let account = {
        let _transition = state.transition.lock().await;
        state.profiles.active().await.map_err(internal)?
    };
    let mut channel = state
        .feeds
        .channel(&account, &id, query.page.min(ytdlp::MAX_PAGE), query.refresh)
        .await
        .map_err(|err| {
            tracing::error!("channel {id} failed: {err:#}");
            ApiError::new(StatusCode::BAD_GATEWAY, "could not load channel, try again")
        })?;
    annotate(&state, &account.profile.id, &mut channel.videos).await;
    Ok(stale_marker(state.feeds.served_stale(&account.profile.id), channel))
}

/// An error sent to the frontend as `{"error": "..."}`.
pub struct ApiError {
    status: StatusCode,
    message: std::borrow::Cow<'static, str>,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, message: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self { status, message: message.into() }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

#[derive(Deserialize)]
struct PlayRequest {
    id: String,
    start: Option<f64>,
}

async fn play(
    State(state): State<AppState>,
    body: Result<Json<PlayRequest>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(request) =
        body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {id, start?} JSON"))?;
    if !ytdlp::is_video_id(&request.id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid video id"));
    }
    if request
        .start
        .is_some_and(|start| !start.is_finite() || start < 0.0)
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "start must be a finite, non-negative number",
        ));
    }
    let _transition = state.transition.lock().await;
    let account = state.profiles.active().await.map_err(internal)?;
    if state
        .profiles
        .login_status(&account.profile.id)
        .await
        .busy()
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "close the sign-in window and wait for the login check first",
        ));
    }
    state
        .playback
        .play(account, &request.id, request.start)
        .await
        .map_err(|err| {
            tracing::error!("could not start playback: {err:#}");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "could not start the player, check the server log",
            )
        })?;
    Ok(Json(json!({"status": "starting"})))
}

/// Progress from the Firefox player page; the answer carries commands for it to run.
async fn player_report(
    State(state): State<AppState>,
    body: Result<Json<crate::player::WebReport>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(report) = body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid player report"))?;
    let commands = state.playback.player.web_report(report).await;
    Ok(Json(json!({ "commands": commands })))
}

async fn stop(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let _transition = state.transition.lock().await;
    state.playback.stop().await.map_err(|err| {
        tracing::error!("could not stop mpv: {err:#}");
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "could not stop playback")
    })?;
    Ok(Json(json!({"status": "stopped"})))
}

async fn status(State(state): State<AppState>) -> Result<Json<Status>, ApiError> {
    state
        .playback
        .player
        .status()
        .await
        .map(Json)
        .map_err(|err| {
            tracing::error!("could not read mpv status: {err:#}");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not read playback status",
            )
        })
}

pub(crate) fn internal(err: anyhow::Error) -> ApiError {
    tracing::error!("backend operation failed: {err:#}");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "could not complete the request, check the server log",
    )
}

async fn require_profile(state: &AppState, id: &str) -> Result<crate::profiles::Account, ApiError> {
    state
        .profiles
        .account(id)
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such profile"))
}

async fn list_profiles(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let _transition = state.transition.lock().await;
    let profiles = state.profiles.db.list().await.map_err(internal)?;
    let active = state.profiles.db.active().await.map_err(internal)?;
    Ok(Json(json!({"profiles": profiles, "active_id": active.id})))
}

#[derive(Deserialize)]
struct NewProfile {
    name: String,
    color: Option<String>,
}

async fn create_profile(
    State(state): State<AppState>,
    body: Result<Json<NewProfile>, JsonRejection>,
) -> Result<(StatusCode, Json<Profile>), ApiError> {
    let Json(request) =
        body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {name, color?} JSON"))?;
    if !profiles::valid_name(&request.name) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "name must contain 1–40 characters without control characters",
        ));
    }
    let color = request.color.as_deref().unwrap_or("#6288d9");
    if !profiles::valid_color(color) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "color must be a six-digit hex color",
        ));
    }
    let _transition = state.transition.lock().await;
    let profile = state
        .profiles
        .create(request.name.trim(), color)
        .await
        .map_err(internal)?;
    Ok((StatusCode::CREATED, Json(profile)))
}

async fn select_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Profile>, ApiError> {
    let _transition = state.transition.lock().await;
    let account = require_profile(&state, &id).await?;
    if state.profiles.login_status(&id).await.busy() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "close the sign-in window and wait for the login check first",
        ));
    }
    state.playback.stop().await.map_err(internal)?;
    state.profiles.db.select(&id).await.map_err(internal)?;
    state.feeds.prefetch(account.clone());
    Ok(Json(account.profile))
}

#[derive(Deserialize)]
struct SubtitleRequest {
    language: Option<String>,
}

async fn set_subtitles(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Result<Json<SubtitleRequest>, JsonRejection>,
) -> Result<Json<Profile>, ApiError> {
    let Json(request) =
        body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {language} JSON"))?;
    if request.language.as_deref().is_some_and(|l| !profiles::valid_language(l)) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "language must be a code such as en or pt-BR, or null for off",
        ));
    }
    let _transition = state.transition.lock().await;
    let mut account = require_profile(&state, &id).await?;
    state
        .profiles
        .db
        .set_subtitles(&id, request.language.as_deref())
        .await
        .map_err(internal)?;
    account.profile.subtitles = request.language;
    Ok(Json(account.profile))
}

async fn remove_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _transition = state.transition.lock().await;
    if id == "guest" {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Guest cannot be removed",
        ));
    }
    let account = require_profile(&state, &id).await?;
    if state.profiles.login_status(&id).await.busy() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "close the sign-in window and wait for the login check first",
        ));
    }
    if state.profiles.db.active().await.map_err(internal)?.id == id {
        state.playback.stop().await.map_err(internal)?;
    }
    state.profiles.remove(&account).await.map_err(internal)?;
    Ok(Json(json!({"status": "removed"})))
}

async fn signin(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<crate::profiles::LoginStatus>, ApiError> {
    let _transition = state.transition.lock().await;
    let account = require_profile(&state, &id).await?;
    if id == "guest" {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Guest stays signed out",
        ));
    }
    if state.profiles.login_status(&id).await.busy() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "sign-in is already open or being checked",
        ));
    }
    // Don't rotate cookies while this profile is playing a video.
    if state.profiles.db.active().await.map_err(internal)?.id == id {
        state.playback.stop().await.map_err(internal)?;
    }
    state.profiles.db.invalidate(&id).await.map_err(internal)?;
    state.profiles.signin(account).await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "could not open Firefox, is it installed?",
        )
    })?;
    Ok(Json(state.profiles.login_status(&id).await))
}

/// Close the kiosk so the desktop shows. As a systemd unit it is stopped (the launcher or
/// `systemctl --user start couchtube-kiosk` brings it back); from the AppImage the kiosk
/// Firefox is closed, which makes `AppRun` shut everything else down.
async fn exit_to_desktop(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let active = tokio::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", "couchtube-kiosk"])
        .status()
        .await
        .map(|status| status.success())
        .unwrap_or(false);
    state.playback.stop().await.map_err(internal)?;
    if !active {
        // Only the kiosk Firefox has this profile directory on its command line.
        let closed = tokio::process::Command::new("pkill")
            .args(["-TERM", "-f", "kiosk-firefox"])
            .status()
            .await
            .map(|status| status.success())
            .unwrap_or(false);
        if !closed {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "could not find the kiosk window; close it with Alt+F4",
            ));
        }
        return Ok(Json(json!({"status": "exiting"})));
    }
    // The stop kills the browser that asked, so don't wait for it.
    tokio::process::Command::new("systemctl")
        .args(["--user", "stop", "--no-block", "couchtube-kiosk"])
        .spawn()
        .map_err(|_| ApiError::new(StatusCode::BAD_GATEWAY, "could not run systemctl"))?;
    Ok(Json(json!({"status": "exiting"})))
}

#[derive(Deserialize)]
struct PairingQuery {
    /// `twitch` for a Twitch sign-in; anything else (or nothing) is Google's.
    service: Option<String>,
}

/// Start the phone link before Firefox opens, so the QR code can be scanned first.
async fn start_pairing(
    State(state): State<AppState>,
    Query(query): Query<PairingQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .profiles
        .pairing
        .attach(None)
        .await
        .map_err(internal)?;
    // Say which site this is for before anyone scans, so the phone page words its steps for it.
    if query.service.as_deref() == Some("twitch") {
        state.profiles.pairing.set_flow(crate::pairing::Flow::Twitch).await;
    }
    pairing(State(state)).await
}

async fn cancel_pairing(State(state): State<AppState>) -> Json<serde_json::Value> {
    state.profiles.pairing.cancel().await;
    Json(json!({"status": "ok"}))
}

async fn pairing(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let (url, svg) = state
        .profiles
        .pairing
        .info()
        .await
        .map_err(internal)?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no sign-in window is open"))?;
    let phone = state.profiles.pairing.phone().await;
    Ok(Json(json!({
        "url": url,
        "svg": svg,
        "code": phone.as_ref().map(|p| &p.code),
        "confirmed": phone.as_ref().is_some_and(|p| p.confirmed),
    })))
}

#[derive(Deserialize)]
struct ConfirmBody {
    code: String,
}

/// The user says the phone shows this code. Only the TV (this local API) can say so.
async fn confirm_pairing(
    State(state): State<AppState>,
    Json(body): Json<ConfirmBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.profiles.pairing.confirm(&body.code).await {
        return Err(ApiError::new(StatusCode::CONFLICT, "the phone's code changed: check the new one"));
    }
    Ok(Json(json!({"status": "ok"})))
}

/// The code didn't match: kill the link (and any copy of it) and show a new QR code.
async fn reject_pairing(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    state.profiles.pairing.reset().await.map_err(internal)?;
    Ok(Json(json!({"status": "ok"})))
}

#[derive(Deserialize)]
struct LoginQuery {
    #[serde(default)]
    check: bool,
}

async fn login_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<LoginQuery>,
) -> Result<Json<crate::profiles::LoginStatus>, ApiError> {
    let _transition = state.transition.lock().await;
    let account = require_profile(&state, &id).await?;
    let status = state.profiles.login_status(&id).await;
    if query.check && id != "guest" && !status.busy() {
        state.profiles.start_check(account).await;
    }
    Ok(Json(state.profiles.login_status(&id).await))
}

async fn feed(
    State(state): State<AppState>,
    Path(kind): Path<String>,
    Query(query): Query<PageQuery>,
) -> Result<Response, ApiError> {
    if kind == "foryou" {
        let (account, guest) = {
            let _transition = state.transition.lock().await;
            let account = state.profiles.active().await.map_err(internal)?;
            let guest = state.profiles.account("guest").await.map_err(internal)?.ok_or_else(|| internal(anyhow::anyhow!("guest profile missing")))?;
            (account, guest)
        };
        let mut videos = state
            .feeds
            .foryou(&account.profile.id, &guest, query.page.min(ytdlp::MAX_PAGE), query.refresh)
            .await
            .map_err(|err| {
                tracing::warn!(profile_id=%account.profile.id,"For You failed: {err:#}");
                ApiError::new(StatusCode::BAD_GATEWAY, "could not find videos right now; try again")
            })?;
        annotate(&state, &account.profile.id, &mut videos).await;
        // The sources of For You are cached under Guest, so a refresh of those counts too.
        let stale = state.feeds.served_stale(&account.profile.id) || state.feeds.served_stale("guest");
        return Ok(stale_marker(stale, videos));
    }
    if kind != "continue" && kind != "local" && ytdlp::feed_target(&kind).is_none() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "unknown feed"));
    }
    let account = {
        let _transition = state.transition.lock().await;
        state.profiles.active().await.map_err(internal)?
    };
    let mut videos = state
        .feeds
        .feed(&account, &kind, query.page.min(ytdlp::MAX_PAGE), query.refresh)
        .await
        .map_err(|err| {
            tracing::warn!(profile_id=%account.profile.id,kind,"feed failed: {err:#}");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "could not load this feed; check your connection or sign in again",
            )
        })?;
    annotate(&state, &account.profile.id, &mut videos).await;
    Ok(stale_marker(state.feeds.served_stale(&account.profile.id), videos))
}

/// Adds this profile's started/finished state to a list; a failure only hides the badges.
async fn annotate(state: &AppState, profile: &str, videos: &mut [Video]) {
    if let Err(err) = state.feeds.0.annotate(profile, videos).await {
        tracing::warn!(profile_id=%profile,"could not load watch progress: {err:#}");
    }
}
/// How many videos from the history feed `check` resolves and fetches thumbnails for.
const CHECK_SAMPLE: usize = 3;

/// Reports whether history loads and whether a sample of its videos and thumbnails are available.
async fn check(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let account = {
        let _transition = state.transition.lock().await;
        state.profiles.active().await.map_err(internal)?
    };
    let history = match state.feeds.feed(&account, "history", 0, true).await {
        Ok(videos) => videos,
        Err(err) => {
            tracing::warn!(profile_id=%account.profile.id,"history check failed: {err:#}");
            return Ok(Json(json!({ "history": { "ok": false, "error": "could not load history" } })));
        }
    };
    let sample: Vec<Video> = history.iter().take(CHECK_SAMPLE).cloned().collect();
    let thumbs: Vec<_> = sample
        .iter()
        .map(|v| {
            let url = v.thumb.clone();
            tokio::spawn(async move { ytdlp::check_thumbnail(&url).await })
        })
        .collect();
    let mut items = Vec::new();
    {
        let _request = account.gate.lock().await;
        for video in &sample {
            let ok = ytdlp::check_video(&video.id, account.cookies()).await.is_ok();
            items.push((video.id.clone(), ok));
        }
    }
    let mut results = Vec::new();
    for ((id, video_ok), thumb) in items.into_iter().zip(thumbs) {
        results.push(json!({ "id": id, "video": video_ok, "thumbnail": thumb.await.unwrap_or(false) }));
    }
    Ok(Json(json!({ "history": { "ok": true, "count": history.len() }, "videos": results })))
}

async fn queue(State(state): State<AppState>) -> Result<Json<Vec<Video>>, ApiError> {
    let _transition = state.transition.lock().await;
    let account = state.profiles.active().await.map_err(internal)?;
    state
        .profiles
        .db
        .queue(&account.profile.id)
        .await
        .map(Json)
        .map_err(internal)
}
#[derive(Deserialize)]
struct QueueItem {
    id: String,
}
async fn enqueue(
    State(state): State<AppState>,
    body: Result<Json<QueueItem>, JsonRejection>,
) -> Result<Json<Vec<Video>>, ApiError> {
    let Json(item) =
        body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {id} JSON"))?;
    if !ytdlp::is_video_id(&item.id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid video id"));
    }
    let _transition = state.transition.lock().await;
    let account = state.profiles.active().await.map_err(internal)?;
    state
        .profiles
        .db
        .enqueue(&account.profile.id, &item.id)
        .await
        .map_err(internal)?;
    state
        .profiles
        .db
        .queue(&account.profile.id)
        .await
        .map(Json)
        .map_err(internal)
}
async fn clear_queue(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let _transition = state.transition.lock().await;
    let account = state.profiles.active().await.map_err(internal)?;
    state
        .profiles
        .db
        .dequeue(&account.profile.id, None)
        .await
        .map_err(internal)?;
    Ok(Json(json!({"status":"cleared"})))
}
async fn remove_queue(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !ytdlp::is_video_id(&id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid video id"));
    }
    let _transition = state.transition.lock().await;
    let account = state.profiles.active().await.map_err(internal)?;
    state
        .profiles
        .db
        .dequeue(&account.profile.id, Some(&id))
        .await
        .map_err(internal)?;
    Ok(Json(json!({"status":"removed"})))
}
#[derive(Deserialize)]
struct WatchedBody {
    id: String,
    watched: bool,
}
/// Marks a video watched (or unwatched) for the active profile.
async fn set_watched(
    State(state): State<AppState>,
    body: Result<Json<WatchedBody>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(item) =
        body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {id, watched} JSON"))?;
    if !ytdlp::is_video_id(&item.id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid video id"));
    }
    let account = state.profiles.active().await.map_err(internal)?;
    let db = &state.profiles.db;
    db.set_watched(&account.profile.id, &item.id, item.watched).await.map_err(internal)?;
    db.cache_delete(&account.profile.id, crate::feeds::Feeds::FORYOU_KEY).await.map_err(internal)?;
    Ok(Json(json!({"watched": item.watched})))
}
async fn dismiss(
    State(state): State<AppState>,
    body: Result<Json<QueueItem>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let Json(item) =
        body.map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {id} JSON"))?;
    if !ytdlp::is_video_id(&item.id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid video id"));
    }
    let account = state.profiles.active().await.map_err(internal)?;
    let db = &state.profiles.db;
    db.dismiss(&account.profile.id, &item.id).await.map_err(internal)?;
    db.cache_delete(&account.profile.id, crate::feeds::Feeds::FORYOU_KEY).await.map_err(internal)?;
    Ok(Json(json!({"status":"dismissed"})))
}
async fn seeds(State(state): State<AppState>) -> Result<Json<Vec<crate::db::Seed>>, ApiError> {
    let account = state.profiles.active().await.map_err(internal)?;
    state.profiles.db.seeds(&account.profile.id).await.map(Json).map_err(internal)
}
#[derive(Deserialize)]
struct NewSeed {
    kind: String,
    value: String,
    label: Option<String>,
}
/// Turns what the user typed into a stored seed: a theme is free text, a video is a pasted link or id.
fn parse_seed(kind: &str, value: &str, label: Option<&str>) -> Result<(String, String), ApiError> {
    let bad = |message: &'static str| ApiError::new(StatusCode::BAD_REQUEST, message);
    match kind {
        "theme" => {
            let theme = value.split_whitespace().collect::<Vec<_>>().join(" ");
            if theme.is_empty() || theme.chars().count() > 80 {
                return Err(bad("a theme must be 1 to 80 characters"));
            }
            Ok((theme.clone(), theme))
        }
        "video" => {
            let id = crate::remote::video_id(value).ok_or_else(|| bad("expected a YouTube link or video id"))?;
            Ok((id.clone(), id))
        }
        "channel" => {
            let id = value.trim();
            if !ytdlp::is_channel_id(id) {
                return Err(bad("invalid channel id"));
            }
            let name = label.map(|l| l.chars().filter(|c| !c.is_control()).take(80).collect::<String>());
            Ok((id.to_string(), name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| id.to_string())))
        }
        "exclude" => {
            let word = value.trim().trim_matches('"').split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
            if word.is_empty() || word.chars().count() > 40 {
                return Err(bad("an exclusion must be 1 to 40 characters"));
            }
            Ok((word.clone(), word))
        }
        _ => Err(bad("kind must be theme, video, channel or exclude")),
    }
}
async fn add_seed(
    State(state): State<AppState>,
    body: Result<Json<NewSeed>, JsonRejection>,
) -> Result<Json<Vec<crate::db::Seed>>, ApiError> {
    let Json(seed) = body
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "expected {kind, value} JSON"))?;
    let (value, label) = parse_seed(&seed.kind, &seed.value, seed.label.as_deref())?;
    let account = state.profiles.active().await.map_err(internal)?;
    let db = &state.profiles.db;
    db.add_seed(&account.profile.id, &seed.kind, &value, &label).await.map_err(internal)?;
    db.cache_delete(&account.profile.id, crate::feeds::Feeds::FORYOU_KEY).await.map_err(internal)?;
    db.seeds(&account.profile.id).await.map(Json).map_err(internal)
}
async fn remove_seed(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<crate::db::Seed>>, ApiError> {
    let account = state.profiles.active().await.map_err(internal)?;
    let db = &state.profiles.db;
    db.remove_seed(&account.profile.id, id).await.map_err(internal)?;
    db.cache_delete(&account.profile.id, crate::feeds::Feeds::FORYOU_KEY).await.map_err(internal)?;
    db.seeds(&account.profile.id).await.map(Json).map_err(internal)
}
async fn next(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let _transition = state.transition.lock().await;
    let account = state.profiles.active().await.map_err(internal)?;
    if state
        .profiles
        .login_status(&account.profile.id)
        .await
        .busy()
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "close the sign-in window and wait for the login check first",
        ));
    }
    let playing = state.playback.next(account).await.map_err(internal)?;
    Ok(Json(json!({"playing":playing})))
}

/// The TV's view of the phone remote: switched on or off, paired phones and any pairing in progress.
async fn remote_info(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let remote = &state.remote;
    let pairing = remote.pairing_info().await.map_err(internal)?;
    let phone = remote.phone_code().await;
    Ok(Json(json!({
        "enabled": remote.running().await,
        "devices": remote.device_count().await,
        "url": pairing.as_ref().map(|p| &p.0),
        "svg": pairing.as_ref().map(|p| &p.1),
        "code": phone.as_ref().map(|p| &p.0),
        "confirmed": phone.as_ref().is_some_and(|p| p.1),
    })))
}

#[derive(Deserialize)]
struct RemoteSwitch {
    enabled: bool,
}

async fn set_remote(
    State(state): State<AppState>,
    Json(body): Json<RemoteSwitch>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.remote.set_enabled(body.enabled, state.clone()).await.map_err(|err| {
        tracing::error!("phone remote switch failed: {err:#}");
        ApiError::new(StatusCode::BAD_GATEWAY, "could not open the remote's port")
    })?;
    remote_info(State(state)).await
}

async fn remote_pair(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    if state.remote.start_pairing().await.map_err(internal)?.is_none() {
        return Err(ApiError::new(StatusCode::CONFLICT, "turn the phone remote on first"));
    }
    remote_info(State(state)).await
}

async fn remote_confirm(
    State(state): State<AppState>,
    Json(body): Json<ConfirmBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.remote.confirm(&body.code).await.map_err(internal)? {
        return Err(ApiError::new(StatusCode::CONFLICT, "the phone's code changed: check the new one"));
    }
    Ok(Json(json!({"status": "ok"})))
}

async fn remote_reject(State(state): State<AppState>) -> Json<serde_json::Value> {
    state.remote.reject().await;
    Json(json!({"status": "ok"}))
}

async fn remote_forget(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    state.remote.forget_devices().await.map_err(internal)?;
    Ok(Json(json!({"status": "ok"})))
}

/// Open YouTube TV in its own Firefox window as the current profile.
async fn youtube_tv(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let _transition = state.transition.lock().await;
    let account = state.profiles.active().await.map_err(internal)?;
    if state.profiles.youtube_tv_open() || state.profiles.login_status(&account.profile.id).await.busy() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "a Firefox window for this profile is already open: close it first",
        ));
    }
    state.playback.stop().await.map_err(internal)?;
    state.profiles.youtube_tv(account).await.map_err(|err| {
        tracing::error!("could not open YouTube TV: {err:#}");
        ApiError::new(StatusCode::BAD_GATEWAY, "could not open Firefox")
    })?;
    Ok(Json(json!({"status": "opening"})))
}

async fn tv_power_available() -> Json<serde_json::Value> {
    Json(json!({"available": crate::cec::available().await}))
}

#[derive(Deserialize)]
struct TvPower {
    on: bool,
}

/// Someone pressed a key: wakes the TV over HDMI-CEC if the keyboard had been idle. `{woke}`.
async fn wake_tv() -> Json<serde_json::Value> {
    Json(json!({"woke": crate::cec::activity().await}))
}

/// Switch the TV on or into standby over HDMI-CEC.
async fn tv_power(Json(body): Json<TvPower>) -> Result<Json<serde_json::Value>, ApiError> {
    if !body.on {
        // The next key, however soon, should bring the TV back.
        crate::cec::forget_activity();
    }
    crate::cec::power(body.on).await.map_err(|err| {
        tracing::warn!("HDMI-CEC failed: {err:#}");
        ApiError::new(StatusCode::BAD_GATEWAY, "the TV did not respond over HDMI-CEC")
    })?;
    Ok(Json(json!({"status": "ok"})))
}
