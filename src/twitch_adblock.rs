//! VAFT for CouchTube's kiosk Firefox profile.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::{fs, process::Command, sync::Mutex};

use crate::api::{ApiError, AppState, internal};

const UBLOCK: &str = "uBlock0@raymondhill.net";
const UBLOCK_URL: &str =
    "https://addons.mozilla.org/firefox/downloads/latest/ublock-origin/latest.xpi";
const VAFT_URL: &str = "https://raw.githubusercontent.com/ryanbr/TwitchAdSolutions/9204362074792fe3f554723f31b63aedc60db54d/vaft/vaft-ublock-origin.js";
const HEADER: &str = "twitch-videoad.js text/javascript";
const ENABLED_PARENT: &str = "couchtube-vaft.invalid";

pub struct Adblock {
    profile: PathBuf,
    port: u16,
    lock: Mutex<()>,
}

impl Adblock {
    pub fn new(profile: PathBuf, port: u16) -> Self {
        Self {
            profile,
            port,
            lock: Mutex::new(()),
        }
    }

    fn marker(&self) -> PathBuf {
        self.profile.join("twitch-adblock-enabled")
    }

    fn script(&self) -> PathBuf {
        self.profile.join("twitch-vaft.js")
    }

    fn manifest(&self) -> PathBuf {
        self.profile
            .join("home/.mozilla/managed-storage")
            .join(format!("{UBLOCK}.json"))
    }

    /// Refresh the local resource URL on startup in case CouchTube's port changed.
    pub async fn update_manifest(&self) -> Result<()> {
        let path = self.manifest();
        let data = json!({
            "name": UBLOCK,
            "type": "storage",
            "description": "CouchTube Twitch ad blocking",
            "data": {
                "advancedSettings": [["userResourcesLocation", format!("http://127.0.0.1:{}/api/twitch/vaft.js", self.port)]],
                "toOverwrite": { "filters": ["player.twitch.tv##+js(twitch-videoad)"] }
            }
        });
        fs::create_dir_all(path.parent().unwrap()).await?;
        write_atomic(&path, &serde_json::to_vec(&data)?).await
    }

    async fn install(&self) -> Result<bool> {
        if self.manifest().is_file() && self.script().is_file() {
            return Ok(false);
        }

        let script = download(VAFT_URL).await?;
        let (header, code) = std::str::from_utf8(&script)?
            .split_once('\n')
            .context("VAFT resource is missing its header")?;
        ensure!(
            header.trim_end() == HEADER,
            "unexpected VAFT resource header"
        );
        // The extra parent value travels in the Twitch iframe URL and lets the app switch
        // VAFT off immediately, even when uBlock Origin has cached the resource.
        let script = format!(
            "{HEADER}\nif (new URLSearchParams(location.search).getAll('parent').includes('{ENABLED_PARENT}')) {{\n{}\n}}\n",
            code.trim_end()
        );
        write_atomic(&self.script(), script.as_bytes()).await?;

        let extensions = self.profile.join("extensions");
        let addon = extensions.join(format!("{UBLOCK}.xpi"));
        if !addon.is_file() {
            let xpi = download(UBLOCK_URL).await?;
            ensure!(
                xpi.starts_with(b"PK\x03\x04"),
                "unexpected uBlock Origin download"
            );
            fs::create_dir_all(extensions).await?;
            write_atomic(&addon, &xpi).await?;
        }
        self.update_manifest().await?;
        Ok(true)
    }

    pub async fn resume(&self) -> Result<()> {
        if self.manifest().is_file() {
            self.update_manifest().await?;
        }
        Ok(())
    }
}

async fn download(url: &str) -> Result<Vec<u8>> {
    let output = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--max-time",
            "25",
            "--proto",
            "=https",
            url,
        ])
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "download failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, bytes).await?;
    fs::rename(temporary, path).await?;
    Ok(())
}

#[derive(Serialize)]
struct Setting {
    enabled: bool,
    parent: Option<&'static str>,
    restart_required: bool,
}

#[derive(Deserialize)]
struct Change {
    enabled: bool,
}

fn setting(enabled: bool, restart_required: bool) -> Setting {
    Setting {
        enabled,
        parent: enabled.then_some(ENABLED_PARENT),
        restart_required,
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/twitch/ad-blocking", get(get_setting).put(change_setting))
        .route("/twitch/vaft.js", get(script))
}

async fn get_setting(State(state): State<AppState>) -> Json<Setting> {
    Json(setting(state.twitch_adblock.marker().is_file(), false))
}

async fn change_setting(
    State(state): State<AppState>,
    Json(change): Json<Change>,
) -> Result<Json<Setting>, ApiError> {
    let adblock = &state.twitch_adblock;
    let _guard = adblock.lock.lock().await;
    let marker = adblock.marker();
    let mut restart_required = false;
    if change.enabled {
        restart_required = adblock.install().await.map_err(|error| {
            tracing::warn!("Twitch ad blocking setup failed: {error:#}");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "Could not set up Twitch ad blocking. Try again.",
            )
        })?;
        write_atomic(&marker, b"").await.map_err(internal)?;
    } else if marker.is_file() {
        fs::remove_file(marker)
            .await
            .map_err(|error| internal(error.into()))?;
    }
    Ok(Json(setting(change.enabled, restart_required)))
}

async fn script(State(state): State<AppState>) -> impl IntoResponse {
    match fs::read(state.twitch_adblock.script()).await {
        Ok(content) => ([("content-type", "text/plain; charset=utf-8")], content).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
