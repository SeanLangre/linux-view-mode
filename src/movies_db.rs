//! Movies mode's tables (see `docs/README-movies.md`): the library folders, one resume list for
//! the box (no profiles, like SVT Play), and TMDB answers kept so each film is looked up once.
use crate::db::Database;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;

/// `(position, duration, completed, updated_at)` of one file.
pub type Progress = (f64, Option<f64>, bool, i64);

impl Database {
    pub async fn movie_folders(&self) -> Result<Vec<String>> {
        self.with(|db| {
            let mut statement = db.prepare("SELECT path FROM movie_folders ORDER BY added_at, path")?;
            let rows = statement.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
    }

    pub async fn add_movie_folder(&self, path: &str) -> Result<()> {
        let path = path.to_owned();
        self.with(move |db| {
            db.execute("INSERT OR IGNORE INTO movie_folders(path) VALUES (?1)", [path])?;
            Ok(())
        })
        .await
    }

    pub async fn remove_movie_folder(&self, path: &str) -> Result<bool> {
        let path = path.to_owned();
        self.with(move |db| Ok(db.execute("DELETE FROM movie_folders WHERE path = ?1", [path])? > 0)).await
    }

    /// Marks a file as being watched now, so it leads Continue watching even before its first save.
    pub async fn movie_begin(&self, item: &str) -> Result<()> {
        let item = item.to_owned();
        self.with(move |db| {
            db.execute(
                "INSERT INTO movie_progress(item_id) VALUES (?1) ON CONFLICT(item_id) DO UPDATE SET completed=0,updated_at=unixepoch()",
                [item],
            )?;
            db.execute("DELETE FROM movie_progress WHERE item_id NOT IN (SELECT item_id FROM movie_progress ORDER BY updated_at DESC LIMIT 5000)", [])?;
            Ok(())
        })
        .await
    }

    pub async fn movie_save_progress(&self, item: &str, position: f64, duration: Option<f64>, completed: bool) -> Result<()> {
        let item = item.to_owned();
        self.with(move |db| {
            db.execute(
                "INSERT INTO movie_progress(item_id,position,duration,completed) VALUES (?1,?2,?3,?4) ON CONFLICT(item_id) DO UPDATE SET position=excluded.position,duration=COALESCE(excluded.duration,movie_progress.duration),completed=excluded.completed,updated_at=unixepoch()",
                params![item, position, duration, completed],
            )?;
            Ok(())
        })
        .await
    }

    /// **W** on a card: marks it watched, or clears it.
    pub async fn movie_set_watched(&self, item: &str, watched: bool) -> Result<()> {
        let item = item.to_owned();
        self.with(move |db| {
            if watched {
                db.execute(
                    "INSERT INTO movie_progress(item_id,completed) VALUES (?1,1) ON CONFLICT(item_id) DO UPDATE SET completed=1,position=0,updated_at=unixepoch()",
                    [item],
                )?;
            } else {
                db.execute("DELETE FROM movie_progress WHERE item_id = ?1", [item])?;
            }
            Ok(())
        })
        .await
    }

    /// Where to resume: not when finished, not within the first 5 s or the last 5 s.
    pub async fn movie_resume(&self, item: &str) -> Result<Option<f64>> {
        let item = item.to_owned();
        self.with(move |db| {
            Ok(db
                .query_row(
                    "SELECT position FROM movie_progress WHERE item_id=?1 AND completed=0 AND position>=5 AND (duration IS NULL OR position < duration-5)",
                    [item],
                    |r| r.get(0),
                )
                .optional()?)
        })
        .await
    }

    /// How many seconds a file's subtitles are shifted by (0 when never changed).
    pub async fn movie_sub_delay(&self, item: &str) -> Result<f64> {
        let item = item.to_owned();
        self.with(move |db| Ok(db.query_row("SELECT seconds FROM movie_sub_delay WHERE item_id=?1", [item], |r| r.get(0)).optional()?.unwrap_or(0.0))).await
    }

    pub async fn set_movie_sub_delay(&self, item: &str, seconds: f64) -> Result<()> {
        let item = item.to_owned();
        self.with(move |db| {
            if seconds == 0.0 {
                db.execute("DELETE FROM movie_sub_delay WHERE item_id=?1", [item])?;
            } else {
                db.execute("INSERT INTO movie_sub_delay(item_id,seconds) VALUES (?1,?2) ON CONFLICT(item_id) DO UPDATE SET seconds=excluded.seconds", params![item, seconds])?;
            }
            Ok(())
        })
        .await
    }

    /// Everything the box has started. The list is small (one row per file ever played).
    pub async fn movie_progress(&self) -> Result<HashMap<String, Progress>> {
        self.with(|db| {
            let mut statement = db.prepare("SELECT item_id,position,duration,completed,updated_at FROM movie_progress")?;
            let rows = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))))?;
            Ok(rows.collect::<Result<HashMap<_, _>, _>>()?)
        })
        .await
    }

    /// Every saved TMDB answer: `None` means TMDB had no match. `(json, fetched_at)` by key.
    pub async fn movie_meta_all(&self) -> Result<HashMap<String, (Option<String>, i64)>> {
        self.with(|db| {
            let mut statement = db.prepare("SELECT key,json,fetched_at FROM movie_meta")?;
            let rows = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get(1)?, r.get(2)?))))?;
            Ok(rows.collect::<Result<HashMap<_, _>, _>>()?)
        })
        .await
    }

    pub async fn movie_meta_put(&self, key: &str, json: Option<String>) -> Result<()> {
        let key = key.to_owned();
        self.with(move |db| {
            db.execute(
                "INSERT INTO movie_meta(key,json,fetched_at) VALUES (?1,?2,unixepoch()) ON CONFLICT(key) DO UPDATE SET json=excluded.json,fetched_at=excluded.fetched_at",
                params![key, json],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn movie_meta_clear(&self) -> Result<()> {
        self.with(|db| {
            db.execute("DELETE FROM movie_meta", [])?;
            Ok(())
        })
        .await
    }

    pub async fn movie_setting(&self, key: &str) -> Result<Option<String>> {
        let name = format!("movies:{key}");
        self.with(move |db| Ok(db.query_row("SELECT value FROM settings WHERE key = ?1", [name], |r| r.get(0)).optional()?)).await
    }

    pub async fn set_movie_setting(&self, key: &str, value: Option<&str>) -> Result<()> {
        let (name, value) = (format!("movies:{key}"), value.map(str::to_owned));
        self.with(move |db| {
            match value {
                Some(value) => db.execute(
                    "INSERT INTO settings(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
                    params![name, value],
                )?,
                None => db.execute("DELETE FROM settings WHERE key = ?1", [name])?,
            };
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use crate::db::Database;

    #[tokio::test]
    async fn folders_progress_and_meta_round_trip() {
        let db = Database::open(std::path::Path::new(":memory:")).unwrap();
        db.add_movie_folder("/m").await.unwrap();
        db.add_movie_folder("/m").await.unwrap();
        assert_eq!(db.movie_folders().await.unwrap(), ["/m"]);
        assert!(db.remove_movie_folder("/m").await.unwrap());
        assert!(!db.remove_movie_folder("/m").await.unwrap());

        db.movie_begin("aaaaaaaaaaaaaaaa").await.unwrap();
        assert_eq!(db.movie_resume("aaaaaaaaaaaaaaaa").await.unwrap(), None);
        db.movie_save_progress("aaaaaaaaaaaaaaaa", 600.0, Some(6000.0), false).await.unwrap();
        assert_eq!(db.movie_resume("aaaaaaaaaaaaaaaa").await.unwrap(), Some(600.0));
        // A save without a duration keeps the known one.
        db.movie_save_progress("aaaaaaaaaaaaaaaa", 5998.0, None, false).await.unwrap();
        assert_eq!(db.movie_resume("aaaaaaaaaaaaaaaa").await.unwrap(), None);
        db.movie_set_watched("aaaaaaaaaaaaaaaa", true).await.unwrap();
        assert!(db.movie_progress().await.unwrap()["aaaaaaaaaaaaaaaa"].2);
        db.movie_set_watched("aaaaaaaaaaaaaaaa", false).await.unwrap();
        assert!(db.movie_progress().await.unwrap().is_empty());

        db.set_movie_sub_delay("aaaaaaaaaaaaaaaa", -1.5).await.unwrap();
        assert_eq!(db.movie_sub_delay("aaaaaaaaaaaaaaaa").await.unwrap(), -1.5);
        db.set_movie_sub_delay("aaaaaaaaaaaaaaaa", 0.0).await.unwrap();
        assert_eq!(db.movie_sub_delay("aaaaaaaaaaaaaaaa").await.unwrap(), 0.0);

        db.movie_meta_put("movie:alien:1979", Some("{}".into())).await.unwrap();
        db.movie_meta_put("movie:nothing:", None).await.unwrap();
        let meta = db.movie_meta_all().await.unwrap();
        assert_eq!(meta["movie:alien:1979"].0.as_deref(), Some("{}"));
        assert_eq!(meta["movie:nothing:"].0, None);

        db.set_movie_setting("subtitles", Some("sv")).await.unwrap();
        assert_eq!(db.movie_setting("subtitles").await.unwrap().as_deref(), Some("sv"));
        db.set_movie_setting("subtitles", None).await.unwrap();
        assert_eq!(db.movie_setting("subtitles").await.unwrap(), None);
    }
}
