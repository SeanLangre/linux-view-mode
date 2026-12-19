//! Movies mode (see `docs/README-movies.md`): films and series from folders on this box (or shares
//! mounted on it), played with mpv. The folders are chosen on the mode's settings screen. Details
//! and posters come from files next to the videos, from TMDB when a key is set, and otherwise from
//! a frame of the video grabbed with ffmpeg. There are no profiles: one resume list for the box.
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query, State, rejection::{JsonRejection, QueryRejection}},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::Semaphore};

use crate::{
    api::{ApiError, AppState, internal},
    db::Database,
    helix::valid_url,
    movies_db::Progress,
    movies_library::{self as library, Item, Kind, Library, Series},
    movies_subs::{Candidate, Subs, Wanted},
    movies_tmdb::{self as tmdb, EpisodeMeta, Meta, Tmdb},
    playback::MovieStart,
};

/// A library older than this is scanned again (in the background) when a screen loads.
const RESCAN_AFTER: Duration = Duration::from_secs(600);
/// TMDB found nothing: ask again after a week (the file may have been renamed meanwhile).
const RETRY_MISSES: i64 = 7 * 24 * 3600;
const ROW_SIZE: usize = 24;

/// A background task that runs once more if asked again while it runs.
#[derive(Default)]
struct Job {
    running: AtomicBool,
    pending: AtomicBool,
}
impl Job {
    /// True when the caller should start the task.
    fn request(&self) -> bool {
        self.pending.store(true, Ordering::SeqCst);
        !self.running.swap(true, Ordering::SeqCst)
    }
    /// Called by the task before each round: false when it is done.
    fn next_round(&self) -> bool {
        loop {
            if self.pending.swap(false, Ordering::SeqCst) {
                return true;
            }
            self.running.store(false, Ordering::SeqCst);
            if !self.pending.load(Ordering::SeqCst) || self.running.swap(true, Ordering::SeqCst) {
                return false;
            }
        }
    }
    fn busy(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

struct Inner {
    db: Database,
    library: RwLock<Arc<Library>>,
    scanned: StdMutex<Option<Instant>>,
    scan: Job,
    matching: Job,
    /// TMDB answers by key (`movie:<title>:<year>`, `tv:<series>:<year>`, `season:<id>:<n>`).
    meta: StdMutex<HashMap<String, (Option<String>, i64)>>,
    art_dir: PathBuf,
    /// Pictures that could not be made (no ffmpeg, unreadable file), not retried until a rescan.
    no_art: StdMutex<HashSet<String>>,
    frames: Semaphore,
    env_key: Option<String>,
    saved_key: StdMutex<Option<String>>,
    tmdb_error: StdMutex<Option<String>>,
    api: String,
    images: String,
    language: String,
    subs: Subs,
    /// **G** is being worked on: more presses wait for it.
    getting_subs: AtomicBool,
}

#[derive(Clone)]
pub struct Movies(Arc<Inner>);

/// One card. `kind`: `movie` and `episode` play, `series` opens the series page.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Card {
    pub kind: &'static str,
    pub id: String,
    pub title: String,
    pub meta: String,
    pub overview: String,
    /// Poster-shaped (2:3) rather than wide.
    pub poster: bool,
    pub resume: Option<f64>,
    pub completed: bool,
    pub length: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct Section {
    pub id: String,
    pub title: String,
    pub cards: Vec<Card>,
}

#[derive(Serialize, Debug)]
pub struct Screen {
    pub title: String,
    pub description: String,
    pub sections: Vec<Section>,
    /// Scanning the folders or looking films up on TMDB: the screen asks again shortly.
    pub busy: bool,
    pub folders: usize,
}

impl Movies {
    pub async fn new(db: Database, data_dir: &Path) -> Result<Self> {
        let art_dir = data_dir.join("movies-art");
        std::fs::create_dir_all(&art_dir).context("could not create the movie picture folder")?;
        let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let env_key = env("COUCHTUBE_TMDB_KEY").filter(|key| {
            let ok = tmdb::valid_key(key);
            if !ok {
                tracing::warn!("COUCHTUBE_TMDB_KEY is not a TMDB API key or read access token; ignoring it");
            }
            ok
        });
        let saved_key = db.movie_setting("tmdb_key").await?.filter(|k| tmdb::valid_key(k));
        let meta = db.movie_meta_all().await?;
        let movies = Self(Arc::new(Inner {
            db,
            library: RwLock::new(Arc::new(Library::default())),
            scanned: StdMutex::new(None),
            scan: Job::default(),
            matching: Job::default(),
            meta: StdMutex::new(meta),
            art_dir,
            no_art: StdMutex::new(HashSet::new()),
            frames: Semaphore::new(2),
            env_key,
            saved_key: StdMutex::new(saved_key),
            tmdb_error: StdMutex::new(None),
            api: env("COUCHTUBE_TMDB_URL").filter(|u| valid_url(u)).unwrap_or_else(|| tmdb::DEFAULT_API.into()),
            images: env("COUCHTUBE_TMDB_IMAGE_URL").filter(|u| valid_url(u)).unwrap_or_else(|| tmdb::DEFAULT_IMAGES.into()),
            language: env("COUCHTUBE_TMDB_LANGUAGE").filter(|l| tmdb::valid_language(l)).unwrap_or_else(|| "en-US".into()),
            subs: Subs::from_env(),
            getting_subs: AtomicBool::new(false),
        }));
        movies.rescan();
        Ok(movies)
    }

    pub fn library(&self) -> Arc<Library> {
        self.0.library.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn busy(&self) -> bool {
        self.0.scan.busy() || self.0.matching.busy()
    }

    fn tmdb(&self) -> Option<Tmdb> {
        let key = self.0.env_key.clone().or_else(|| self.0.saved_key.lock().unwrap().clone())?;
        Some(Tmdb::new(key, self.0.api.clone(), self.0.images.clone(), self.0.language.clone()))
    }

    /// Scans the folders again in the background (then looks new titles up on TMDB).
    pub fn rescan(&self) {
        if !self.0.scan.request() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            while this.0.scan.next_round() {
                let folders: Vec<PathBuf> = match this.0.db.movie_folders().await {
                    Ok(folders) => folders.into_iter().map(PathBuf::from).collect(),
                    Err(err) => {
                        tracing::error!("could not read the movie folders: {err:#}");
                        continue;
                    }
                };
                let started = Instant::now();
                let scanned = tokio::task::spawn_blocking(move || library::scan(&folders)).await;
                match scanned {
                    Ok(scanned) => {
                        tracing::info!(files = scanned.items.len(), series = scanned.series.len(), "scanned the movie folders in {:.1?}", started.elapsed());
                        *this.0.library.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(scanned);
                        *this.0.scanned.lock().unwrap() = Some(Instant::now());
                        this.0.no_art.lock().unwrap().clear();
                    }
                    Err(err) => tracing::error!("the movie scan failed: {err}"),
                }
            }
            this.look_up();
        });
    }

    /// Scans again if the library is old, without waiting for it.
    fn freshen(&self) {
        let old = self.0.scanned.lock().unwrap().is_none_or(|at| at.elapsed() > RESCAN_AFTER);
        if old && !self.0.scan.busy() {
            self.rescan();
        }
    }

    // ---- TMDB -----------------------------------------------------------------------------------

    fn meta<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let meta = self.0.meta.lock().unwrap();
        meta.get(key).and_then(|(json, _)| json.as_deref()).and_then(|json| serde_json::from_str(json).ok())
    }

    /// Needs asking: never asked, or a miss older than a week.
    fn unknown(&self, key: &str) -> bool {
        let now = unix_now();
        self.0.meta.lock().unwrap().get(key).is_none_or(|(json, at)| json.is_none() && now - at > RETRY_MISSES)
    }

    async fn remember<T: Serialize>(&self, key: &str, value: Option<&T>) -> Result<()> {
        let json = value.map(serde_json::to_string).transpose()?;
        self.0.db.movie_meta_put(key, json.clone()).await?;
        self.0.meta.lock().unwrap().insert(key.to_owned(), (json, unix_now()));
        Ok(())
    }

    /// Looks every film, series and season TMDB has not been asked about yet up, one at a time.
    fn look_up(&self) {
        if self.tmdb().is_none() || !self.0.matching.request() {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            while this.0.matching.next_round() {
                let Some(client) = this.tmdb() else { continue };
                match this.look_up_all(&client).await {
                    Ok(()) => *this.0.tmdb_error.lock().unwrap() = None,
                    Err(err) => {
                        tracing::warn!("TMDB lookup stopped: {err:#}");
                        *this.0.tmdb_error.lock().unwrap() = Some(format!("{err:#}"));
                    }
                }
            }
        });
    }

    async fn look_up_all(&self, client: &Tmdb) -> Result<()> {
        let library = self.library();
        let pause = || tokio::time::sleep(Duration::from_millis(120));
        let mut asked = HashSet::new();
        for id in &library.movies {
            let item = &library.items[id];
            let key = movie_key(item);
            if self.unknown(&key) && asked.insert(key.clone()) {
                let found = client.movie(&item.title, item.year).await?;
                self.remember(&key, found.as_ref()).await?;
                pause().await;
            }
        }
        for series in &library.series {
            let key = series_key(series);
            if self.unknown(&key) {
                let found = client.series(&series.name, series.year).await?;
                self.remember(&key, found.as_ref()).await?;
                pause().await;
            }
            let Some(found) = self.meta::<Meta>(&key) else { continue };
            let seasons: HashSet<u32> = series.episodes.iter().filter_map(|id| season_of(&library.items[id])).collect();
            for season in seasons {
                let key = season_key(found.id, season);
                if self.unknown(&key) {
                    let episodes = client.season(found.id, season).await?;
                    self.remember(&key, (!episodes.is_empty()).then_some(&episodes)).await?;
                    pause().await;
                }
            }
        }
        Ok(())
    }

    fn movie_meta(&self, item: &Item) -> Option<Meta> {
        self.meta(&movie_key(item))
    }
    fn series_meta(&self, series: &Series) -> Option<Meta> {
        self.meta(&series_key(series))
    }
    fn episode_meta(&self, library: &Library, item: &Item) -> Option<EpisodeMeta> {
        let Kind::Episode { season, episode, .. } = item.kind else { return None };
        let series = self.series_meta(library.series_of(item)?)?;
        self.meta::<Vec<EpisodeMeta>>(&season_key(series.id, season))?.into_iter().find(|e| e.episode == episode)
    }

    // ---- cards ----------------------------------------------------------------------------------

    fn movie_card(&self, item: &Item, progress: &HashMap<String, Progress>) -> Card {
        let meta = self.movie_meta(item);
        let year = meta.as_ref().and_then(|m| m.year).or(item.year);
        let rating = meta.as_ref().and_then(|m| m.rating).map(|r| format!("★ {r:.1}"));
        let mut card = Card {
            kind: "movie",
            id: item.id.clone(),
            title: meta.as_ref().map(|m| m.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| item.title.clone()),
            meta: [year.map(|y| y.to_string()), rating].into_iter().flatten().collect::<Vec<_>>().join(" · "),
            overview: meta.map(|m| m.overview).unwrap_or_default(),
            poster: true,
            resume: None,
            completed: false,
            length: None,
        };
        mark(&mut card, progress);
        card
    }

    fn episode_card(&self, library: &Library, item: &Item, progress: &HashMap<String, Progress>, with_series: bool) -> Card {
        let Kind::Episode { season, episode, .. } = item.kind else { return self.movie_card(item, progress) };
        let meta = self.episode_meta(library, item);
        let name = meta.as_ref().map(|m| m.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| item.title.clone());
        // Episode 0: a file with only a season (`Show S04 Title`).
        let code = if episode == 0 { format!("S{season:02}") } else { format!("S{season:02}E{episode:02}") };
        let name = if name.is_empty() && episode == 0 { item.path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default() } else { name };
        let series = library.series_of(item).map(|s| self.series_meta(s).map(|m| m.title).filter(|t| !t.is_empty()).unwrap_or_else(|| s.name.clone()));
        let (title, meta_line) = match (with_series, series) {
            (true, Some(series)) => (series, if name.is_empty() { code } else { format!("{code} · {name}") }),
            _ => (match (name.is_empty(), episode) {
                (_, 0) => name,
                (true, _) => format!("Episode {episode}"),
                (false, _) => format!("{episode}. {name}"),
            }, code),
        };
        let mut card = Card {
            kind: "episode",
            id: item.id.clone(),
            title,
            meta: meta_line,
            overview: meta.map(|m| m.overview).unwrap_or_default(),
            poster: false,
            resume: None,
            completed: false,
            length: None,
        };
        mark(&mut card, progress);
        card
    }

    fn series_card(&self, library: &Library, series: &Series, progress: &HashMap<String, Progress>) -> Card {
        let meta = self.series_meta(series);
        let seasons: HashSet<u32> = series.episodes.iter().filter_map(|id| season_of(&library.items[id])).collect();
        let watched = series.episodes.iter().filter(|id| progress.get(*id).is_some_and(|p| p.2)).count();
        let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let mut line = vec![count(seasons.len(), "season", "seasons"), count(series.episodes.len(), "episode", "episodes")];
        if let Some(rating) = meta.as_ref().and_then(|m| m.rating) {
            line.push(format!("★ {rating:.1}"));
        }
        Card {
            kind: "series",
            id: series.id.clone(),
            title: meta.as_ref().map(|m| m.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| series.name.clone()),
            meta: line.join(" · "),
            overview: meta.map(|m| m.overview).unwrap_or_default(),
            poster: true,
            resume: None,
            completed: watched == series.episodes.len() && watched > 0,
            length: None,
        }
    }

    fn screen(&self, title: &str, description: String, sections: Vec<Section>, folders: usize) -> Screen {
        Screen { title: title.into(), description, sections: sections.into_iter().filter(|s| !s.cards.is_empty()).collect(), busy: self.busy(), folders }
    }

    /// Home: Continue watching (unfinished files and the next episode of series in progress),
    /// then Recently added.
    pub async fn home(&self) -> Result<Screen> {
        self.freshen();
        let library = self.library();
        let progress = self.0.db.movie_progress().await?;
        let folders = self.0.db.movie_folders().await?.len();
        let mut next: Vec<(i64, Card)> = Vec::new();
        for (id, (position, duration, completed, at)) in &progress {
            let Some(item) = library.items.get(id) else { continue };
            if !*completed && *position >= 5.0 && duration.is_none_or(|d| *position < d - 5.0) {
                let card = match item.kind {
                    Kind::Movie => self.movie_card(item, &progress),
                    Kind::Episode { .. } => self.episode_card(&library, item, &progress, true),
                };
                next.push((*at, card));
            }
        }
        // Series whose latest watched episode is finished: the following one is next up.
        for series in &library.series {
            let latest = series.episodes.iter().filter_map(|id| progress.get(id).map(|p| (p.3, id))).max();
            let Some((at, id)) = latest else { continue };
            if !progress[id].2 {
                continue;
            }
            let item = &library.items[id];
            if let Some(following) = library.after(item).into_iter().next()
                && !progress.get(&following.id).is_some_and(|p| p.2 || p.0 >= 5.0)
            {
                next.push((at, self.episode_card(&library, following, &progress, true)));
            }
        }
        next.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let continuing = next.into_iter().map(|(_, card)| card).take(ROW_SIZE).collect();

        let mut recent: Vec<(i64, Card)> = library.movies.iter().map(|id| &library.items[id]).map(|item| (item.added, self.movie_card(item, &progress))).collect();
        recent.extend(library.series.iter().map(|s| (s.added, self.series_card(&library, s, &progress))));
        recent.sort_by_key(|(added, _)| std::cmp::Reverse(*added));
        let recent = recent.into_iter().map(|(_, card)| card).take(ROW_SIZE).collect();
        let sections = vec![
            Section { id: "continue".into(), title: "Continue watching".into(), cards: continuing },
            Section { id: "recent".into(), title: "Recently added".into(), cards: recent },
        ];
        Ok(self.screen("Movies", String::new(), sections, folders))
    }

    pub async fn all_movies(&self) -> Result<Screen> {
        self.freshen();
        let library = self.library();
        let progress = self.0.db.movie_progress().await?;
        let cards = library.movies.iter().map(|id| self.movie_card(&library.items[id], &progress)).collect();
        let folders = self.0.db.movie_folders().await?.len();
        Ok(self.screen("Films", String::new(), vec![Section { id: "movies".into(), title: String::new(), cards }], folders))
    }

    pub async fn all_series(&self) -> Result<Screen> {
        self.freshen();
        let library = self.library();
        let progress = self.0.db.movie_progress().await?;
        let cards = library.series.iter().map(|s| self.series_card(&library, s, &progress)).collect();
        let folders = self.0.db.movie_folders().await?.len();
        Ok(self.screen("Series", String::new(), vec![Section { id: "series".into(), title: String::new(), cards }], folders))
    }

    /// A series: its description, then one row per season.
    pub async fn series(&self, id: &str) -> Result<Option<Screen>> {
        let library = self.library();
        let Some(series) = library.series_by_id(id) else { return Ok(None) };
        let progress = self.0.db.movie_progress().await?;
        let meta = self.series_meta(series);
        let mut sections: Vec<Section> = Vec::new();
        for episode in &series.episodes {
            let item = &library.items[episode];
            let season = season_of(item).unwrap_or(0);
            let section_id = format!("season-{season}");
            if sections.last().is_none_or(|s| s.id != section_id) {
                let title = if season == 0 { "Specials".to_owned() } else { format!("Season {season}") };
                sections.push(Section { id: section_id, title, cards: vec![] });
            }
            sections.last_mut().expect("a section").cards.push(self.episode_card(&library, item, &progress, false));
        }
        let title = meta.as_ref().map(|m| m.title.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| series.name.clone());
        let folders = self.0.db.movie_folders().await?.len();
        Ok(Some(self.screen(&title, meta.map(|m| m.overview).unwrap_or_default(), sections, folders)))
    }

    /// Films and series whose name (or TMDB title) contains every word of `text`.
    pub async fn search(&self, text: &str) -> Result<Screen> {
        let library = self.library();
        let progress = self.0.db.movie_progress().await?;
        let words: Vec<String> = text.split_whitespace().map(library::normalize).filter(|w| !w.is_empty()).collect();
        let matches = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(|n| library::normalize(n)).collect();
            words.iter().all(|w| names.iter().any(|n| n.contains(w.as_str())))
        };
        let mut cards: Vec<Card> = Vec::new();
        for id in &library.movies {
            let item = &library.items[id];
            let card = self.movie_card(item, &progress);
            if matches(&[&item.title, &card.title]) {
                cards.push(card);
            }
        }
        for series in &library.series {
            let card = self.series_card(&library, series, &progress);
            if matches(&[&series.name, &card.title]) {
                cards.push(card);
            }
        }
        let folders = self.0.db.movie_folders().await?.len();
        Ok(self.screen(&format!("Search: {text}"), String::new(), vec![Section { id: "hits".into(), title: String::new(), cards }], folders))
    }

    /// What to play for an item, and the episodes after it.
    pub fn start(&self, id: &str) -> Option<(MovieStart, Vec<MovieStart>)> {
        let library = self.library();
        let item = library.items.get(id)?;
        let title = |item: &Item| match &item.kind {
            Kind::Movie => self.movie_meta(item).map(|m| m.title).filter(|t| !t.is_empty()).unwrap_or_else(|| item.title.clone()),
            Kind::Episode { season, episode, .. } => {
                let series = library.series_of(item).map(|s| s.name.clone()).unwrap_or_default();
                let name = self.episode_meta(&library, item).map(|m| m.name).filter(|n| !n.is_empty()).unwrap_or_else(|| item.title.clone());
                let code = if *episode == 0 { format!("S{season:02}") } else { format!("S{season:02}E{episode:02}") };
                [series, code, name].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
            }
        };
        let file = |item: &Item| MovieStart { item: item.id.clone(), path: item.path.clone(), title: title(item) };
        Some((file(item), library.after(item).into_iter().map(file).collect()))
    }

    // ---- pictures -------------------------------------------------------------------------------

    /// A card's picture: one next to the file, else TMDB's, else a frame of the video.
    pub async fn art(&self, id: &str) -> Option<(Vec<u8>, &'static str)> {
        let library = self.library();
        let (local, tmdb_picture, frame_of) = if let Some(item) = library.items.get(id) {
            let picture = match item.kind {
                Kind::Movie => self.movie_meta(item).and_then(|m| m.poster).map(|p| (p, "w342")),
                Kind::Episode { .. } => self.episode_meta(&library, item).and_then(|m| m.still).map(|p| (p, "w500")),
            };
            (item.art.clone(), picture, Some(item.clone()))
        } else if let Some(series) = library.series_by_id(id) {
            let first = series.episodes.first().and_then(|id| library.items.get(id)).cloned();
            (series.art.clone(), self.series_meta(series).and_then(|m| m.poster).map(|p| (p, "w342")), first)
        } else {
            return None;
        };
        if let Some(path) = local
            && let Ok(bytes) = tokio::fs::read(&path).await
        {
            return Some((bytes, image_type(&path)));
        }
        if let Some((picture, size)) = tmdb_picture
            && let Some(client) = self.tmdb()
        {
            let file = self.0.art_dir.join(format!("tmdb-{size}-{}", picture.trim_start_matches('/')));
            if !file.exists()
                && let Err(err) = client.image(&picture, size, &file).await
            {
                tracing::debug!("no TMDB picture {picture}: {err:#}");
            }
            if let Ok(bytes) = tokio::fs::read(&file).await {
                return Some((bytes, image_type(&file)));
            }
        }
        let item = frame_of?;
        let file = self.frame(&item).await?;
        tokio::fs::read(&file).await.ok().map(|bytes| (bytes, "image/jpeg"))
    }

    /// A frame a few minutes into the video, saved once.
    async fn frame(&self, item: &Item) -> Option<PathBuf> {
        let file = self.0.art_dir.join(format!("frame-{}.jpg", item.id));
        if file.exists() {
            return Some(file);
        }
        if self.0.no_art.lock().unwrap().contains(&item.id) {
            return None;
        }
        let _permit = self.0.frames.acquire().await.ok()?;
        if file.exists() {
            return Some(file);
        }
        let partial = file.with_extension("part.jpg");
        let at = if item.kind == Kind::Movie { 420 } else { 150 };
        for seconds in [at, 20, 0] {
            // `file:` keeps ffmpeg from reading a name like `concat:…` as a protocol.
            let run = Command::new("ffmpeg")
                .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y", "-ss", &seconds.to_string(), "-i"])
                .arg(format!("file:{}", item.path.display()))
                .args(["-frames:v", "1", "-vf", "scale=480:-2", "-q:v", "4", "-f", "image2"])
                .arg(&partial)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .status();
            let ok = matches!(tokio::time::timeout(Duration::from_secs(30), run).await, Ok(Ok(status)) if status.success());
            if ok && std::fs::metadata(&partial).is_ok_and(|m| m.len() > 0) && std::fs::rename(&partial, &file).is_ok() {
                return Some(file);
            }
        }
        let _ = std::fs::remove_file(&partial);
        tracing::warn!(file=%item.path.display(), "ffmpeg could not grab a frame for a picture (not retried until the next scan)");
        self.0.no_art.lock().unwrap().insert(item.id.clone());
        None
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn image_type(path: &Path) -> &'static str {
    match path.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "image/jpeg",
    }
}

fn movie_key(item: &Item) -> String {
    format!("movie:{}:{}", library::normalize(&item.title), item.year.map(|y| y.to_string()).unwrap_or_default())
}
fn series_key(series: &Series) -> String {
    format!("tv:{}:{}", series.key, series.year.map(|y| y.to_string()).unwrap_or_default())
}
fn season_key(series: u64, season: u32) -> String {
    format!("season:{series}:{season}")
}
fn season_of(item: &Item) -> Option<u32> {
    match item.kind {
        Kind::Episode { season, .. } => Some(season),
        Kind::Movie => None,
    }
}

/// `1 h 52 min`, `48 min`.
fn length(seconds: f64) -> String {
    let minutes = (seconds / 60.0).round() as u64;
    if minutes >= 60 { format!("{} h {} min", minutes / 60, minutes % 60) } else { format!("{minutes} min") }
}

/// Resume point, watched mark and length from the box's resume list.
fn mark(card: &mut Card, progress: &HashMap<String, Progress>) {
    if let Some(&(position, duration, completed, _)) = progress.get(&card.id) {
        card.completed = completed;
        card.resume = (!completed && position >= 5.0 && duration.is_none_or(|d| position < d - 5.0)).then_some(position);
        card.length = duration.map(length);
    }
}

// ---- folders --------------------------------------------------------------------------------

#[derive(Serialize)]
struct Folder {
    name: String,
    path: String,
}

/// Where the folder browser starts: home, and the usual places disks and shares are mounted.
fn browse_roots() -> Vec<Folder> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let user = std::env::var("USER").unwrap_or_default();
    let mut places = vec![];
    if let Some(home) = &home {
        places.push(("Home".to_owned(), home.clone()));
        for name in ["Videos", "Movies", "Downloads"] {
            places.push((name.to_owned(), home.join(name)));
        }
    }
    places.extend([("/mnt".to_owned(), PathBuf::from("/mnt")), ("/media".to_owned(), PathBuf::from("/media"))]);
    if !user.is_empty() {
        places.push((format!("/run/media/{user}"), PathBuf::from(format!("/run/media/{user}"))));
    }
    places.push(("/srv".to_owned(), PathBuf::from("/srv")));
    places
        .into_iter()
        .filter(|(_, path)| path.is_dir())
        .map(|(name, path)| Folder { name, path: path.to_string_lossy().into_owned() })
        .collect()
}

fn subfolders(path: &Path) -> Result<Vec<Folder>> {
    let mut folders: Vec<Folder> = std::fs::read_dir(path)?
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter(|e| std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir()))
        .map(|e| Folder { name: e.file_name().to_string_lossy().into_owned(), path: e.path().to_string_lossy().into_owned() })
        .take(1000)
        .collect();
    folders.sort_by_key(|f| f.name.to_lowercase());
    Ok(folders)
}

/// A folder path from the screen: absolute, no `..`, an existing folder. Returned without a trailing slash.
fn checked_folder(path: &str) -> Result<PathBuf> {
    let path = Path::new(path.trim());
    if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) || path.as_os_str().len() > 4096 {
        bail!("not an absolute folder path");
    }
    if !path.is_dir() {
        bail!("no such folder");
    }
    Ok(path.components().collect())
}

// ---- routes ---------------------------------------------------------------------------------

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/movies/home", get(home))
        .route("/movies/films", get(films))
        .route("/movies/series", get(series_list))
        .route("/movies/series/{id}", get(series_page))
        .route("/movies/search", get(search))
        .route("/movies/art/{id}", get(art))
        .route("/movies/play", post(play))
        .route("/movies/command", post(command))
        .route("/movies/subs", post(save_subs))
        .route("/movies/subs/{id}", get(find_subs))
        .route("/movies/watched", post(watched))
        .route("/movies/settings", get(settings).put(set_settings))
        .route("/movies/folders", post(add_folder).delete(remove_folder))
        .route("/movies/browse", get(browse))
        .route("/movies/rescan", post(rescan))
}

fn bad(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

fn checked(id: &str) -> Result<(), ApiError> {
    if library::is_id(id) { Ok(()) } else { Err(bad("invalid id")) }
}

async fn home(State(state): State<AppState>) -> Result<Json<Screen>, ApiError> {
    Ok(Json(state.movies.home().await.map_err(internal)?))
}

async fn films(State(state): State<AppState>) -> Result<Json<Screen>, ApiError> {
    Ok(Json(state.movies.all_movies().await.map_err(internal)?))
}

async fn series_list(State(state): State<AppState>) -> Result<Json<Screen>, ApiError> {
    Ok(Json(state.movies.all_series().await.map_err(internal)?))
}

async fn series_page(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Result<Json<Screen>, ApiError> {
    checked(&id)?;
    let screen = state.movies.series(&id).await.map_err(internal)?;
    Ok(Json(screen.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "this series is no longer in the library"))?))
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

async fn search(State(state): State<AppState>, query: Result<Query<SearchQuery>, QueryRejection>) -> Result<Json<Screen>, ApiError> {
    let Query(query) = query.map_err(|_| bad("invalid query"))?;
    let text = query.q.trim();
    if text.is_empty() || text.chars().count() > 100 {
        return Err(bad("search text must be 1-100 characters"));
    }
    Ok(Json(state.movies.search(text).await.map_err(internal)?))
}

async fn art(State(state): State<AppState>, UrlPath(id): UrlPath<String>) -> Response {
    if !library::is_id(&id) {
        return bad("invalid id").into_response();
    }
    match state.movies.art(&id).await {
        Some((bytes, kind)) => ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "public, max-age=3600")], bytes).into_response(),
        None => ApiError::new(StatusCode::NOT_FOUND, "no picture").into_response(),
    }
}

#[derive(Deserialize)]
struct PlayRequest {
    id: String,
    start: Option<f64>,
}

async fn play(State(state): State<AppState>, body: Result<Json<PlayRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| bad("expected {id} JSON"))?;
    checked(&request.id)?;
    if request.start.is_some_and(|s| !s.is_finite() || !(0.0..=1_000_000.0).contains(&s)) {
        return Err(bad("invalid start position"));
    }
    let (file, upcoming) = state.movies.start(&request.id).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "this file is no longer in the library"))?;
    if !file.path.is_file() {
        state.movies.rescan();
        return Err(ApiError::new(StatusCode::NOT_FOUND, "the file is gone (moved, deleted, or its disk is not mounted)"));
    }
    let subtitles = state.profiles.db.movie_setting("subtitles").await.map_err(internal)?;
    let _transition = state.transition.lock().await;
    state.playback.play_movie(file, request.start, subtitles, upcoming).await.map_err(|err| {
        tracing::error!("could not start a local file: {err:#}");
        ApiError::new(StatusCode::BAD_GATEWAY, "could not start mpv, check the server log")
    })?;
    Ok(Json(json!({ "status": "starting" })))
}

#[derive(Deserialize)]
struct CommandRequest {
    cmd: String,
    value: Option<f64>,
}

/// Keys pressed in the CouchTube window while mpv plays (in case mpv's window did not get the
/// keyboard): the same actions as mpv's own keys.
async fn command(State(state): State<AppState>, body: Result<Json<CommandRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| bad("expected {cmd} JSON"))?;
    let number = request.value.filter(|v| v.is_finite());
    let mpv = match request.cmd.as_str() {
        "pause" => vec![json!("cycle"), json!("pause")],
        "mute" => vec![json!("cycle"), json!("mute")],
        "subtitles" => vec![json!("cycle"), json!("sub")],
        // `osd-auto` shows the new value, as mpv's own keys do.
        "sub_delay" => match number.ok_or_else(|| bad("sub_delay needs a value"))? {
            0.0 => vec![json!("osd-auto"), json!("set"), json!("sub-delay"), json!("0")],
            step => vec![json!("osd-auto"), json!("add"), json!("sub-delay"), json!(step.clamp(-10.0, 10.0).to_string())],
        },
        "get_subs" => {
            tokio::spawn(subs_for_playing(state.clone()));
            return Ok(Json(json!({ "ok": true })));
        }
        "audio" => vec![json!("cycle"), json!("audio")],
        "info" => vec![json!("show-progress")],
        "seek" => vec![json!("seek"), json!(number.ok_or_else(|| bad("seek needs a value"))?.clamp(-600.0, 600.0))],
        "volume" => vec![json!("add"), json!("volume"), json!(number.ok_or_else(|| bad("volume needs a value"))?.clamp(-20.0, 20.0))],
        "next" => {
            let _transition = state.transition.lock().await;
            let next = state.playback.next_movie().await.map_err(internal)?;
            return Ok(Json(json!({ "next": next })));
        }
        _ => return Err(bad("unknown command")),
    };
    state.playback.player.command(&mpv).await.map_err(|_| ApiError::new(StatusCode::CONFLICT, "nothing is playing"))?;
    Ok(Json(json!({ "ok": true })))
}

// ---- subtitles from OpenSubtitles -----------------------------------------------------------

/// The language to fetch: the settings' choice, else English.
async fn subs_language(state: &AppState) -> Result<String> {
    Ok(state.profiles.db.movie_setting("subtitles").await?.filter(|l| l != "off").unwrap_or_else(|| "en".into()))
}

fn wanted(state: &AppState, id: &str) -> Option<Wanted> {
    let library = state.movies.library();
    library.items.get(id).map(|item| Wanted::new(&library, item))
}

#[derive(Deserialize)]
struct SubsQuery {
    lang: Option<String>,
}

#[derive(Serialize)]
struct SubsList {
    configured: bool,
    language: String,
    candidates: Vec<Candidate>,
}

async fn find_subs(State(state): State<AppState>, UrlPath(id): UrlPath<String>, query: Result<Query<SubsQuery>, QueryRejection>) -> Result<Json<SubsList>, ApiError> {
    checked(&id)?;
    let Query(query) = query.map_err(|_| bad("invalid query"))?;
    let language = match query.lang {
        Some(lang) if crate::profiles::valid_language(&lang) => lang,
        Some(_) => return Err(bad("invalid language")),
        None => subs_language(&state).await.map_err(internal)?,
    };
    let wanted = wanted(&state, &id).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "this file is no longer in the library"))?;
    let subs = &state.movies.0.subs;
    let candidates = if subs.configured() { subs.search(&wanted, &language).await.map_err(subs_error)? } else { vec![] };
    Ok(Json(SubsList { configured: subs.configured(), language, candidates }))
}

fn subs_error(err: anyhow::Error) -> ApiError {
    tracing::warn!("subtitles: {err:#}");
    ApiError::new(StatusCode::BAD_GATEWAY, format!("{err:#}"))
}

#[derive(Deserialize)]
struct SaveSubsRequest {
    id: String,
    lang: String,
    file_id: u64,
}

async fn save_subs(State(state): State<AppState>, body: Result<Json<SaveSubsRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| bad("expected {id, lang, file_id} JSON"))?;
    checked(&request.id)?;
    if !crate::profiles::valid_language(&request.lang) {
        return Err(bad("invalid language"));
    }
    let wanted = wanted(&state, &request.id).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "this file is no longer in the library"))?;
    let saved = state.movies.0.subs.download(&wanted, &request.lang, request.file_id).await.map_err(subs_error)?;
    // The offset belonged to the old subtitles.
    state.profiles.db.set_movie_sub_delay(&request.id, 0.0).await.map_err(internal)?;
    let name = saved.path.file_name().unwrap_or_default().to_string_lossy();
    Ok(Json(json!({ "file": name, "remaining": saved.remaining, "warning": saved.warning })))
}

/// **G** while a film plays: fetches the best subtitles not tried yet and shows them at once.
pub async fn subs_for_playing(state: AppState) {
    let busy = &state.movies.0.getting_subs;
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let player = &state.playback.player;
    let playing = player.status().await.ok().and_then(|s| Some((s.id?.strip_prefix("movies:")?.to_owned(), s.session)));
    if let Some((id, session)) = playing {
        let _ = player.command(&[json!("show-text"), json!("Looking for subtitles…"), json!(20000)]).await;
        let result = playing_subs(&state, &id, session).await;
        let message = result.unwrap_or_else(|err| {
            tracing::warn!("subtitles: {err:#}");
            format!("{err:#}")
        });
        if player.status().await.is_ok_and(|s| s.session == session) {
            let _ = player.command(&[json!("show-text"), json!(message), json!(6000)]).await;
        }
    }
    busy.store(false, Ordering::SeqCst);
}

async fn playing_subs(state: &AppState, id: &str, session: Option<u64>) -> Result<String> {
    let subs = &state.movies.0.subs;
    if !subs.configured() {
        bail!("No OpenSubtitles key is set: see the Movies settings");
    }
    let language = subs_language(state).await?;
    let wanted = wanted(state, id).context("this file is no longer in the library")?;
    let Some(saved) = subs.fetch_best(&wanted, &language).await? else {
        return Ok(format!("No (more) subtitles found ({language})"));
    };
    let player = &state.playback.player;
    if player.status().await?.session == session {
        player.command(&[json!("sub-add"), json!(saved.path.to_string_lossy()), json!("select"), json!("OpenSubtitles"), json!(language)]).await?;
        player.command(&[json!("set"), json!("sub-delay"), json!("0")]).await?;
        player.command(&[json!("set"), json!("sub-visibility"), json!("yes")]).await?;
    } else {
        state.profiles.db.set_movie_sub_delay(id, 0.0).await?;
    }
    let left = saved.remaining.map(|n| format!(" · {n} downloads left today")).unwrap_or_default();
    let warning = saved.warning.map(|w| format!("\n{w}")).unwrap_or_default();
    Ok(format!("Subtitles added ({language}){left}\nWrong ones? Press G again{warning}"))
}

#[derive(Deserialize)]
struct WatchedRequest {
    id: String,
    watched: bool,
}

/// **W**: marks a film or episode watched, or clears its progress. On a series, all its episodes.
async fn watched(State(state): State<AppState>, body: Result<Json<WatchedRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| bad("expected {id, watched} JSON"))?;
    checked(&request.id)?;
    let library = state.movies.library();
    let ids: Vec<String> = match library.series_by_id(&request.id) {
        Some(series) => series.episodes.clone(),
        None if library.items.contains_key(&request.id) => vec![request.id.clone()],
        None => return Err(ApiError::new(StatusCode::NOT_FOUND, "not in the library")),
    };
    for id in ids {
        state.profiles.db.movie_set_watched(&id, request.watched).await.map_err(internal)?;
    }
    Ok(Json(json!({ "watched": request.watched })))
}

async fn settings(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let db = &state.profiles.db;
    let movies = &state.movies;
    let folders: Vec<Value> = db
        .movie_folders()
        .await
        .map_err(internal)?
        .into_iter()
        .map(|path| json!({ "exists": Path::new(&path).is_dir(), "path": path }))
        .collect();
    let tmdb = if movies.0.env_key.is_some() { "env" } else if movies.0.saved_key.lock().unwrap().is_some() { "saved" } else { "none" };
    let library = movies.library();
    Ok(Json(json!({
        "folders": folders,
        "tmdb": tmdb,
        "tmdb_error": movies.0.tmdb_error.lock().unwrap().clone(),
        "language": movies.0.language,
        "subtitles": db.movie_setting("subtitles").await.map_err(internal)?,
        "opensubtitles": movies.0.subs.configured(),
        "films": library.movies.len(),
        "series": library.series.len(),
        "episodes": library.items.len() - library.movies.len(),
        "busy": movies.busy(),
    })))
}

#[derive(Deserialize)]
struct SettingsRequest {
    /// An empty string forgets the saved key.
    tmdb_key: Option<String>,
    /// `off`, a language code (`sv`, `en`), or empty for each file's default.
    subtitles: Option<String>,
}

async fn set_settings(State(state): State<AppState>, body: Result<Json<SettingsRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| bad("expected settings JSON"))?;
    let db = &state.profiles.db;
    if let Some(subtitles) = request.subtitles {
        let subtitles = subtitles.trim();
        if !subtitles.is_empty() && subtitles != "off" && !crate::profiles::valid_language(subtitles) {
            return Err(bad("subtitles must be off, a language code, or empty"));
        }
        db.set_movie_setting("subtitles", Some(subtitles).filter(|s| !s.is_empty())).await.map_err(internal)?;
    }
    if let Some(key) = request.tmdb_key {
        let key = key.trim();
        if !key.is_empty() && !tmdb::valid_key(key) {
            return Err(bad("that does not look like a TMDB API key or read access token"));
        }
        let key = Some(key.to_owned()).filter(|k| !k.is_empty());
        db.set_movie_setting("tmdb_key", key.as_deref()).await.map_err(internal)?;
        *state.movies.0.saved_key.lock().unwrap() = key;
        *state.movies.0.tmdb_error.lock().unwrap() = None;
        state.movies.look_up();
    }
    settings(State(state)).await
}

#[derive(Deserialize)]
struct FolderRequest {
    path: String,
}

async fn add_folder(State(state): State<AppState>, body: Result<Json<FolderRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| bad("expected {path} JSON"))?;
    let path = checked_folder(&request.path).map_err(|err| bad(err.to_string()))?;
    state.profiles.db.add_movie_folder(&path.to_string_lossy()).await.map_err(internal)?;
    state.movies.rescan();
    settings(State(state)).await
}

async fn remove_folder(State(state): State<AppState>, body: Result<Json<FolderRequest>, JsonRejection>) -> Result<Json<Value>, ApiError> {
    let Json(request) = body.map_err(|_| bad("expected {path} JSON"))?;
    if !state.profiles.db.remove_movie_folder(&request.path).await.map_err(internal)? {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "that folder is not in the library"));
    }
    state.movies.rescan();
    settings(State(state)).await
}

#[derive(Deserialize)]
struct BrowseQuery {
    path: Option<String>,
}

/// The folder browser: without `path`, the usual starting places; with it, its subfolders.
async fn browse(query: Result<Query<BrowseQuery>, QueryRejection>) -> Result<Json<Value>, ApiError> {
    let Query(query) = query.map_err(|_| bad("invalid query"))?;
    let Some(path) = query.path.filter(|p| !p.is_empty()) else {
        return Ok(Json(json!({ "path": null, "parent": null, "folders": browse_roots() })));
    };
    let path = checked_folder(&path).map_err(|err| bad(err.to_string()))?;
    let folders = subfolders(&path).map_err(|_| ApiError::new(StatusCode::FORBIDDEN, "this folder cannot be read"))?;
    let parent = path.parent().map(|p| p.to_string_lossy().into_owned());
    Ok(Json(json!({ "path": path.to_string_lossy(), "parent": parent, "folders": folders })))
}

#[derive(Deserialize, Default)]
struct RescanRequest {
    /// Also ask TMDB again about everything.
    #[serde(default)]
    details: bool,
}

async fn rescan(State(state): State<AppState>, body: Option<Json<RescanRequest>>) -> Result<Json<Value>, ApiError> {
    let request = body.map(|Json(b)| b).unwrap_or_default();
    if request.details {
        state.profiles.db.movie_meta_clear().await.map_err(internal)?;
        state.movies.0.meta.lock().unwrap().clear();
    }
    state.movies.rescan();
    Ok(Json(json!({ "status": "scanning" })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_run_again_when_asked_during_a_run() {
        let job = Job::default();
        assert!(job.request());
        assert!(!job.request(), "already running");
        assert!(job.next_round());
        assert!(!job.request(), "asked again while running");
        assert!(job.next_round(), "so it runs once more");
        assert!(!job.next_round());
        assert!(!job.busy());
        assert!(job.request());
    }

    #[test]
    fn folders_must_be_absolute_and_exist() {
        assert!(checked_folder("relative/path").is_err());
        assert!(checked_folder("/tmp/../etc").is_err());
        assert!(checked_folder("/no/such/folder/here").is_err());
        assert_eq!(checked_folder("/tmp/").unwrap(), PathBuf::from("/tmp"));
    }

    #[test]
    fn lengths_and_marks() {
        assert_eq!(length(6720.0), "1 h 52 min");
        assert_eq!(length(2880.0), "48 min");
        let mut card = Card { kind: "movie", id: "a".into(), title: String::new(), meta: String::new(), overview: String::new(), poster: true, resume: None, completed: false, length: None };
        let progress = HashMap::from([("a".to_owned(), (600.0, Some(6000.0), false, 0))]);
        mark(&mut card, &progress);
        assert_eq!((card.resume, card.length.as_deref()), (Some(600.0), Some("1 h 40 min")));
    }
}
