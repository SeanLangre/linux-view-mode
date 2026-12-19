//! Subtitles from OpenSubtitles.com for Movies mode, ported from the `subtitles_matcher` project.
//! Used only when an API key is set, and only when someone asks for subtitles: the file's
//! OpenSubtitles hash, or its title, year and episode number, are sent.
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{process::Command, sync::Mutex};

use crate::{
    gql::quote,
    helix::{curl, valid_url},
    movies_library::{Item, Kind, Library, normalize},
};

const DEFAULT_API: &str = "https://api.opensubtitles.com/api/v1";
const USER_AGENT: &str = concat!("CouchTube v", env!("CARGO_PKG_VERSION"));
const MAX_CANDIDATES: usize = 30;
/// A subtitle ending more than this long before the video probably belongs to another cut.
const MAX_CREDITS: f64 = 12.0 * 60.0;

/// What is searched for: one file of the library.
#[derive(Clone, Debug)]
pub struct Wanted {
    pub path: PathBuf,
    /// The film's title, or the series' name.
    pub title: String,
    pub year: Option<u16>,
    pub episode: Option<(u32, u32)>,
}

impl Wanted {
    pub fn new(library: &Library, item: &Item) -> Self {
        match item.kind {
            Kind::Movie => Self { path: item.path.clone(), title: item.title.clone(), year: item.year, episode: None },
            Kind::Episode { season, episode, .. } => Self {
                path: item.path.clone(),
                title: library.series_of(item).map(|s| s.name.clone()).unwrap_or_default(),
                year: None,
                episode: Some((season, episode)),
            },
        }
    }

    /// Episode 0 means the number is not known, so only the file's hash can find it.
    fn searchable(&self) -> bool {
        !self.title.is_empty() && self.episode.is_none_or(|(_, episode)| episode > 0)
    }

    fn target(&self, language: &str) -> PathBuf {
        let stem = self.path.file_stem().unwrap_or_default().to_string_lossy();
        self.path.with_file_name(format!("{stem}.{language}.srt"))
    }
}

/// One subtitle on offer, best first in a list.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Candidate {
    pub file_id: u64,
    pub release: String,
    pub downloads: u64,
    /// Made for exactly this file.
    pub exact: bool,
    pub fps: Option<f64>,
    #[serde(skip)]
    title: String,
    #[serde(skip)]
    year: Option<u16>,
    #[serde(skip)]
    episode: Option<(u32, u32)>,
}

#[derive(Debug)]
pub struct Saved {
    pub path: PathBuf,
    pub remaining: Option<i64>,
    pub warning: Option<String>,
}

#[derive(Default)]
struct Session {
    token: Option<String>,
    /// The server the login named.
    api: Option<String>,
}

pub struct Subs {
    key: Option<String>,
    login: Option<(String, String)>,
    api: String,
    /// Set by `COUCHTUBE_OPENSUBTITLES_URL`: a test server, whose links may be plain http.
    custom: bool,
    /// Also keeps requests one at a time.
    session: Mutex<Session>,
    /// What **G** already fetched since CouchTube started, so pressing it again tries the next one.
    tried: std::sync::Mutex<HashMap<(PathBuf, String), HashSet<u64>>>,
}

impl Subs {
    /// The variables `subtitles_matcher` uses, from the environment or from its
    /// `~/.config/subtitles_matcher/.env`.
    pub fn from_env() -> Self {
        let file = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .and_then(|dir| std::fs::read_to_string(dir.join("subtitles_matcher/.env")).ok())
            .map(|text| parse_env(&text))
            .unwrap_or_default();
        let get = |name: &str| std::env::var(name).ok().or_else(|| file.get(name).cloned()).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        let custom = get("COUCHTUBE_OPENSUBTITLES_URL").filter(|u| valid_url(u));
        Self {
            key: get("OPENSUBTITLES_API_KEY"),
            login: get("OPENSUBTITLES_USERNAME").zip(get("OPENSUBTITLES_PASSWORD")),
            custom: custom.is_some(),
            api: custom.unwrap_or_else(|| DEFAULT_API.into()),
            session: Mutex::default(),
            tried: Default::default(),
        }
    }

    pub fn configured(&self) -> bool {
        self.key.is_some()
    }

    /// Ranked subtitles for a file. Searching does not count against the daily downloads.
    pub async fn search(&self, wanted: &Wanted, language: &str) -> Result<Vec<Candidate>> {
        let mut session = self.session.lock().await;
        let mut found: Vec<Candidate> = vec![];
        let path = wanted.path.clone();
        // The hash names the exact release, so it goes first.
        if let Some(hash) = tokio::task::spawn_blocking(move || movie_hash(&path)).await?.context("could not read the video file")? {
            let answer = self.call(&mut session, &query(&[("languages", language.into()), ("moviehash", hash)]), None).await?;
            found.extend(candidates(&answer, language).into_iter().filter(|c| c.exact));
        }
        if wanted.searchable() {
            let mut params = vec![("languages", language.to_owned()), ("query", wanted.title.to_lowercase())];
            match wanted.episode {
                Some((season, episode)) => params.extend([
                    ("type", "episode".into()),
                    ("season_number", season.to_string()),
                    ("episode_number", episode.to_string()),
                ]),
                None => {
                    params.push(("type", "movie".into()));
                    params.extend(wanted.year.map(|y| ("year", y.to_string())));
                }
            }
            let answer = self.call(&mut session, &query(&params), None).await?;
            for candidate in candidates(&answer, language) {
                if !found.iter().any(|c| c.file_id == candidate.file_id) {
                    found.push(candidate);
                }
            }
        }
        drop(session);
        let (fps, _) = probe(&wanted.path).await;
        rank(wanted, fps, &mut found);
        found.truncate(MAX_CANDIDATES);
        Ok(found)
    }

    /// Downloads one subtitle to `<video>.<language>.srt`. The first file it
    /// replaces is kept as `.srt.bak`.
    pub async fn download(&self, wanted: &Wanted, language: &str, file_id: u64) -> Result<Saved> {
        let target = wanted.target(language);
        let partial = target.with_extension("srt.part");
        // Find out that the folder is read-only before spending a download on it.
        tokio::fs::write(&partial, b"").await.with_context(|| format!("cannot write to {}", target.parent().unwrap_or(Path::new("/")).display()))?;
        let result = self.download_to(wanted, file_id, &partial, &target).await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&partial).await;
        } else {
            self.tried.lock().unwrap().entry((wanted.path.clone(), language.to_owned())).or_default().insert(file_id);
        }
        result
    }

    async fn download_to(&self, wanted: &Wanted, file_id: u64, partial: &Path, target: &Path) -> Result<Saved> {
        let mut session = self.session.lock().await;
        let body = json!({ "file_id": file_id });
        self.log_in(&mut session).await?;
        let answer = self.call(&mut session, "/download", Some(&body)).await?;
        drop(session);
        let link = answer["link"].as_str().filter(|l| l.starts_with("https://") || (self.custom && l.starts_with("http://"))).context("OpenSubtitles sent no download link")?;
        let config = format!(
            "silent\nshow-error\nlocation\nproto-redir = \"=https\"\nmax-time = 18\nmax-filesize = 10000000\nuser-agent = \"{USER_AGENT}\"\nurl = \"{}\"\noutput = \"{}\"\nwrite-out = \"\\n%{{http_code}}\"\n",
            quote(link),
            quote(&partial.to_string_lossy())
        );
        let (status, _) = curl(config).await?;
        let bytes = tokio::fs::read(partial).await.unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        if status != 200 || !text.contains("-->") {
            bail!("OpenSubtitles sent no subtitle file (HTTP {status})");
        }
        let (_, duration) = probe(&wanted.path).await;
        let warning = duration.and_then(|duration| length_warning(duration, &text));
        let backup = target.with_extension("srt.bak");
        if target.exists() && !backup.exists() {
            tokio::fs::rename(target, &backup).await?;
        }
        tokio::fs::rename(partial, target).await?;
        Ok(Saved { path: target.to_owned(), remaining: answer["remaining"].as_i64(), warning })
    }

    /// The best subtitle not tried yet (**G** while a film plays). `None`: nothing (more) to try.
    pub async fn fetch_best(&self, wanted: &Wanted, language: &str) -> Result<Option<Saved>> {
        let found = self.search(wanted, language).await?;
        let next = {
            let tried = self.tried.lock().unwrap();
            let tried = tried.get(&(wanted.path.clone(), language.to_owned()));
            found.into_iter().find(|c| tried.is_none_or(|t| !t.contains(&c.file_id)))
        };
        match next {
            Some(candidate) => Ok(Some(self.download(wanted, language, candidate.file_id).await?)),
            None => Ok(None),
        }
    }

    /// An account raises the daily limit; without one a few downloads a day still work.
    async fn log_in(&self, session: &mut Session) -> Result<()> {
        let Some((username, password)) = &self.login else { return Ok(()) };
        if session.token.is_some() {
            return Ok(());
        }
        let body = json!({ "username": username, "password": password });
        let answer = self.call(session, "/login", Some(&body)).await.context("could not sign in to OpenSubtitles")?;
        session.token = Some(answer["token"].as_str().filter(|t| !t.is_empty()).context("OpenSubtitles sent no login token")?.to_owned());
        session.api = answer["base_url"].as_str().filter(|h| !self.custom && is_api_host(h)).map(|h| format!("https://{h}/api/v1"));
        Ok(())
    }

    async fn call(&self, session: &mut Session, path: &str, body: Option<&Value>) -> Result<Value> {
        let key = self.key.as_deref().context("no OpenSubtitles API key is set")?;
        let api = session.api.as_deref().unwrap_or(&self.api);
        let mut config = format!(
            "silent\nshow-error\nmax-time = 18\nuser-agent = \"{USER_AGENT}\"\nheader = \"Accept: application/json\"\nheader = \"Api-Key: {}\"\n",
            quote(key)
        );
        if let Some(token) = &session.token {
            config.push_str(&format!("header = \"Authorization: Bearer {}\"\n", quote(token)));
        }
        match body {
            Some(body) => config.push_str(&format!("header = \"Content-Type: application/json\"\ndata-raw = \"{}\"\n", quote(&body.to_string()))),
            None => config.push_str("location\nmax-redirs = 3\nproto-redir = \"=https\"\n"),
        }
        config.push_str(&format!("url = \"{}\"\nwrite-out = \"\\n%{{http_code}}\"\n", quote(&format!("{api}{path}"))));
        let (status, text) = curl(config).await?;
        let answer = serde_json::from_str::<Value>(&text);
        if status == 200 {
            return answer.context("OpenSubtitles sent something that is not JSON");
        }
        let message: String = answer.ok().and_then(|v| v["message"].as_str().map(|m| m.chars().take(200).collect())).unwrap_or_default();
        match status {
            401 | 403 => {
                // An expired login: the next try signs in again.
                *session = Session::default();
                bail!("OpenSubtitles refused the API key or login: {message}")
            }
            406 => bail!("no OpenSubtitles downloads left today: {message}"),
            429 => bail!("OpenSubtitles asks to slow down, try again shortly"),
            _ => bail!("OpenSubtitles answered HTTP {status}: {message}"),
        }
    }
}

/// `KEY=value` lines; quotes around the value are dropped.
fn parse_env(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| {
            let value = value.trim();
            let bare = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q)?.strip_suffix(*q)).unwrap_or(value);
            (name.trim().trim_start_matches("export ").to_owned(), bare.to_owned())
        })
        .collect()
}

fn is_api_host(host: &str) -> bool {
    host.ends_with(".opensubtitles.com") && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

/// Sorted names, lowercase values and `+` for spaces: anything else costs a redirect.
fn query(params: &[(&str, String)]) -> String {
    let mut params = params.to_vec();
    params.sort();
    let encode = |text: &str| -> String {
        text.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
                b' ' => "+".into(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    };
    let pairs: Vec<String> = params.iter().map(|(name, value)| format!("{name}={}", encode(value))).collect();
    format!("/subtitles?{}", pairs.join("&"))
}

/// The usable subtitles of an answer, without machine translations.
fn candidates(answer: &Value, language: &str) -> Vec<Candidate> {
    let number = |v: &Value| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok());
    answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| &entry["attributes"])
        .filter(|a| a["machine_translated"] != true && a["ai_translated"] != true)
        .filter(|a| a["language"].as_str().is_some_and(|l| l.eq_ignore_ascii_case(language)))
        .filter_map(|a| {
            let feature = &a["feature_details"];
            let episode = number(&feature["season_number"])
                .zip(number(&feature["episode_number"]))
                .map(|(s, e)| (s as u32, e as u32))
                .filter(|&(s, e)| s > 0 || e > 0);
            let title = feature["title"].as_str();
            let title = if episode.is_some() { feature["parent_title"].as_str().or(title) } else { title };
            Some(Candidate {
                file_id: a["files"][0]["file_id"].as_u64()?,
                release: a["release"].as_str().unwrap_or_default().trim().chars().take(200).collect(),
                downloads: a["download_count"].as_u64().unwrap_or(0),
                exact: a["moviehash_match"] == true,
                fps: a["fps"].as_f64().filter(|f| *f > 0.0),
                title: title.unwrap_or_default().to_owned(),
                year: number(&feature["year"]).and_then(|y| y.try_into().ok()),
                episode,
            })
        })
        .collect()
}

/// Drops other titles, then orders by exact file, frame rate, likeness of the release names, popularity.
fn rank(wanted: &Wanted, fps: Option<f64>, list: &mut Vec<Candidate>) {
    list.retain(|c| c.exact || matches(wanted, c));
    let stem = wanted.path.file_stem().unwrap_or_default().to_string_lossy();
    let mut ours = tokens(&stem);
    if let Some(folder) = wanted.path.parent().and_then(Path::file_name) {
        ours.extend(tokens(&folder.to_string_lossy()));
    }
    let title = tokens(&wanted.title);
    ours.retain(|t| !title.contains(t) && wanted.year.is_none_or(|y| *t != y.to_string()));
    list.sort_by_key(|c| {
        let fps_fits = fps.zip(c.fps).is_none_or(|(a, b)| (a - b).abs() < 0.05);
        Reverse((c.exact, fps_fits, tokens(&c.release).intersection(&ours).count(), c.downloads))
    });
}

fn matches(wanted: &Wanted, candidate: &Candidate) -> bool {
    let plain = |title: &str| {
        let letters: String = title.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
        letters.strip_prefix("the").filter(|rest| !rest.is_empty()).map(str::to_owned).unwrap_or(letters)
    };
    let title = candidate.title.is_empty() || plain(&candidate.title) == plain(&wanted.title) || normalize(&candidate.title) == normalize(&wanted.title);
    let rest = match wanted.episode {
        Some(episode) => candidate.episode.is_some_and(|e| e == episode),
        None => wanted.year.zip(candidate.year).is_none_or(|(a, b)| a.abs_diff(b) <= 1),
    };
    title && rest
}

/// Words that describe a release: resolution, source, codec, group.
fn tokens(name: &str) -> HashSet<String> {
    name.to_lowercase()
        .replace("web-dl", "webdl")
        .replace("blu-ray", "bluray")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty() && !(t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit())))
        .map(str::to_owned)
        .collect()
}

/// OpenSubtitles' hash: the size plus the first and last 64 KiB as little-endian numbers.
fn movie_hash(path: &Path) -> Result<Option<String>> {
    const CHUNK: u64 = 64 * 1024;
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size < CHUNK * 2 {
        return Ok(None);
    }
    let mut hash = size;
    let mut buffer = vec![0u8; CHUNK as usize];
    for at in [0, size - CHUNK] {
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut buffer)?;
        hash = buffer.chunks_exact(8).map(|w| u64::from_le_bytes(w.try_into().expect("8 bytes"))).fold(hash, u64::wrapping_add);
    }
    Ok(Some(format!("{hash:016x}")))
}

/// Frame rate and length in seconds, as far as `ffprobe` can tell.
async fn probe(path: &Path) -> (Option<f64>, Option<f64>) {
    let run = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "V:0", "-show_entries", "stream=avg_frame_rate:format=duration", "-of", "json"])
        .arg(format!("file:{}", path.display()))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(15), run).await else { return (None, None) };
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
    let fps = answer["streams"][0]["avg_frame_rate"].as_str().and_then(|rate| {
        let (a, b) = rate.split_once('/')?;
        let (a, b): (f64, f64) = (a.parse().ok()?, b.parse().ok()?);
        (a > 0.0 && b > 0.0).then(|| a / b)
    });
    (fps, answer["format"]["duration"].as_str().and_then(|d| d.parse().ok()))
}

/// Says so when the subtitle ends long before the video, or after it.
fn length_warning(duration: f64, srt: &str) -> Option<String> {
    let seconds = |time: &str| -> Option<f64> {
        let time = time.split_whitespace().next()?.replace(',', ".");
        time.split(':').try_fold(0.0, |sum, part| Some(sum * 60.0 + part.parse::<f64>().ok()?))
    };
    let last = srt.lines().filter_map(|l| seconds(l.split_once("-->")?.1)).reduce(f64::max)?;
    (last < duration - MAX_CREDITS || last > duration + 60.0).then(|| {
        format!("It ends at {} min but the video is {} min long: it may be for another version.", (last / 60.0).round(), (duration / 60.0).round())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, release: &str, downloads: u64, fps: f64, title: &str) -> Value {
        json!({"attributes": {"language": "en", "release": release, "download_count": downloads, "fps": fps,
            "feature_details": {"title": title, "year": 2025}, "files": [{"file_id": id}]}})
    }

    #[test]
    fn ranks_title_frame_rate_and_release_before_popularity() {
        let wanted = Wanted { path: "/d/V H S Halloween (2025) (1080p AMZN WEB-DL x265).mkv".into(), title: "V H S Halloween".into(), year: Some(2025), episode: None };
        let mut machine = entry(5, "", 9, 0.0, "V/H/S/HALLOWEEN");
        machine["attributes"]["ai_translated"] = json!(true);
        let answer = json!({"data": [
            entry(1, "H.Is.for.Hawk.2025.1080p.AMZN.WEB-DL", 90_000, 23.976, "H Is for Hawk"),
            entry(2, "V.H.S.Halloween.2025.720p.AMZN.WEB-DL", 27_000, 29.97, "V/H/S/HALLOWEEN"),
            entry(3, "V.H.S.Halloween.2025.1080p.WEBRip", 500, 0.0, "V/H/S/HALLOWEEN"),
            entry(4, "V H S Halloween 2025 1080p AMZN WEB-DL x265", 100, 0.0, "V/H/S/HALLOWEEN"),
            machine,
        ]});
        let mut list = candidates(&answer, "en");
        rank(&wanted, Some(23.976), &mut list);
        assert_eq!(list.iter().map(|c| c.file_id).collect::<Vec<_>>(), [4, 3, 2]);
        assert!(candidates(&answer, "sv").is_empty());
    }

    #[test]
    fn episodes_match_only_the_same_episode() {
        let wanted = Wanted { path: "/x/a.mkv".into(), title: "Widows Bay".into(), year: None, episode: Some((1, 4)) };
        let of = |episode: Value| candidates(&json!({"data": [{"attributes": {"language": "EN", "files": [{"file_id": 1}],
            "feature_details": {"title": "Beach Reads", "parent_title": "Widow's Bay", "season_number": "1", "episode_number": episode}}}]}), "en").remove(0);
        assert!(matches(&wanted, &of(json!(4))));
        assert!(!matches(&wanted, &of(json!(5))));
        assert!(!Wanted { episode: Some((1, 0)), ..wanted }.searchable());
    }

    #[test]
    fn small_helpers() {
        assert_eq!(query(&[("query", "the matrix & co".into()), ("languages", "en".into())]), "/subtitles?languages=en&query=the+matrix+%26+co");
        let env = parse_env("# no\nexport A=\"x y\"\nB = 'z='\nC=plain\n");
        assert_eq!((env["A"].as_str(), env["B"].as_str(), env["C"].as_str()), ("x y", "z=", "plain"));
        assert!(is_api_host("vip-api.opensubtitles.com"));
        assert!(!is_api_host("evil.example/.opensubtitles.com"));
        let srt = "1\n00:00:01,000 --> 00:00:02,500\nHi\n\n2\n01:33:23,805 --> 01:33:28,913\nBye\n";
        assert_eq!(length_warning(5700.0, srt), None);
        assert!(length_warning(9000.0, srt).is_some());
        assert!(length_warning(3000.0, srt).is_some());
    }

    #[test]
    fn hashes_size_and_both_ends() {
        let path = std::env::temp_dir().join(format!("ct-moviehash-{}", std::process::id()));
        let mut data = vec![0u8; 3 * 65536];
        data[0] = 5;
        let last = data.len() - 8;
        data[last] = 7;
        std::fs::write(&path, &data).unwrap();
        assert_eq!(movie_hash(&path).unwrap(), Some(format!("{:016x}", 3 * 65536 + 12)));
        std::fs::write(&path, b"small").unwrap();
        assert_eq!(movie_hash(&path).unwrap(), None);
        std::fs::remove_file(path).unwrap();
    }
}
