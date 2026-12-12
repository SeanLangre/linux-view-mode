//! Optional film and series details from The Movie Database (TMDB), used only when a key is set
//! (`COUCHTUBE_TMDB_KEY`, or the Movies settings screen). Only titles and years parsed from file
//! names are sent; nothing else about the library leaves the box.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

use crate::{gql::quote, helix::curl};

pub const DEFAULT_API: &str = "https://api.themoviedb.org/3";
pub const DEFAULT_IMAGES: &str = "https://image.tmdb.org/t/p";

/// What a card and a page show about a film or series.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Meta {
    pub id: u64,
    pub title: String,
    pub year: Option<u16>,
    pub overview: String,
    /// TMDB's picture path (`/abc.jpg`), checked by [`is_image_path`].
    pub poster: Option<String>,
    pub rating: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EpisodeMeta {
    pub episode: u32,
    pub name: String,
    pub overview: String,
    pub still: Option<String>,
}

#[derive(Clone)]
pub struct Tmdb {
    key: String,
    api: String,
    images: String,
    language: String,
}

/// A v3 API key (32 hex digits) or a v4 read access token (a long `eyJ…` JWT).
pub fn valid_key(key: &str) -> bool {
    (20..=600).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// `en-US`, `sv-SE`, `sv`.
pub fn valid_language(language: &str) -> bool {
    (2..=10).contains(&language.len()) && language.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-')
}

/// TMDB picture paths look like `/kqjL17yufvn9OVLyXYpvtyrFfak.jpg`.
pub fn is_image_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix('/') else { return false };
    let Some((stem, extension)) = name.rsplit_once('.') else { return false };
    (1..=64).contains(&stem.len()) && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && matches!(extension, "jpg" | "png")
}

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Tmdb {
    pub fn new(key: String, api: String, images: String, language: String) -> Self {
        Self { key, api, images, language }
    }

    async fn get(&self, path: &str, params: &[(&str, String)]) -> Result<Option<Value>> {
        let mut url = format!("{}{path}?language={}", self.api, encode(&self.language));
        for (name, value) in params {
            url.push_str(&format!("&{name}={}", encode(value)));
        }
        let mut config = String::from("silent\nshow-error\nmax-time = 15\n");
        if self.key.starts_with("eyJ") {
            config.push_str(&format!("header = \"Authorization: Bearer {}\"\n", quote(&self.key)));
        } else {
            url.push_str(&format!("&api_key={}", encode(&self.key)));
        }
        config.push_str(&format!("url = \"{}\"\nwrite-out = \"\\n%{{http_code}}\"\n", quote(&url)));
        let (status, body) = curl(config).await?;
        match status {
            200 => Ok(Some(serde_json::from_str(&body).context("TMDB sent something that is not JSON")?)),
            404 => Ok(None),
            401 => bail!("TMDB refused the API key"),
            429 => bail!("TMDB asks to slow down"),
            _ => bail!("TMDB answered HTTP {status}"),
        }
    }

    /// The best match for a film, by title and (if known) year.
    pub async fn movie(&self, title: &str, year: Option<u16>) -> Result<Option<Meta>> {
        let mut params = vec![("query", title.to_owned()), ("include_adult", "false".to_owned())];
        if let Some(year) = year {
            params.push(("year", year.to_string()));
        }
        let mut answer = self.get("/search/movie", &params).await?;
        // A wrong year in the file name should not hide the film.
        if year.is_some() && answer.as_ref().is_none_or(|a| list(&a["results"]).is_empty()) {
            params.pop();
            answer = self.get("/search/movie", &params).await?;
        }
        Ok(answer.and_then(|a| list(&a["results"]).first().map(|r| meta(r, "title", "release_date"))))
    }

    pub async fn series(&self, name: &str, year: Option<u16>) -> Result<Option<Meta>> {
        let mut params = vec![("query", name.to_owned()), ("include_adult", "false".to_owned())];
        if let Some(year) = year {
            params.push(("first_air_date_year", year.to_string()));
        }
        let answer = self.get("/search/tv", &params).await?;
        Ok(answer.and_then(|a| list(&a["results"]).first().map(|r| meta(r, "name", "first_air_date"))))
    }

    pub async fn season(&self, series: u64, season: u32) -> Result<Vec<EpisodeMeta>> {
        let answer = self.get(&format!("/tv/{series}/season/{season}"), &[]).await?;
        Ok(answer.map(|a| episodes(&a)).unwrap_or_default())
    }

    /// Saves one picture (`w342` posters, `w500` stills) to `out`.
    pub async fn image(&self, path: &str, size: &str, out: &Path) -> Result<()> {
        if !is_image_path(path) {
            bail!("not a TMDB picture path");
        }
        let partial = out.with_extension("part");
        let config = format!(
            "silent\nshow-error\nmax-time = 20\nurl = \"{}/{size}{path}\"\noutput = \"{}\"\nwrite-out = \"\\n%{{http_code}}\"\n",
            self.images,
            quote(&partial.to_string_lossy())
        );
        let (status, _) = curl(config).await?;
        let bytes = tokio::fs::read(&partial).await.unwrap_or_default();
        let picture = bytes.starts_with(&[0xff, 0xd8, 0xff]) || bytes.starts_with(b"\x89PNG");
        if status != 200 || !picture {
            let _ = tokio::fs::remove_file(&partial).await;
            bail!("TMDB sent no picture (HTTP {status})");
        }
        tokio::fs::rename(&partial, out).await?;
        Ok(())
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().trim().chars().take(2000).collect()
}

fn picture(value: &Value, key: &str) -> Option<String> {
    value[key].as_str().filter(|p| is_image_path(p)).map(str::to_owned)
}

fn meta(result: &Value, title: &str, date: &str) -> Meta {
    Meta {
        id: result["id"].as_u64().unwrap_or_default(),
        title: text(result, title),
        year: result[date].as_str().and_then(|d| d.get(..4)).and_then(|y| y.parse().ok()),
        overview: text(result, "overview"),
        poster: picture(result, "poster_path"),
        rating: result["vote_average"].as_f64().filter(|r| *r > 0.0 && result["vote_count"].as_u64().unwrap_or(0) >= 20),
    }
}

fn episodes(season: &Value) -> Vec<EpisodeMeta> {
    list(&season["episodes"])
        .iter()
        .filter_map(|e| {
            Some(EpisodeMeta {
                episode: e["episode_number"].as_u64()?.try_into().ok()?,
                name: text(e, "name"),
                overview: text(e, "overview"),
                still: picture(e, "still_path"),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answers_become_meta_and_bad_paths_are_dropped() {
        let result = json!({"id": 348, "title": "Alien", "release_date": "1979-05-25", "overview": "In space…", "poster_path": "/vfrQk5IPloGg1v9Rzbh2Eg3VGyM.jpg", "vote_average": 8.2, "vote_count": 15000});
        let alien = meta(&result, "title", "release_date");
        assert_eq!((alien.id, alien.title.as_str(), alien.year, alien.rating), (348, "Alien", Some(1979), Some(8.2)));
        assert_eq!(alien.poster.as_deref(), Some("/vfrQk5IPloGg1v9Rzbh2Eg3VGyM.jpg"));
        let odd = meta(&json!({"id": 1, "name": "X", "poster_path": "/../x.jpg", "vote_average": 9.0, "vote_count": 2}), "name", "first_air_date");
        assert_eq!((odd.poster, odd.rating, odd.year), (None, None, None));
        let season = json!({"episodes": [{"episode_number": 1, "name": "Pilot", "still_path": "/a.jpg"}, {"name": "no number"}]});
        assert_eq!(episodes(&season), [EpisodeMeta { episode: 1, name: "Pilot".into(), overview: String::new(), still: Some("/a.jpg".into()) }]);
    }

    #[test]
    fn keys_languages_and_encoding() {
        assert!(valid_key("0123456789abcdef0123456789abcdef"));
        assert!(valid_key("eyJhbGciOiJIUzI1NiJ9.eyJhdWQiOiJ4In0.abc_-def"));
        assert!(!valid_key("short") && !valid_key("0123456789abcdef0123456789abcde\"f"));
        assert!(valid_language("sv-SE") && !valid_language("sv&x=1"));
        assert_eq!(encode("Amélie & co"), "Am%C3%A9lie%20%26%20co");
        assert!(!is_image_path("/a.gif") && !is_image_path("a.jpg") && !is_image_path("/a/b.jpg"));
    }
}
