mod api;
mod cec;
mod db;
mod discover;
mod feeds;
mod gql;
mod helix;
mod lyrics;
mod movies;
mod movies_db;
mod movies_library;
mod movies_subs;
mod movies_tmdb;
mod music;
mod music_cache;
mod music_db;
mod music_player;
mod music_queue;
mod music_yt;
mod pairing;
mod playback;
mod player;
mod profiles;
mod remote;
mod svt;
mod tvp;
mod thumbs;
mod twitch;
mod twitch_adblock;
mod ytdlp;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result};
use axum::Router;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

const DEFAULT_PORT: u16 = 7878;
const DEFAULT_PAIR_PORT: u16 = 7879;
const DEFAULT_REMOTE_PORT: u16 = 7880;

/// The pages (`index.html`, the player pages) must never come from the browser's cache, or an
/// updated CouchTube keeps showing the old screens. Only Vite's content-hashed files in `/assets/`
/// may be kept, since a new build gives them new names. API answers set their own headers.
async fn frontend_caching(request: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let path = request.uri().path().to_owned();
    let mut response = next.run(request).await;
    if !path.starts_with("/api/") && !response.headers().contains_key(axum::http::header::CACHE_CONTROL) {
        let value = if path.starts_with("/assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
        response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static(value));
    }
    response
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| "couchtube=info".into()),
        )
        .init();

    let port = match std::env::var("COUCHTUBE_PORT") {
        Ok(p) => p.parse().context("COUCHTUBE_PORT must be a port number")?,
        Err(_) => DEFAULT_PORT,
    };
    let frontend_dir: PathBuf = std::env::var_os("COUCHTUBE_FRONTEND")
        .map(Into::into)
        .unwrap_or_else(|| "frontend/dist".into());

    // Unknown paths get index.html so the frontend can handle its own routes.
    let frontend =
        ServeDir::new(&frontend_dir).fallback(ServeFile::new(frontend_dir.join("index.html")));

    let player_config = std::env::var_os("COUCHTUBE_MPV_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| "config/mpv".into());
    let player = player::Player::new(player_config)?;
    // Videos play in the CouchTube window unless COUCHTUBE_PLAYER=mpv; mpv remains the fallback.
    if std::env::var("COUCHTUBE_PLAYER").as_deref() != Ok("mpv") {
        player.use_browser().await;
    }
    let data_dir = match std::env::var_os("COUCHTUBE_DATA_DIR") {
        Some(path) => PathBuf::from(path),
        None => std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").expect("HOME must be set"))
                    .join(".local/share")
            })
            .join("couchtube"),
    };
    // Two backends must never share the SQLite DB or the Firefox profiles.
    std::fs::create_dir_all(&data_dir).context("could not create the data directory")?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(data_dir.join("couchtube.lock"))
        .context("could not open the lock file")?;
    if let Err(std::fs::TryLockError::WouldBlock) = lock.try_lock() {
        anyhow::bail!("CouchTube is already running (lock held on {}/couchtube.lock)", data_dir.display());
    }
    // The kiosk Firefox shows the video player, so it may start videos without a click.
    let kiosk_profile = data_dir.join("kiosk-firefox");
    std::fs::create_dir_all(&kiosk_profile).context("could not create the kiosk profile")?;
    std::fs::write(
        kiosk_profile.join("user.js"),
        // The cookie and tracking prefs let Twitch's chat embed (a third-party iframe on 127.0.0.1) load its
        // storage and cookies; with Firefox's default tracking protection it stays blank.
        "user_pref(\"media.autoplay.default\", 0);\nuser_pref(\"media.autoplay.blocking_policy\", 0);\n\
         user_pref(\"network.cookie.cookieBehavior\", 0);\n\
         user_pref(\"privacy.trackingprotection.enabled\", false);\n\
         user_pref(\"privacy.trackingprotection.socialtracking.enabled\", false);\n\
         user_pref(\"privacy.partition.network_state\", false);\n\
         user_pref(\"extensions.autoDisableScopes\", 14);\n\
         user_pref(\"browser.contentblocking.category\", \"custom\");\n",
    )
    .context("could not write the kiosk preferences")?;
    let twitch_adblock = std::sync::Arc::new(twitch_adblock::Adblock::new(kiosk_profile, port));
    if let Err(error) = twitch_adblock.resume().await {
        tracing::warn!("Could not restore Twitch ad blocking: {error:#}");
    }
    let pair_port = match std::env::var("COUCHTUBE_PAIR_PORT") {
        Ok(p) => p.parse().context("COUCHTUBE_PAIR_PORT must be a port number")?,
        Err(_) => DEFAULT_PAIR_PORT,
    };
    let pairing = pairing::Pairing::new(pair_port);
    let thumbs_dir = data_dir.join("thumbs");
    let music_dir = data_dir.clone();
    let profiles = profiles::Profiles::open(data_dir, pairing.clone())?;
    let thumbs = thumbs::Thumbs::new(thumbs_dir, profiles.db.clone())?;
    let playback = playback::Playback::new(player.clone(), profiles.db.clone());
    let remote_port = match std::env::var("COUCHTUBE_REMOTE_PORT") {
        Ok(p) => p.parse().context("COUCHTUBE_REMOTE_PORT must be a port number")?,
        Err(_) => DEFAULT_REMOTE_PORT,
    };
    let remote = remote::Remote::new(profiles.db.clone(), remote_port);
    let music = music::Music::new(profiles.db.clone(), &music_dir).await?;
    let movies = movies::Movies::new(profiles.db.clone(), &music_dir).await?;
    let state = api::AppState {
        music: music.clone(),
        remote: remote.clone(),
        playback: playback.clone(),
        feeds: feeds::Feeds::new(profiles.db.clone(), thumbs.clone()),
        thumbs,
        profiles,
        transition: Default::default(),
        twitch: twitch::Source::from_env(),
        svt: svt::Svt::from_env(),
        tvp: tvp::Tvp::from_env(),
        movies,
        twitch_adblock,
    };
    remote.resume(state.clone()).await;
    let tracked = state.clone();
    let monitor = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
        loop {
            interval.tick().await;
            let _transition = tracked.transition.lock().await;
            if let Err(err) = tracked.playback.tick().await {
                tracing::error!("playback tracking failed: {err:#}");
            }
            if tracked.playback.player.take_subs_request().await {
                tokio::spawn(movies::subs_for_playing(tracked.clone()));
            }
        }
    });
    let music_ticker = music.clone();
    let music_monitor = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
        loop {
            interval.tick().await;
            music_ticker.tick().await;
        }
    });
    let app = Router::new()
        .nest("/api", api::router(state))
        .fallback_service(frontend)
        .layer(axum::middleware::from_fn(frontend_caching))
        .layer(axum::middleware::from_fn_with_state(port, api::require_local_host))
        .layer(TraceLayer::new_for_http());

    // Loopback only: the API starts processes and will hold account logins.
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("could not listen on {addr}"))?;
    tracing::info!(
        "listening on http://{addr}, frontend from {}",
        frontend_dir.display()
    );

    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let ctrl_c = tokio::signal::ctrl_c();
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("could not install SIGTERM handler");
            tokio::select! { _ = ctrl_c => {}, _ = terminate.recv() => {} }
        })
        .await;
    monitor.abort();
    music_monitor.abort();
    music.stop().await;
    pairing.end().await;
    remote.end().await;
    playback.stop().await?;
    result?;
    Ok(())
}
