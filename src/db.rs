//! Small SQLite store. All database work runs off the async executor.
use crate::ytdlp::Video;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Serialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub color: String,
    /// Preferred subtitle language (for example `en`); `None` keeps subtitles off.
    pub subtitles: Option<String>,
}

/// A Twitch profile. Twitch profiles are a separate list from the YouTube `Profile`s: they share
/// no ids, caches or settings, and removing one never touches the other.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TwitchProfile {
    pub id: String,
    pub name: String,
    pub color: String,
}

/// One thing the user told "For You" to learn from: a theme, a video or a channel.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Seed {
    pub id: i64,
    pub kind: String,
    pub value: String,
    pub label: String,
}

/// How long after it expired a cached list may still be shown (while a fresh one is fetched).
pub const STALE_SECS: i64 = 7 * 86_400;

#[derive(Clone)]
pub struct Database(Arc<Mutex<Connection>>);

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
            CREATE TABLE IF NOT EXISTS profiles (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS videos (
                profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL, json TEXT NOT NULL, PRIMARY KEY(profile_id, video_id)
            );
            CREATE TABLE IF NOT EXISTS progress (
                profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL, position REAL NOT NULL, duration REAL,
                watched REAL NOT NULL DEFAULT 0, marked INTEGER NOT NULL DEFAULT 0,
                completed INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY(profile_id, video_id)
            );
            CREATE TABLE IF NOT EXISTS queue (
                position INTEGER PRIMARY KEY AUTOINCREMENT,
                profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL, UNIQUE(profile_id, video_id)
            );
            CREATE TABLE IF NOT EXISTS feed_cache (
                profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                cache_key TEXT NOT NULL, json TEXT NOT NULL, expires_at INTEGER NOT NULL,
                PRIMARY KEY(profile_id, cache_key)
            );
            CREATE TABLE IF NOT EXISTS seeds (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                kind TEXT NOT NULL CHECK (kind IN ('theme','video','channel','exclude')),
                value TEXT NOT NULL, label TEXT NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                UNIQUE(profile_id, kind, value)
            );
            CREATE TABLE IF NOT EXISTS dismissed (
                profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL, channel_id TEXT,
                created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY(profile_id, video_id)
            );
            CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS remote_devices (
                token_hash TEXT PRIMARY KEY, created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS twitch_profiles (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS twitch_progress (
                profile_id TEXT NOT NULL REFERENCES twitch_profiles(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL, position REAL NOT NULL, duration REAL,
                completed INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY(profile_id, video_id)
            );
            INSERT OR IGNORE INTO twitch_profiles(id, name, color) VALUES ('guest', 'Guest', '#707887');
            CREATE TABLE IF NOT EXISTS svt_progress (
                video_id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '', art TEXT NOT NULL DEFAULT '',
                position REAL NOT NULL DEFAULT 0, duration REAL, completed INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS movie_folders (
                path TEXT PRIMARY KEY, added_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS movie_progress (
                item_id TEXT PRIMARY KEY, position REAL NOT NULL DEFAULT 0, duration REAL,
                completed INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS movie_sub_delay (
                item_id TEXT PRIMARY KEY, seconds REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS movie_meta (
                key TEXT PRIMARY KEY, json TEXT, fetched_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS music_profiles (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL,
                created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS music_tracks (
                video_id TEXT PRIMARY KEY, title TEXT NOT NULL, artist TEXT, duration_secs INTEGER,
                thumbnail_url TEXT, file_path TEXT, downloaded_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS music_playlists (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                profile_id TEXT NOT NULL REFERENCES music_profiles(id) ON DELETE CASCADE,
                name TEXT NOT NULL, created_at INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS music_playlist_tracks (
                playlist_id INTEGER NOT NULL REFERENCES music_playlists(id) ON DELETE CASCADE,
                position INTEGER NOT NULL, video_id TEXT NOT NULL REFERENCES music_tracks(video_id),
                PRIMARY KEY(playlist_id, position)
            );
            CREATE TABLE IF NOT EXISTS music_favorites (
                profile_id TEXT NOT NULL REFERENCES music_profiles(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL REFERENCES music_tracks(video_id),
                added_at INTEGER NOT NULL DEFAULT (unixepoch()), PRIMARY KEY(profile_id, video_id)
            );
            CREATE TABLE IF NOT EXISTS music_history (
                profile_id TEXT NOT NULL REFERENCES music_profiles(id) ON DELETE CASCADE,
                video_id TEXT NOT NULL REFERENCES music_tracks(video_id),
                played_at INTEGER NOT NULL DEFAULT (unixepoch()), PRIMARY KEY(profile_id, video_id)
            );
            CREATE TABLE IF NOT EXISTS music_lyrics (
                video_id TEXT PRIMARY KEY, synced TEXT, plain TEXT, fetched_at INTEGER NOT NULL
            );
            INSERT OR IGNORE INTO music_profiles(id, name, color) VALUES ('guest', 'Guest', '#707887');
            INSERT OR IGNORE INTO settings(key, value) VALUES ('music_active_profile', 'guest');
            INSERT OR IGNORE INTO settings(key, value) VALUES ('twitch_active_profile', 'guest');
            INSERT OR IGNORE INTO profiles(id, name, color) VALUES ('guest', 'Guest', '#707887');
            INSERT OR IGNORE INTO settings(key, value) VALUES ('active_profile', 'guest');",
        )?;
        // Older databases only allow theme, video and channel seeds; rebuild the table to add exclusions.
        let old_seeds = connection
            .query_row("SELECT sql FROM sqlite_master WHERE type='table' AND name='seeds'", [], |r| r.get::<_, String>(0))?
            .contains("'channel')");
        if old_seeds {
            connection.execute_batch(
                "BEGIN;
                ALTER TABLE seeds RENAME TO seeds_old;
                CREATE TABLE seeds (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                    kind TEXT NOT NULL CHECK (kind IN ('theme','video','channel','exclude')),
                    value TEXT NOT NULL, label TEXT NOT NULL,
                    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    UNIQUE(profile_id, kind, value)
                );
                INSERT INTO seeds(id,profile_id,kind,value,label,created_at) SELECT id,profile_id,kind,value,label,created_at FROM seeds_old;
                DROP TABLE seeds_old;
                COMMIT;",
            )?;
        }
        let has_subtitles = connection
            .prepare("SELECT 1 FROM pragma_table_info('profiles') WHERE name = 'subtitles'")?
            .exists([])?;
        if !has_subtitles {
            connection.execute("ALTER TABLE profiles ADD COLUMN subtitles TEXT", [])?;
        }
        Ok(Self(Arc::new(Mutex::new(connection))))
    }

    pub(crate) async fn with<T, F>(&self, operation: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let database = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut connection = database
                .0
                .lock()
                .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
            operation(&mut connection)
        })
        .await
        .context("database task failed")?
    }

    pub async fn list(&self) -> Result<Vec<Profile>> {
        self.with(|db| {
            let mut statement = db.prepare(
                "SELECT id, name, color, subtitles FROM profiles ORDER BY id != 'guest', created_at, rowid",
            )?;
            Ok(statement
                .query_map([], |r| {
                    Ok(Profile {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        color: r.get(2)?,
                        subtitles: r.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn get(&self, id: &str) -> Result<Option<Profile>> {
        let id = id.to_owned();
        self.with(move |db| {
            Ok(db
                .query_row(
                    "SELECT id, name, color, subtitles FROM profiles WHERE id = ?1",
                    [id],
                    |r| {
                        Ok(Profile {
                            id: r.get(0)?,
                            name: r.get(1)?,
                            color: r.get(2)?,
                            subtitles: r.get(3)?,
                        })
                    },
                )
                .optional()?)
        })
        .await
    }

    pub async fn create(&self, name: &str, color: &str) -> Result<Profile> {
        let name = name.to_owned();
        let color = color.to_owned();
        self.with(move |db| {
            let id: String = db.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?;
            db.execute(
                "INSERT INTO profiles(id, name, color) VALUES (?1, ?2, ?3)",
                params![id, name, color],
            )?;
            Ok(Profile { id, name, color, subtitles: None })
        })
        .await
    }

    pub async fn set_subtitles(&self, id: &str, language: Option<&str>) -> Result<()> {
        let id = id.to_owned();
        let language = language.map(str::to_owned);
        self.with(move |db| {
            db.execute("UPDATE profiles SET subtitles = ?2 WHERE id = ?1", params![id, language])?;
            Ok(())
        })
        .await
    }

    pub async fn remote_enabled(&self) -> Result<bool> {
        self.with(|db| {
            Ok(db
                .query_row("SELECT value FROM settings WHERE key = 'remote_enabled'", [], |r| r.get::<_, String>(0))
                .optional()?
                .is_some_and(|v| v == "1"))
        })
        .await
    }

    pub async fn set_remote_enabled(&self, enabled: bool) -> Result<()> {
        self.with(move |db| {
            db.execute(
                "INSERT INTO settings(key, value) VALUES ('remote_enabled', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
                [if enabled { "1" } else { "0" }],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn add_device(&self, token_hash: &str) -> Result<()> {
        let hash = token_hash.to_owned();
        self.with(move |db| { db.execute("INSERT OR IGNORE INTO remote_devices(token_hash) VALUES (?1)", [hash])?; Ok(()) }).await
    }

    pub async fn has_device(&self, token_hash: &str) -> Result<bool> {
        let hash = token_hash.to_owned();
        self.with(move |db| Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM remote_devices WHERE token_hash = ?1)", [hash], |r| r.get(0))?)).await
    }

    pub async fn device_count(&self) -> Result<u32> {
        self.with(|db| Ok(db.query_row("SELECT COUNT(*) FROM remote_devices", [], |r| r.get(0))?)).await
    }

    pub async fn clear_devices(&self) -> Result<()> {
        self.with(|db| { db.execute("DELETE FROM remote_devices", [])?; Ok(()) }).await
    }

    pub async fn active(&self) -> Result<Profile> {
        self.with(|db| Ok(db.query_row("SELECT p.id, p.name, p.color, p.subtitles FROM profiles p JOIN settings s ON s.value = p.id WHERE s.key = 'active_profile'", [],
            |r| Ok(Profile { id: r.get(0)?, name: r.get(1)?, color: r.get(2)?, subtitles: r.get(3)? }))?)).await
    }

    pub async fn select(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.with(move |db| {
            let exists: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM profiles WHERE id = ?1)",
                [&id],
                |r| r.get(0),
            )?;
            if !exists {
                bail!("no such profile");
            }
            db.execute(
                "UPDATE settings SET value = ?1 WHERE key = 'active_profile'",
                [id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn remove(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.with(move |db| {
            if id == "guest" {
                bail!("Guest cannot be removed");
            }
            let transaction = db.transaction()?;
            transaction.execute(
                "UPDATE settings SET value = 'guest' WHERE key = 'active_profile' AND value = ?1",
                [&id],
            )?;
            transaction.execute("DELETE FROM profiles WHERE id = ?1", [id])?;
            transaction.commit()?;
            Ok(())
        })
        .await
    }

    /// The service the user chose last (`youtube`, `twitch` or `music`); `None` before the first choice.
    pub async fn mode(&self) -> Result<Option<String>> {
        self.with(|db| {
            Ok(db.query_row("SELECT value FROM settings WHERE key = 'mode'", [], |r| r.get(0)).optional()?)
        })
        .await
    }

    pub async fn set_mode(&self, mode: &str) -> Result<()> {
        let mode = mode.to_owned();
        self.with(move |db| {
            db.execute(
                "INSERT INTO settings(key, value) VALUES ('mode', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1",
                [mode],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn twitch_list(&self) -> Result<Vec<TwitchProfile>> {
        self.with(|db| {
            let mut statement = db.prepare(
                "SELECT id, name, color FROM twitch_profiles ORDER BY id != 'guest', created_at, rowid",
            )?;
            Ok(statement
                .query_map([], |r| Ok(TwitchProfile { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? }))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn twitch_get(&self, id: &str) -> Result<Option<TwitchProfile>> {
        let id = id.to_owned();
        self.with(move |db| {
            Ok(db
                .query_row("SELECT id, name, color FROM twitch_profiles WHERE id = ?1", [id], |r| {
                    Ok(TwitchProfile { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? })
                })
                .optional()?)
        })
        .await
    }

    pub async fn twitch_create(&self, name: &str, color: &str) -> Result<TwitchProfile> {
        let name = name.to_owned();
        let color = color.to_owned();
        self.with(move |db| {
            let id: String = db.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?;
            db.execute("INSERT INTO twitch_profiles(id, name, color) VALUES (?1, ?2, ?3)", params![id, name, color])?;
            Ok(TwitchProfile { id, name, color })
        })
        .await
    }

    pub async fn twitch_active(&self) -> Result<TwitchProfile> {
        self.with(|db| {
            Ok(db.query_row(
                "SELECT p.id, p.name, p.color FROM twitch_profiles p JOIN settings s ON s.value = p.id WHERE s.key = 'twitch_active_profile'",
                [],
                |r| Ok(TwitchProfile { id: r.get(0)?, name: r.get(1)?, color: r.get(2)? }),
            )?)
        })
        .await
    }

    pub async fn twitch_select(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.with(move |db| {
            let exists: bool =
                db.query_row("SELECT EXISTS(SELECT 1 FROM twitch_profiles WHERE id = ?1)", [&id], |r| r.get(0))?;
            if !exists {
                bail!("no such Twitch profile");
            }
            db.execute("UPDATE settings SET value = ?1 WHERE key = 'twitch_active_profile'", [id])?;
            Ok(())
        })
        .await
    }

    pub async fn twitch_remove(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.with(move |db| {
            if id == "guest" {
                bail!("Guest cannot be removed");
            }
            let transaction = db.transaction()?;
            transaction.execute(
                "UPDATE settings SET value = 'guest' WHERE key = 'twitch_active_profile' AND value = ?1",
                [&id],
            )?;
            transaction.execute("DELETE FROM twitch_profiles WHERE id = ?1", [id])?;
            transaction.commit()?;
            Ok(())
        })
        .await
    }

    /// Like `cache_get`, but an expired entry is returned too (for up to `STALE_SECS` after it
    /// expired) with `false` for "still fresh". The caller shows it at once and refreshes it.
    pub async fn cache_get_stale(&self, profile: &str, key: &str) -> Result<Option<(String, bool)>> {
        let profile = profile.to_owned();
        let key = key.to_owned();
        self.with(move |db| Ok(db.query_row(
            "SELECT json, expires_at > unixepoch() FROM feed_cache WHERE profile_id=?1 AND cache_key=?2 AND expires_at > unixepoch() - ?3",
            params![profile, key, STALE_SECS],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
        ).optional()?)).await
    }

    /// The thumbnail address stored for a video (any profile's copy: it is the same picture).
    pub async fn thumb_url(&self, id: &str) -> Result<Option<String>> {
        let id = id.to_owned();
        self.with(move |db| Ok(db.query_row(
            "SELECT json_extract(json, '$.thumb') FROM videos WHERE video_id=?1 LIMIT 1",
            [id],
            |r| r.get::<_, Option<String>>(0),
        ).optional()?.flatten())).await
    }

    pub async fn cache_get(&self, profile: &str, key: &str) -> Result<Option<String>> {
        let profile = profile.to_owned();
        let key = key.to_owned();
        self.with(move |db| Ok(db.query_row("SELECT json FROM feed_cache WHERE profile_id=?1 AND cache_key=?2 AND expires_at > unixepoch()", params![profile, key], |r| r.get(0)).optional()?)).await
    }

    pub async fn cache_put(
        &self,
        profile: &str,
        key: &str,
        json: String,
        seconds: u32,
        videos: Vec<Video>,
    ) -> Result<()> {
        let profile = profile.to_owned();
        let key = key.to_owned();
        self.with(move |db| {
            let tx = db.transaction()?;
            for video in videos {
                tx.execute("INSERT INTO videos VALUES (?1,?2,?3) ON CONFLICT(profile_id,video_id) DO UPDATE SET json=excluded.json", params![profile, video.id, serde_json::to_string(&video)?])?;
            }
            tx.execute("INSERT INTO feed_cache VALUES (?1,?2,?3,unixepoch()+?4) ON CONFLICT(profile_id,cache_key) DO UPDATE SET json=excluded.json,expires_at=excluded.expires_at", params![profile,key,json,seconds])?;
            // Bound search/channel cache growth. Expired entries stay for `STALE_SECS` so they can be shown while they refresh.
            tx.execute("DELETE FROM feed_cache WHERE profile_id=?1 AND (expires_at <= unixepoch() - ?2 OR (cache_key NOT LIKE 'feed:%' AND cache_key NOT IN (SELECT cache_key FROM feed_cache WHERE profile_id=?1 AND cache_key NOT LIKE 'feed:%' ORDER BY expires_at DESC LIMIT 100)))", params![&profile, STALE_SECS])?;
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn invalidate(&self, profile: &str) -> Result<()> {
        let profile = profile.to_owned();
        self.with(move |db| {
            db.execute("DELETE FROM feed_cache WHERE profile_id=?1", [profile])?;
            Ok(())
        })
        .await
    }

    pub async fn video(&self, profile: &str, id: &str) -> Result<Video> {
        let profile = profile.to_owned();
        let id = id.to_owned();
        self.with(move |db| {
            let json: Option<String> = db
                .query_row(
                    "SELECT json FROM videos WHERE profile_id=?1 AND video_id=?2",
                    params![profile, id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(match json {
                Some(json) => serde_json::from_str(&json)?,
                None => Video::placeholder(&id),
            })
        })
        .await
    }

    /// Marks a video finished for this profile (kept in History, left out of Continue and For You),
    /// or clears its progress so it counts as unwatched again. Nothing is sent to YouTube.
    pub async fn set_watched(&self, profile: &str, id: &str, watched: bool) -> Result<()> {
        if !watched {
            let (profile, id) = (profile.to_owned(), id.to_owned());
            return self
                .with(move |db| {
                    db.execute("DELETE FROM progress WHERE profile_id=?1 AND video_id=?2", params![profile, id])?;
                    Ok(())
                })
                .await;
        }
        let video = self.video(profile, id).await?;
        let duration = video.duration.filter(|d| *d > 0.0);
        self.save_progress(profile, video, duration.unwrap_or(0.0), duration, 0.0, true).await
    }

    pub async fn save_progress(
        &self,
        profile: &str,
        video: Video,
        position: f64,
        duration: Option<f64>,
        watched: f64,
        completed: bool,
    ) -> Result<()> {
        let profile = profile.to_owned();
        self.with(move |db| {
            let tx = db.transaction()?;
            tx.execute("INSERT INTO videos VALUES (?1,?2,?3) ON CONFLICT(profile_id,video_id) DO UPDATE SET json=excluded.json", params![profile,video.id,serde_json::to_string(&video)?])?;
            tx.execute("INSERT INTO progress(profile_id,video_id,position,duration,watched,completed) VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(profile_id,video_id) DO UPDATE SET position=excluded.position,duration=excluded.duration,watched=progress.watched+excluded.watched,completed=excluded.completed,updated_at=unixepoch()", params![profile,video.id,position,duration,watched,completed])?;
            tx.commit()?; Ok(())
        }).await
    }

    /// Remembers where a Twitch profile stopped watching a past broadcast (`video_id` is its number).
    pub async fn twitch_save_progress(&self, profile: &str, video: &str, position: f64, duration: Option<f64>, completed: bool) -> Result<()> {
        let (profile, video) = (profile.to_owned(), video.to_owned());
        self.with(move |db| {
            db.execute(
                "INSERT INTO twitch_progress(profile_id,video_id,position,duration,completed) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(profile_id,video_id) DO UPDATE SET position=excluded.position,duration=excluded.duration,completed=excluded.completed,updated_at=unixepoch()",
                params![profile, video, position, duration, completed],
            )?;
            Ok(())
        })
        .await
    }

    /// SVT Play has no profiles: one resume list for the box. Called when a video starts, so the
    /// Continue watching row has a title and picture for it.
    pub async fn svt_begin(&self, video: &str, title: &str, art: &str) -> Result<()> {
        let (video, title, art) = (video.to_owned(), title.to_owned(), art.to_owned());
        self.with(move |db| {
            db.execute(
                "INSERT INTO svt_progress(video_id,title,art) VALUES (?1,?2,?3) ON CONFLICT(video_id) DO UPDATE SET title=CASE WHEN excluded.title<>'' THEN excluded.title ELSE svt_progress.title END,art=CASE WHEN excluded.art<>'' THEN excluded.art ELSE svt_progress.art END,updated_at=unixepoch()",
                params![video, title, art],
            )?;
            // Only the newest few hundred are worth keeping.
            db.execute("DELETE FROM svt_progress WHERE video_id NOT IN (SELECT video_id FROM svt_progress ORDER BY updated_at DESC LIMIT 500)", [])?;
            Ok(())
        })
        .await
    }

    pub async fn svt_save_progress(&self, video: &str, position: f64, duration: Option<f64>, completed: bool) -> Result<()> {
        let video = video.to_owned();
        self.with(move |db| {
            db.execute(
                "INSERT INTO svt_progress(video_id,position,duration,completed) VALUES (?1,?2,?3,?4) ON CONFLICT(video_id) DO UPDATE SET position=excluded.position,duration=excluded.duration,completed=excluded.completed,updated_at=unixepoch()",
                params![video, position, duration, completed],
            )?;
            Ok(())
        })
        .await
    }

    /// Where to resume an SVT video: not when finished, not within the first 5 s or the last 5 s.
    pub async fn svt_resume(&self, video: &str) -> Result<Option<f64>> {
        let video = video.to_owned();
        self.with(move |db| Ok(db.query_row("SELECT position FROM svt_progress WHERE video_id=?1 AND completed=0 AND position>=5 AND (duration IS NULL OR position < duration-5)", params![video], |r| r.get(0)).optional()?)).await
    }

    /// The saved state of the given SVT videos: `(position, duration, completed)` by id.
    pub async fn svt_progress_for(&self, videos: Vec<String>) -> Result<std::collections::HashMap<String, (f64, Option<f64>, bool)>> {
        self.with(move |db| {
            let mut statement = db.prepare("SELECT position,duration,completed FROM svt_progress WHERE video_id=?1")?;
            let mut found = std::collections::HashMap::new();
            for id in videos {
                if let Some(row) = statement.query_row(params![id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()? {
                    found.insert(id, row);
                }
            }
            Ok(found)
        })
        .await
    }

    /// Unfinished SVT videos, most recent first: `(id, title, art)`.
    pub async fn svt_continue(&self) -> Result<Vec<(String, String, String)>> {
        self.with(|db| {
            let mut statement = db.prepare("SELECT video_id,title,art FROM svt_progress WHERE completed=0 AND position>=5 AND (duration IS NULL OR position < duration-5) ORDER BY updated_at DESC LIMIT 24")?;
            let rows = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    /// Where to resume a broadcast: not when finished, not within the first 5 s or the last 5 s.
    pub async fn twitch_resume(&self, profile: &str, video: &str) -> Result<Option<f64>> {
        let (profile, video) = (profile.to_owned(), video.to_owned());
        self.with(move |db| Ok(db.query_row("SELECT position FROM twitch_progress WHERE profile_id=?1 AND video_id=?2 AND completed=0 AND position>=5 AND (duration IS NULL OR position < duration-5)", params![profile, video], |r| r.get(0)).optional()?)).await
    }

    /// The saved state of the given broadcasts: `(position, duration, completed)` by id.
    pub async fn twitch_progress_for(&self, profile: &str, videos: Vec<String>) -> Result<std::collections::HashMap<String, (f64, Option<f64>, bool)>> {
        let profile = profile.to_owned();
        self.with(move |db| {
            let mut statement = db.prepare("SELECT position,duration,completed FROM twitch_progress WHERE profile_id=?1 AND video_id=?2")?;
            let mut found = std::collections::HashMap::new();
            for id in videos {
                if let Some(row) = statement.query_row(params![profile, id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()? {
                    found.insert(id, row);
                }
            }
            Ok(found)
        })
        .await
    }

    pub async fn resume(&self, profile: &str, id: &str) -> Result<Option<f64>> {
        let profile = profile.to_owned();
        let id = id.to_owned();
        self.with(move |db| Ok(db.query_row("SELECT position FROM progress WHERE profile_id=?1 AND video_id=?2 AND completed=0 AND position>=5 AND (duration IS NULL OR position < duration-5)", params![profile,id], |r| r.get(0)).optional()?)).await
    }

    pub async fn progress_list(&self, profile: &str, continuing: bool) -> Result<Vec<Video>> {
        let profile = profile.to_owned();
        self.with(move |db| {
            let mut query = db.prepare("SELECT v.json,p.position,p.completed FROM progress p JOIN videos v ON v.profile_id=p.profile_id AND v.video_id=p.video_id WHERE p.profile_id=?1 AND (NOT ?2 OR (p.completed=0 AND p.position>=5 AND (p.duration IS NULL OR p.position < p.duration-5))) ORDER BY p.updated_at DESC,p.rowid DESC LIMIT 24")?;
            let rows = query.query_map(params![profile,continuing], |r| Ok((r.get::<_,String>(0)?,r.get::<_,f64>(1)?,r.get::<_,bool>(2)?)))?;
            rows.map(|row| { let (json,pos,completed) = row?; let mut video: Video = serde_json::from_str(&json)?; video.resume_position = (!completed && pos>=5.0).then_some(pos); video.completed = completed; Ok(video) }).collect()
        }).await
    }

    /// A new viewing counts from zero, so a rewatch of 30 s or more is sent to YouTube again.
    pub async fn begin_viewing(&self, profile: &str, id: &str) -> Result<()> {
        let profile = profile.to_owned();
        let id = id.to_owned();
        self.with(move |db| { db.execute("UPDATE progress SET watched=0, marked=0 WHERE profile_id=?1 AND video_id=?2", params![profile,id])?; Ok(()) }).await
    }

    pub async fn should_mark(&self, profile: &str, id: &str) -> Result<bool> {
        let profile = profile.to_owned();
        let id = id.to_owned();
        self.with(move |db| Ok(db.query_row("SELECT watched>=30 AND marked=0 FROM progress WHERE profile_id=?1 AND video_id=?2", params![profile,id], |r| r.get(0)).optional()?.unwrap_or(false))).await
    }

    pub async fn set_marked(&self, profile: &str, id: &str) -> Result<()> {
        let profile = profile.to_owned();
        let id = id.to_owned();
        self.with(move |db| { db.execute("UPDATE progress SET marked=1 WHERE profile_id=?1 AND video_id=?2", params![profile,id])?; db.execute("DELETE FROM feed_cache WHERE profile_id=?1 AND (cache_key LIKE 'feed:recommended%' OR cache_key LIKE 'feed:history%')", [profile])?; Ok(()) }).await
    }

    pub async fn queue(&self, profile: &str) -> Result<Vec<Video>> {
        let profile = profile.to_owned();
        self.with(move |db| {
            let mut statement = db.prepare("SELECT q.video_id,v.json FROM queue q LEFT JOIN videos v ON q.profile_id=v.profile_id AND q.video_id=v.video_id WHERE q.profile_id=?1 ORDER BY q.position")?;
            let rows = statement.query_map([profile], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)))?;
            rows.map(|row| { let (id,json) = row?; Ok(match json {Some(json)=>serde_json::from_str(&json)?,None=>Video::placeholder(&id)}) }).collect()
        }).await
    }

    pub async fn enqueue(&self, profile: &str, id: &str) -> Result<()> {
        let profile = profile.to_owned();
        let id = id.to_owned();
        self.with(move |db| {
            db.execute(
                "INSERT OR IGNORE INTO queue(profile_id,video_id) VALUES (?1,?2)",
                params![profile, id],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn seeds(&self, profile: &str) -> Result<Vec<Seed>> {
        let profile = profile.to_owned();
        self.with(move |db| {
            let mut statement = db.prepare(
                "SELECT id,kind,value,label FROM seeds WHERE profile_id=?1 ORDER BY id",
            )?;
            Ok(statement
                .query_map([profile], |r| {
                    Ok(Seed { id: r.get(0)?, kind: r.get(1)?, value: r.get(2)?, label: r.get(3)? })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    /// Adds a seed; adding the same one again changes nothing.
    pub async fn add_seed(&self, profile: &str, kind: &str, value: &str, label: &str) -> Result<()> {
        let (profile, kind, value, label) =
            (profile.to_owned(), kind.to_owned(), value.to_owned(), label.to_owned());
        self.with(move |db| {
            db.execute(
                "INSERT OR IGNORE INTO seeds(profile_id,kind,value,label) VALUES (?1,?2,?3,?4)",
                params![profile, kind, value, label],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn set_seed_label(&self, profile: &str, id: i64, label: &str) -> Result<()> {
        let (profile, label) = (profile.to_owned(), label.to_owned());
        self.with(move |db| {
            db.execute("UPDATE seeds SET label=?3 WHERE profile_id=?1 AND id=?2", params![profile, id, label])?;
            Ok(())
        })
        .await
    }

    /// "Not interested": hides the video and counts against its channel.
    pub async fn dismiss(&self, profile: &str, id: &str) -> Result<()> {
        let (profile, id) = (profile.to_owned(), id.to_owned());
        self.with(move |db| {
            let channel: Option<String> = db
                .query_row("SELECT json FROM videos WHERE profile_id=?1 AND video_id=?2", params![profile, id], |r| r.get::<_, String>(0))
                .optional()?
                .and_then(|json| serde_json::from_str::<Video>(&json).ok())
                .and_then(|video| video.channel_id);
            db.execute("INSERT OR IGNORE INTO dismissed(profile_id,video_id,channel_id) VALUES (?1,?2,?3)", params![profile, id, channel])?;
            Ok(())
        })
        .await
    }

    /// Dismissed video ids, and how many videos of each channel were dismissed.
    pub async fn dismissed(&self, profile: &str) -> Result<(std::collections::HashSet<String>, std::collections::HashMap<String, u32>)> {
        let profile = profile.to_owned();
        self.with(move |db| {
            let mut statement = db.prepare("SELECT video_id, channel_id FROM dismissed WHERE profile_id=?1")?;
            let mut ids = std::collections::HashSet::new();
            let mut channels = std::collections::HashMap::new();
            for row in statement.query_map([profile], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))? {
                let (id, channel) = row?;
                ids.insert(id);
                if let Some(channel) = channel { *channels.entry(channel).or_insert(0) += 1; }
            }
            Ok((ids, channels))
        })
        .await
    }

    pub async fn remove_seed(&self, profile: &str, id: i64) -> Result<()> {
        let profile = profile.to_owned();
        self.with(move |db| {
            db.execute("DELETE FROM seeds WHERE profile_id=?1 AND id=?2", params![profile, id])?;
            Ok(())
        })
        .await
    }

    /// Marks which of `videos` this profile has started or finished, for the card badges.
    pub async fn annotate(&self, profile: &str, videos: &mut [Video]) -> Result<()> {
        if videos.is_empty() {
            return Ok(());
        }
        let profile = profile.to_owned();
        let progress: std::collections::HashMap<String, (f64, Option<f64>, bool)> = self
            .with(move |db| {
                let mut statement = db.prepare("SELECT video_id,position,duration,completed FROM progress WHERE profile_id=?1")?;
                Ok(statement
                    .query_map([profile], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, f64>(1)?, r.get::<_, Option<f64>>(2)?, r.get::<_, bool>(3)?))))?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await?;
        for video in videos {
            if let Some(&(position, duration, completed)) = progress.get(&video.id) {
                let nearly_done = duration.is_some_and(|d| position >= d - 5.0);
                video.completed = completed || nearly_done;
                video.resume_position = (!video.completed && position >= 5.0).then_some(position);
            }
        }
        Ok(())
    }

    /// Every video this profile has started watching; "For You" leaves these out.
    pub async fn watched_ids(&self, profile: &str) -> Result<std::collections::HashSet<String>> {
        let profile = profile.to_owned();
        self.with(move |db| {
            let mut statement = db.prepare("SELECT video_id FROM progress WHERE profile_id=?1")?;
            Ok(statement
                .query_map([profile], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?)
        })
        .await
    }

    pub async fn cache_delete(&self, profile: &str, key: &str) -> Result<()> {
        let (profile, key) = (profile.to_owned(), key.to_owned());
        self.with(move |db| {
            db.execute("DELETE FROM feed_cache WHERE profile_id=?1 AND cache_key=?2", params![profile, key])?;
            Ok(())
        })
        .await
    }

    pub async fn dequeue(&self, profile: &str, id: Option<&str>) -> Result<()> {
        let profile = profile.to_owned();
        let id = id.map(str::to_owned);
        self.with(move |db| {
            db.execute(
                "DELETE FROM queue WHERE profile_id=?1 AND (?2 IS NULL OR video_id=?2)",
                params![profile, id],
            )?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_expired_answer_is_still_returned_but_marked_stale() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        db.cache_put("guest", "fresh", "[1]".into(), 600, vec![]).await.unwrap();
        db.cache_put("guest", "old", "[2]".into(), 0, vec![]).await.unwrap();
        assert_eq!(db.cache_get_stale("guest", "fresh").await.unwrap(), Some(("[1]".into(), true)));
        assert_eq!(db.cache_get_stale("guest", "old").await.unwrap(), Some(("[2]".into(), false)));
        assert_eq!(db.cache_get_stale("guest", "missing").await.unwrap(), None);
        // The plain lookup still means "fresh only".
        assert_eq!(db.cache_get("guest", "old").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_video_can_be_marked_watched_and_unmarked() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let alice = db.create("Alice", "#aabbcc").await.unwrap();
        let bob = db.create("Bob", "#aabbcc").await.unwrap();
        let mut video = Video::placeholder("aqz-KE-bpKQ");
        video.duration = Some(300.0);
        db.cache_put(&alice.id, "feed:x", "[]".into(), 600, vec![video.clone()]).await.unwrap();
        db.set_watched(&alice.id, &video.id, true).await.unwrap();
        let history = db.progress_list(&alice.id, false).await.unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0].completed && history[0].resume_position.is_none());
        assert!(db.progress_list(&alice.id, true).await.unwrap().is_empty());
        assert!(db.watched_ids(&alice.id).await.unwrap().contains(&video.id));
        assert!(db.progress_list(&bob.id, false).await.unwrap().is_empty());
        db.set_watched(&alice.id, &video.id, false).await.unwrap();
        assert!(db.progress_list(&alice.id, false).await.unwrap().is_empty());
        assert!(!db.watched_ids(&alice.id).await.unwrap().contains(&video.id));
    }

    #[tokio::test]
    async fn watch_data_queue_and_cache_are_scoped_and_cascade_on_profile_removal() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let alice = db.create("Alice", "#aabbcc").await.unwrap();
        let bob = db.create("Bob", "#aabbcc").await.unwrap();
        let mut video = Video::placeholder("aqz-KE-bpKQ");
        video.title = "Alice's video".into();
        db.cache_put(
            &alice.id,
            "feed:recommended",
            "[]".into(),
            600,
            vec![video.clone()],
        )
        .await
        .unwrap();
        assert!(
            db.cache_get(&bob.id, "feed:recommended")
                .await
                .unwrap()
                .is_none()
        );
        assert_ne!(
            db.video(&bob.id, &video.id).await.unwrap().title,
            video.title
        );
        db.save_progress(&alice.id, video.clone(), 42.0, Some(100.0), 15.0, false)
            .await
            .unwrap();
        assert_eq!(db.resume(&alice.id, &video.id).await.unwrap(), Some(42.0));
        assert!(db.resume(&bob.id, &video.id).await.unwrap().is_none());
        assert!(!db.should_mark(&alice.id, &video.id).await.unwrap());
        db.save_progress(&alice.id, video.clone(), 55.0, Some(100.0), 16.0, false)
            .await
            .unwrap();
        assert!(db.should_mark(&alice.id, &video.id).await.unwrap());
        db.set_marked(&alice.id, &video.id).await.unwrap();
        assert!(!db.should_mark(&alice.id, &video.id).await.unwrap());
        // A rewatch starts from zero and is sent to YouTube again after 30 s.
        db.begin_viewing(&alice.id, &video.id).await.unwrap();
        assert!(!db.should_mark(&alice.id, &video.id).await.unwrap());
        db.save_progress(&alice.id, video.clone(), 40.0, Some(100.0), 31.0, false)
            .await
            .unwrap();
        assert!(db.should_mark(&alice.id, &video.id).await.unwrap());
        assert!(
            db.cache_get(&alice.id, "feed:recommended")
                .await
                .unwrap()
                .is_none()
        );
        db.enqueue(&alice.id, &video.id).await.unwrap();
        db.enqueue(&alice.id, &video.id).await.unwrap();
        db.enqueue(&alice.id, "rFZHOHl-L8A").await.unwrap();
        assert_eq!(db.queue(&alice.id).await.unwrap().len(), 2);
        assert!(db.queue(&bob.id).await.unwrap().is_empty());
        db.dequeue(&alice.id, Some(&video.id)).await.unwrap();
        assert_eq!(db.queue(&alice.id).await.unwrap()[0].id, "rFZHOHl-L8A");
        db.save_progress(&alice.id, video.clone(), 100.0, Some(100.0), 0.0, true)
            .await
            .unwrap();
        assert!(db.progress_list(&alice.id, true).await.unwrap().is_empty());
        assert!(db.resume(&alice.id, &video.id).await.unwrap().is_none());
        db.cache_put(&alice.id, "expired", "[]".into(), 0, vec![])
            .await
            .unwrap();
        assert!(db.cache_get(&alice.id, "expired").await.unwrap().is_none());
        for index in 0..101 {
            db.cache_put(
                &alice.id,
                &format!("search:{index}"),
                "[]".into(),
                1800,
                vec![],
            )
            .await
            .unwrap();
        }
        db.cache_put(&alice.id, "feed:history", "[]".into(), 120, vec![])
            .await
            .unwrap();
        assert!(
            db.cache_get(&alice.id, "feed:history")
                .await
                .unwrap()
                .is_some()
        );
        let alice_id = alice.id.clone();
        let count:i64=db.with(move |db|Ok(db.query_row("SELECT count(*) FROM feed_cache WHERE profile_id=?1 AND cache_key LIKE 'search:%'",[alice_id],|r|r.get(0))?)).await.unwrap();
        assert_eq!(count, 100);
        db.remove(&alice.id).await.unwrap();
        assert!(db.queue(&alice.id).await.unwrap().is_empty());
        assert!(db.progress_list(&alice.id, false).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn profiles_are_persistent_and_deletion_returns_to_guest() {
        let path = std::env::temp_dir().join(format!("ct-db-{}.sqlite", std::process::id()));
        let db = Database::open(&path).unwrap();
        assert_eq!(db.active().await.unwrap().id, "guest");
        let profile = db.create("A name ' with SQL", "#aabbcc").await.unwrap();
        assert_eq!(profile.id.len(), 32);
        db.select(&profile.id).await.unwrap();
        assert_eq!(db.active().await.unwrap().subtitles, None);
        db.set_subtitles(&profile.id, Some("de")).await.unwrap();
        drop(db);
        let db = Database::open(&path).unwrap();
        assert_eq!(db.active().await.unwrap().name, profile.name);
        assert_eq!(db.active().await.unwrap().subtitles.as_deref(), Some("de"));
        assert!(db.select("missing").await.is_err());
        db.remove(&profile.id).await.unwrap();
        assert_eq!(db.active().await.unwrap().id, "guest");
        assert!(db.remove("guest").await.is_err());
        assert_eq!(db.list().await.unwrap().len(), 1);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn seeds_are_per_profile_unique_and_cascade() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let alice = db.create("Alice", "#aabbcc").await.unwrap();
        let bob = db.create("Bob", "#aabbcc").await.unwrap();
        db.add_seed(&alice.id, "theme", "retro computing", "retro computing").await.unwrap();
        db.add_seed(&alice.id, "theme", "retro computing", "retro computing").await.unwrap();
        db.add_seed(&alice.id, "video", "aqz-KE-bpKQ", "aqz-KE-bpKQ").await.unwrap();
        let seeds = db.seeds(&alice.id).await.unwrap();
        assert_eq!(seeds.len(), 2);
        assert!(db.seeds(&bob.id).await.unwrap().is_empty());
        db.remove_seed(&bob.id, seeds[0].id).await.unwrap();
        assert_eq!(db.seeds(&alice.id).await.unwrap().len(), 2);
        db.remove_seed(&alice.id, seeds[0].id).await.unwrap();
        assert_eq!(db.seeds(&alice.id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dismissals_are_per_profile_and_count_channels() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let alice = db.create("Alice", "#aabbcc").await.unwrap();
        let bob = db.create("Bob", "#aabbcc").await.unwrap();
        let mut video = Video::placeholder("aqz-KE-bpKQ");
        video.channel_id = Some("UCSMOQeBJ2RAnuFungnQOxLg".into());
        db.cache_put(&alice.id, "k", "[]".into(), 60, vec![video]).await.unwrap();
        db.dismiss(&alice.id, "aqz-KE-bpKQ").await.unwrap();
        db.dismiss(&alice.id, "aqz-KE-bpKQ").await.unwrap();
        let (ids, channels) = db.dismissed(&alice.id).await.unwrap();
        assert!(ids.contains("aqz-KE-bpKQ"));
        assert_eq!(channels["UCSMOQeBJ2RAnuFungnQOxLg"], 1);
        assert!(db.dismissed(&bob.id).await.unwrap().0.is_empty());
    }
}
