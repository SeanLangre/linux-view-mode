//! Movies mode's library (see `docs/README-movies.md`): walks the folders chosen on the settings
//! screen, and turns file and folder names into movies and series episodes. Pure file-system work:
//! nothing here touches the network or the database.
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub const VIDEO_EXTENSIONS: [&str; 14] = ["mkv", "mp4", "m4v", "avi", "mov", "webm", "ts", "m2ts", "wmv", "mpg", "mpeg", "ogv", "flv", "divx"];
const IMAGE_EXTENSIONS: [&str; 4] = ["jpg", "jpeg", "png", "webp"];
/// Folders that hold extras rather than the film or episodes themselves.
const SKIPPED_FOLDERS: [&str; 10] = ["sample", "samples", "extras", "featurettes", "behind the scenes", "deleted scenes", "trailers", "interviews", "shorts", "@eadir"];
/// Words that start the technical part of a release name (`Movie.2010.1080p.BluRay.x264`).
const RELEASE_WORDS: [&str; 34] = [
    "2160p", "1080p", "1080i", "720p", "576p", "480p", "4k", "uhd", "bluray", "blu-ray", "bdrip", "brrip", "bdremux", "remux", "webrip", "web-dl",
    "webdl", "web", "hdtv", "hdrip", "dvdrip", "dvdscr", "dvd", "x264", "x265", "h264", "h265", "hevc", "avc", "xvid", "10bit", "hdr", "proper", "repack",
];
/// Files smaller than this are left out (samples, broken downloads).
const MIN_SIZE: u64 = 10 * 1024 * 1024;
const MAX_DEPTH: usize = 8;
const MAX_FILES: usize = 50_000;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Movie,
    Episode { series: String, season: u32, episode: u32 },
}

/// One playable file.
#[derive(Clone, Debug)]
pub struct Item {
    /// Derived from the path: moving or renaming the file makes it a new item.
    pub id: String,
    pub path: PathBuf,
    pub kind: Kind,
    /// A movie's title, or an episode's own name (often empty).
    pub title: String,
    pub year: Option<u16>,
    /// The file's modification time (seconds), used for "Recently added".
    pub added: i64,
    /// A picture next to the file (`poster.jpg`, `<name>-poster.jpg`, `<name>-thumb.jpg`, …).
    pub art: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct Series {
    pub id: String,
    /// Grouping key: the name in lowercase letters and digits.
    pub key: String,
    pub name: String,
    pub year: Option<u16>,
    pub art: Option<PathBuf>,
    /// Item ids in season and episode order.
    pub episodes: Vec<String>,
    pub added: i64,
}

#[derive(Default, Debug)]
pub struct Library {
    pub items: HashMap<String, Item>,
    /// Movie ids, sorted by title.
    pub movies: Vec<String>,
    pub series: Vec<Series>,
}

impl Library {
    pub fn series_by_id(&self, id: &str) -> Option<&Series> {
        self.series.iter().find(|s| s.id == id)
    }
    pub fn series_of(&self, item: &Item) -> Option<&Series> {
        match &item.kind {
            Kind::Episode { series, .. } => self.series.iter().find(|s| &s.key == series),
            Kind::Movie => None,
        }
    }
    /// The episodes after this one in its series, in order (what plays next when it ends).
    pub fn after(&self, item: &Item) -> Vec<&Item> {
        let Some(series) = self.series_of(item) else { return vec![] };
        let at = series.episodes.iter().position(|id| *id == item.id);
        at.map(|at| series.episodes[at + 1..].iter().filter_map(|id| self.items.get(id)).collect()).unwrap_or_default()
    }
}

pub fn hash_id(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

pub fn is_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Walks every folder (symlinks followed, each real folder once) and builds the library.
pub fn scan(folders: &[PathBuf]) -> Library {
    let mut files: Vec<(PathBuf, i64, &Path)> = Vec::new();
    let mut seen = HashSet::new();
    for root in folders {
        walk(root, root, 0, &mut seen, &mut files);
    }
    let mut items = HashMap::new();
    let mut groups: HashMap<String, Series> = HashMap::new();
    let mut listings: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for (path, added, root) in files {
        let Some(parent) = path.parent() else { continue };
        let names = listings.entry(parent.to_path_buf()).or_insert_with(|| list_names(parent));
        let parsed = parse(&path, root, names);
        let id = hash_id(&path.to_string_lossy());
        let item = match parsed {
            Parsed::Movie { title, year } => {
                // A folder of its own: not the library root, and no other video beside it.
                let alone = parent != root && names.iter().filter(|n| is_video(Path::new(n.as_str()))).count() == 1;
                Item { id: id.clone(), art: movie_art(&path, names, alone), path, kind: Kind::Movie, title, year, added }
            }
            Parsed::Episode { series, year, season, episode, title, show_folder } => {
                let key = normalize(&series);
                let group = groups.entry(key.clone()).or_insert_with(|| Series {
                    id: hash_id(&format!("series:{key}")),
                    key: key.clone(),
                    name: series.clone(),
                    year,
                    art: None,
                    episodes: vec![],
                    added: 0,
                });
                if group.art.is_none()
                    && let Some(folder) = &show_folder
                {
                    group.art = folder_art(folder, &list_names(folder));
                }
                group.added = group.added.max(added);
                group.year = group.year.or(year);
                group.episodes.push(id.clone());
                Item { id: id.clone(), art: episode_art(&path, names), path, kind: Kind::Episode { series: key, season, episode }, title, year: None, added }
            }
        };
        items.insert(id, item);
    }
    let mut series: Vec<Series> = groups.into_values().collect();
    for group in &mut series {
        group.episodes.sort_by_key(|id| match &items[id].kind {
            Kind::Episode { season, episode, .. } => (*season, *episode, items[id].path.clone()),
            Kind::Movie => (0, 0, PathBuf::new()),
        });
    }
    series.sort_by_key(|s| sort_key(&s.name));
    let mut movies: Vec<&Item> = items.values().filter(|i| i.kind == Kind::Movie).collect();
    movies.sort_by_key(|i| (sort_key(&i.title), i.year));
    let movies = movies.into_iter().map(|i| i.id.clone()).collect();
    Library { items, movies, series }
}

fn walk<'a>(root: &'a Path, folder: &Path, depth: usize, seen: &mut HashSet<PathBuf>, files: &mut Vec<(PathBuf, i64, &'a Path)>) {
    if depth > MAX_DEPTH || files.len() >= MAX_FILES {
        return;
    }
    let Ok(real) = folder.canonicalize() else { return };
    if !seen.insert(real) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        tracing::warn!(folder=%folder.display(), "could not read a movie folder");
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        // `metadata` follows symlinks, so linked folders and files are included.
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.is_dir() {
            if !SKIPPED_FOLDERS.contains(&name.to_lowercase().as_str()) {
                walk(root, &path, depth + 1, seen, files);
            }
        } else if meta.is_file() && is_video(&path) && meta.len() >= MIN_SIZE && !is_sample(&path) {
            let added = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
            files.push((path, added, root));
            if files.len() >= MAX_FILES {
                tracing::warn!("the movie folders hold more than {MAX_FILES} videos; the rest are left out");
                return;
            }
        }
    }
}

fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn is_video(path: &Path) -> bool {
    VIDEO_EXTENSIONS.contains(&extension(path).as_str())
}

fn is_sample(path: &Path) -> bool {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    stem == "sample" || stem.split(|c: char| !c.is_alphanumeric()).rfind(|w| !w.is_empty()) == Some("sample")
}

fn list_names(folder: &Path) -> Vec<String> {
    std::fs::read_dir(folder).map(|e| e.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
}

/// The first existing picture among `candidates` (file stems), any image extension, any case.
fn find_image(folder: &Path, names: &[String], candidates: &[String]) -> Option<PathBuf> {
    candidates.iter().find_map(|wanted| {
        names.iter().find(|name| {
            let path = Path::new(name.as_str());
            IMAGE_EXTENSIONS.contains(&extension(path).as_str())
                && path.file_stem().is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case(wanted))
        })
    })
    .map(|name| folder.join(name))
}

fn movie_art(path: &Path, names: &[String], own_folder: bool) -> Option<PathBuf> {
    let folder = path.parent()?;
    let stem = path.file_stem()?.to_string_lossy();
    let mut candidates = vec![format!("{stem}-poster"), format!("{stem}.poster"), stem.to_string()];
    // `poster.jpg` only describes this film when the film has a folder of its own.
    if own_folder {
        candidates.extend(["poster", "folder", "cover", "movie", "default"].map(str::to_owned));
    }
    find_image(folder, names, &candidates)
}

fn episode_art(path: &Path, names: &[String]) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_string_lossy();
    find_image(path.parent()?, names, &[format!("{stem}-thumb"), stem.to_string()])
}

fn folder_art(folder: &Path, names: &[String]) -> Option<PathBuf> {
    find_image(folder, names, &["poster", "folder", "cover", "show"].map(str::to_owned))
}

#[derive(Debug, PartialEq)]
enum Parsed {
    Movie { title: String, year: Option<u16> },
    Episode { series: String, year: Option<u16>, season: u32, episode: u32, title: String, show_folder: Option<PathBuf> },
}

/// `names` are the file names in the file's folder (to tell a folder of numbered episodes from
/// a folder of films).
fn parse(path: &Path, root: &Path, names: &[String]) -> Parsed {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let name = tidy(&stem);
    // Folders between the library root and the file, nearest first.
    let folders: Vec<&Path> = path.ancestors().skip(1).take_while(|p| *p != root && p.starts_with(root)).collect();
    let season_folder = folders.first().and_then(|f| season_number(&folder_name(f)));
    let show_folder = folders.iter().find(|f| season_number(&folder_name(f)).is_none()).map(|f| f.to_path_buf());
    // `Futurama Season 1/…` with no show folder above it: the show's name is in the season folder.
    let show_name = match &show_folder {
        Some(folder) => tidy(&folder_name(folder)),
        None => folders.first().map(|f| show_part(&tidy(&folder_name(f)))).unwrap_or_default(),
    };
    let marker = special_marker(&name).or_else(|| episode_marker(&name)).or_else(|| worded_marker(&name)).or_else(|| dotted_marker(&stem)).or_else(|| season_marker(&name)).or_else(|| {
        // `Season 2/03 - Title.mkv`, or `Show/03 - Title.mkv` among other numbered files: the
        // episode from the leading number, the season from the folder (else 1).
        let (episode, end) = leading_episode(&name)?;
        let numbered_folder = !folders.is_empty() && numbered_videos(names) && title_and_year(&name).1.is_none();
        let season = season_folder.or(numbered_folder.then_some(1))?;
        Some((0, end, season, episode))
    });
    if let Some((start, end, season, episode)) = marker {
        let (from_folder, folder_year) = title_and_year(&show_name);
        let (from_file, file_year) = title_and_year(&name[..start]);
        let series = if from_folder.is_empty() { from_file } else { from_folder };
        let series = if series.is_empty() { "Unknown series".to_owned() } else { series };
        let title = cut_release(name[end..].trim_start_matches([' ', '-', '.', '_']), false);
        let title = title.trim_matches([' ', '-']).to_owned();
        return Parsed::Episode { series, year: folder_year.or(file_year), season, episode, title, show_folder };
    }
    let (title, year) = title_and_year(&name);
    // `Movie (2010)/movie.mkv`: a folder with a year knows better than a bare file name.
    if year.is_none()
        && let Some(folder) = folders.first()
        && let (folder_title, Some(folder_year)) = title_and_year(&tidy(&folder_name(folder)))
        && !folder_title.is_empty()
    {
        return Parsed::Movie { title: folder_title, year: Some(folder_year) };
    }
    Parsed::Movie { title: if title.is_empty() { stem } else { title }, year }
}

fn folder_name(folder: &Path) -> String {
    folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Dots and underscores become spaces (unless the name already has spaces: `Mr. Robot`), and
/// `[group]` tags go.
fn tidy(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut depth = 0;
    for c in name.chars() {
        match c {
            '[' => depth += 1,
            ']' if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            '_' => out.push(' '),
            '.' if !name.contains(' ') => out.push(' '),
            _ => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

const SEASON_WORDS: [&str; 7] = ["season", "series", "staffel", "säsong", "saison", "temporada", "book"];
const EPISODE_WORDS: [&str; 6] = ["episode", "ep", "e", "avsnitt", "folge", "episodio"];

/// The words of a name in lowercase, with their byte offsets.
fn tokens(name: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut start = None;
    for (at, c) in name.char_indices().chain(std::iter::once((name.len(), ' '))) {
        match (c.is_alphanumeric(), start) {
            (true, None) => start = Some(at),
            (false, Some(from)) => {
                out.push((from, name[from..at].to_lowercase()));
                start = None;
            }
            _ => {}
        }
    }
    out
}

/// Where the season part of a folder name starts (`Futurama - Season 1` → 11).
fn season_at(name: &str) -> Option<(usize, u32)> {
    let words = tokens(name);
    for (index, (at, word)) in words.iter().enumerate() {
        let number = |text: &str| (!text.is_empty() && text.len() <= 3 && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok()).flatten();
        if SEASON_WORDS.contains(&word.as_str())
            && let Some(n) = words.get(index + 1).and_then(|(_, next)| number(next))
        {
            return Some((*at, n));
        }
        if let Some(n) = word.strip_prefix('s').and_then(|rest| (rest.len() <= 2).then(|| number(rest)).flatten()) {
            return Some((*at, n));
        }
    }
    None
}

/// The show's name in a season folder's name (`Futurama Season 1` → `Futurama`).
fn show_part(name: &str) -> String {
    match season_at(name) {
        Some((at, _)) => name[..at].trim_matches(|c: char| !c.is_alphanumeric() && c != ')').trim().to_owned(),
        None => String::new(),
    }
}

/// `Ghost Adventures S04 Special02 Title`, `S04 Special 2`, `S04 SP02`: a special belongs to
/// season 0 (Specials), whichever season it was released with.
fn special_marker(name: &str) -> Option<(usize, usize, u32, u32)> {
    let words = tokens(name);
    for (index, (start, word)) in words.iter().enumerate() {
        // All in one word: `S03SP2`, `S03Special02`.
        if let Some(rest) = word.strip_prefix('s') {
            let season_len = digits_len(rest);
            let after = &rest[season_len..];
            let number = ["special", "sp"].iter().find_map(|w| after.strip_prefix(w)).filter(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()));
            if (1..=2).contains(&season_len)
                && let Some(Ok(episode)) = number.map(str::parse::<u32>)
            {
                return Some((*start, start + word.len(), 0, episode));
            }
        }
        if word.strip_prefix('s').filter(|d| (1..=2).contains(&d.len()) && d.bytes().all(|b| b.is_ascii_digit())).is_none() {
            continue;
        }
        let Some((at, next)) = words.get(index + 1) else { continue };
        let number = |text: &str| (!text.is_empty() && text.len() <= 3 && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse::<u32>().ok()).flatten();
        // `Special02` / `SP02` as one word, or `Special 2` as two.
        let joined = ["special", "sp"].iter().find_map(|w| next.strip_prefix(w).and_then(number)).map(|n| (n, at + next.len()));
        let separate = (next == "special" || next == "sp")
            .then(|| words.get(index + 2).and_then(|(at, n)| Some((number(n)?, at + n.len()))))
            .flatten();
        if let Some((episode, end)) = joined.or(separate) {
            return Some((*start, end, 0, episode));
        }
    }
    None
}

/// The catch-all: any standalone `S01`–`S99` makes a name an episode of that season. The episode
/// number is the first separate number after it (`S04 - 05`), else 0 (sorted by file name).
fn season_marker(name: &str) -> Option<(usize, usize, u32, u32)> {
    let words = tokens(name);
    let number = |text: &str| (!text.is_empty() && text.len() <= 3 && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse::<u32>().ok()).flatten();
    for (index, (start, word)) in words.iter().enumerate() {
        let Some(season) = word.strip_prefix('s').filter(|d| (1..=2).contains(&d.len())).and_then(number) else { continue };
        let end = start + word.len();
        return Some(match words.get(index + 1).and_then(|(at, w)| Some((number(w)?, at + w.len()))) {
            Some((episode, after)) => (*start, after, season, episode),
            None => (*start, end, season, 0),
        });
    }
    None
}

/// `The X-Files Season 01 Episode 12 - Fire`, `Säsong 1 Avsnitt 2`: `(start, end, season, episode)`.
fn worded_marker(name: &str) -> Option<(usize, usize, u32, u32)> {
    let words = tokens(name);
    let number = |text: &str| (!text.is_empty() && text.len() <= 3 && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse::<u32>().ok()).flatten();
    for index in 0..words.len() {
        let (start, word) = &words[index];
        if !SEASON_WORDS.contains(&word.as_str()) {
            continue;
        }
        let Some(season) = words.get(index + 1).and_then(|(_, w)| number(w)) else { continue };
        // `Episode 12`, `Ep 12`, or `E12` as one word.
        let episode = match words.get(index + 2) {
            Some((_, w)) if EPISODE_WORDS.contains(&w.as_str()) => words.get(index + 3).and_then(|(at, n)| Some((number(n)?, at + n.len()))),
            Some((at, w)) => w.strip_prefix('e').and_then(number).map(|n| (n, at + w.len())),
            None => None,
        };
        if let Some((episode, end)) = episode {
            return Some((*start, end, season, episode));
        }
    }
    None
}

/// `01.04 - Title` (season.episode at the start of the name).
fn dotted_marker(stem: &str) -> Option<(usize, usize, u32, u32)> {
    let season_len = digits_len(stem);
    let rest = stem.get(season_len..)?.strip_prefix('.')?;
    let episode_len = digits_len(rest);
    let end = season_len + 1 + episode_len;
    let boundary = stem[end..].chars().next().is_none_or(|c| !c.is_alphanumeric());
    ((1..=2).contains(&season_len) && (2..=3).contains(&episode_len) && boundary)
        .then(|| Some((0, end, stem[..season_len].parse().ok()?, rest[..episode_len].parse().ok()?)))
        .flatten()
}

fn digits_len(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_digit).count()
}

/// An episode number starting a name: 1-3 digits, then a separator (`03 - Title`, `03 Title`),
/// optionally after a word (`Ep. 03`, `Episode 3`, `E03`, `Avsnitt 3`). Returns the number and
/// where it ends.
fn leading_episode(name: &str) -> Option<(u32, usize)> {
    let lower = name.to_lowercase();
    let mut start = 0;
    for word in ["episode", "avsnitt", "folge", "ep", "e"] {
        if let Some(rest) = lower.strip_prefix(word) {
            let rest = rest.trim_start_matches(['.', ' ', '_', '-']);
            if rest.starts_with(|c: char| c.is_ascii_digit()) {
                start = lower.len() - rest.len();
                break;
            }
        }
    }
    let len = digits_len(&name[start..]);
    let end = start + len;
    let separated = name[end..].chars().next().is_none_or(|c| !c.is_alphanumeric());
    ((1..=3).contains(&len) && separated).then(|| Some((name[start..end].parse().ok()?, end))).flatten()
}

fn leading_number(name: &str) -> Option<u32> {
    leading_episode(name).map(|(number, _)| number)
}

/// A folder of episodes numbered without `S01E02`: at least two videos, and most of them start
/// with a number.
fn numbered_videos(names: &[String]) -> bool {
    let videos: Vec<&String> = names.iter().filter(|n| is_video(Path::new(n.as_str()))).collect();
    let numbered = videos.iter().filter(|n| leading_number(&tidy(n.rsplit_once('.').map_or(n.as_str(), |(stem, _)| stem))).is_some()).count();
    numbered >= 2 && numbered * 2 >= videos.len()
}

/// `Season 2`, `S02`, `Series 3`, `Staffel 1`, `Säsong 4`, `Futurama Season 1`, `Show - S01`,
/// `Specials` (season 0).
fn season_number(name: &str) -> Option<u32> {
    let lower = name.trim().to_lowercase();
    if lower == "specials" {
        return Some(0);
    }
    if let Some((_, n)) = season_at(name) {
        return Some(n);
    }
    for prefix in ["season", "series", "staffel", "säsong", "saison", "temporada", "s"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let rest = rest.trim_start_matches([' ', '.', '_', '-']);
            if !rest.is_empty() && rest.len() <= 3 && rest.bytes().all(|b| b.is_ascii_digit()) {
                return rest.parse().ok();
            }
        }
    }
    None
}

/// Finds `S01E02`, `s1e2`, `S01.E02` or `1x02`: `(start, end, season, episode)` in bytes.
/// For `S01E01E02` the first episode is used.
fn episode_marker(name: &str) -> Option<(usize, usize, u32, u32)> {
    let bytes = name.as_bytes();
    let digits = |from: usize, max: usize| {
        let len = bytes[from..].iter().take(max + 1).take_while(|b| b.is_ascii_digit()).count();
        (1..=max).contains(&len).then(|| (std::str::from_utf8(&bytes[from..from + len]).ok().and_then(|d| d.parse::<u32>().ok()), from + len))
    };
    let boundary = |at: usize| at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
    for start in 0..bytes.len() {
        if !boundary(start) {
            continue;
        }
        if matches!(bytes[start], b'S' | b's')
            && let Some((Some(season), mut at)) = digits(start + 1, 2)
        {
            if at < bytes.len() && matches!(bytes[at], b'.' | b' ' | b'_' | b'-') {
                at += 1;
            }
            if at < bytes.len()
                && matches!(bytes[at], b'E' | b'e')
                && let Some((Some(episode), mut end)) = digits(at + 1, 3)
            {
                // A second episode in the same file: `S01E01E02` or `S01E01-E02`.
                while end < bytes.len() && (matches!(bytes[end], b'E' | b'e' | b'-') && end + 1 < bytes.len()) {
                    let next = if bytes[end] == b'-' && matches!(bytes.get(end + 1), Some(b'E' | b'e')) { end + 2 } else if bytes[end] == b'-' { break } else { end + 1 };
                    match digits(next, 3) {
                        Some((Some(_), after)) => end = after,
                        _ => break,
                    }
                }
                return Some((start, end, season, episode));
            }
        }
        // Looser: `S04 - E05`, `S04 Ep 05`, `S04 Episode 5`, `s2 - 04`.
        if matches!(bytes[start], b'S' | b's')
            && let Some((Some(season), at)) = digits(start + 1, 2)
            && at < bytes.len()
            && !bytes[at].is_ascii_alphanumeric()
        {
            let skip = |mut p: usize| {
                while p < bytes.len() && matches!(bytes[p], b'.' | b' ' | b'_' | b'-') {
                    p += 1;
                }
                p
            };
            let mut p = skip(at);
            let rest = name[p..].to_ascii_lowercase();
            if let Some(word) = ["episode", "ep", "e"].into_iter().find(|w| {
                rest.starts_with(w) && rest[w.len()..].starts_with(|c: char| c.is_ascii_digit() || matches!(c, '.' | ' ' | '_' | '-'))
            }) {
                p = skip(p + word.len());
            }
            if p - at <= 12
                && let Some((Some(episode), end)) = digits(p, 3)
                && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
            {
                return Some((start, end, season, episode));
            }
        }
        if let Some((Some(season), at)) = digits(start, 2)
            && at < bytes.len()
            && matches!(bytes[at], b'x' | b'X')
            && let Some((Some(episode), end)) = digits(at + 1, 3)
            && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
        {
            return Some((start, end, season, episode));
        }
    }
    None
}

/// Cuts a name at its first release word (`1080p`, `BluRay`, …). A title's first word is never
/// cut (`Web Therapy`); an episode's own name may be nothing but release words.
fn cut_release(name: &str, keep_first: bool) -> String {
    let mut end = name.len();
    let mut offset = 0;
    for (index, word) in name.split(' ').enumerate() {
        let lower = word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        if (index > 0 || !keep_first) && RELEASE_WORDS.contains(&lower.as_str()) {
            end = offset;
            break;
        }
        offset += word.len() + 1;
    }
    name[..end.min(name.len())].trim().to_owned()
}

/// `The Matrix 1999 1080p` → (`The Matrix`, 1999); `2001 A Space Odyssey (1968)` → (`2001 A Space
/// Odyssey`, 1968). A year that is the whole name (`1917`) is the title.
fn title_and_year(name: &str) -> (String, Option<u16>) {
    let name = cut_release(name, true);
    let bytes = name.as_bytes();
    let mut found = None;
    for start in 1..bytes.len().saturating_sub(3) {
        let candidate = &name.get(start..start + 4).unwrap_or_default();
        let before = bytes[start - 1];
        let after = bytes.get(start + 4).copied();
        if candidate.bytes().all(|b| b.is_ascii_digit())
            && !before.is_ascii_alphanumeric()
            && after.is_none_or(|b| !b.is_ascii_alphanumeric())
            && let Ok(year) = candidate.parse::<u16>()
            && (1900..=2099).contains(&year)
        {
            found = Some((start, year));
        }
    }
    match found {
        Some((start, year)) => {
            let title = name[..start].trim_end_matches(|c: char| c == '(' || c == '-' || c == ' ' || c == ',').trim().to_owned();
            if title.is_empty() { (name.trim().to_owned(), None) } else { (title, Some(year)) }
        }
        None => (name.trim_matches([' ', '-']).to_owned(), None),
    }
}

/// Lowercase letters and digits only: `Mr. Robot` and `mr robot` are the same series.
pub fn normalize(name: &str) -> String {
    name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Sorts `The Matrix` under M.
pub fn sort_key(title: &str) -> String {
    let lower = title.to_lowercase();
    let stripped = ["the ", "a ", "an "].iter().find_map(|a| lower.strip_prefix(a)).unwrap_or(&lower);
    stripped.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_test(path: &Path, root: &Path) -> Parsed {
        parse(path, root, &[])
    }

    fn movie(title: &str, year: Option<u16>) -> Parsed {
        Parsed::Movie { title: title.into(), year }
    }

    #[test]
    fn movie_names_lose_their_release_details() {
        let root = Path::new("/m");
        assert_eq!(parse_test(Path::new("/m/The.Matrix.1999.1080p.BluRay.x264-GRP.mkv"), root), movie("The Matrix", Some(1999)));
        assert_eq!(parse_test(Path::new("/m/2001 A Space Odyssey (1968).mkv"), root), movie("2001 A Space Odyssey", Some(1968)));
        assert_eq!(parse_test(Path::new("/m/1917.mkv"), root), movie("1917", None));
        assert_eq!(parse_test(Path::new("/m/Blade_Runner_2049_(2017)_[RARBG].mp4"), root), movie("Blade Runner 2049", Some(2017)));
        assert_eq!(parse_test(Path::new("/m/Mr. Nobody.avi"), root), movie("Mr. Nobody", None));
        assert_eq!(parse_test(Path::new("/m/Heat 2160p.mkv"), root), movie("Heat", None));
        // The film's own folder has the year the file name lacks.
        assert_eq!(parse_test(Path::new("/m/Alien (1979)/alien.mkv"), root), movie("Alien", Some(1979)));
    }

    #[test]
    fn episodes_are_found_in_names_and_season_folders() {
        let root = Path::new("/tv");
        let episode = |series: &str, year, season, episode, title: &str, folder: Option<&str>| Parsed::Episode {
            series: series.into(), year, season, episode, title: title.into(), show_folder: folder.map(PathBuf::from),
        };
        assert_eq!(
            parse_test(Path::new("/tv/Breaking.Bad.S01E02.720p.HDTV.mkv"), root),
            episode("Breaking Bad", None, 1, 2, "", None)
        );
        assert_eq!(
            parse_test(Path::new("/tv/The Wire (2002)/Season 1/The Wire - S01E03 - The Buys.mkv"), root),
            episode("The Wire", Some(2002), 1, 3, "The Buys", Some("/tv/The Wire (2002)"))
        );
        assert_eq!(
            parse_test(Path::new("/tv/Fargo/Season 2/04 - Fear and Trembling.mkv"), root),
            episode("Fargo", None, 2, 4, "Fear and Trembling", Some("/tv/Fargo"))
        );
        assert_eq!(parse_test(Path::new("/tv/Show/show.3x07.mkv"), root), episode("Show", None, 3, 7, "", Some("/tv/Show")));
        assert_eq!(parse_test(Path::new("/tv/Show/Show.S02E01E02.mkv"), root), episode("Show", None, 2, 1, "", Some("/tv/Show")));
        // Specials are season 0.
        assert_eq!(parse_test(Path::new("/tv/Show/Specials/Show S00E01.mkv"), root), episode("Show", None, 0, 1, "", Some("/tv/Show")));
    }

    #[test]
    fn dotted_and_numbered_episodes_and_named_season_folders() {
        let root = Path::new("/tv");
        let episode = |series: &str, season, episode, title: &str, folder: Option<&str>| Parsed::Episode {
            series: series.into(), year: None, season, episode, title: title.into(), show_folder: folder.map(PathBuf::from),
        };
        assert_eq!(
            parse_test(Path::new("/tv/Futurama/01.04 - Love's Labours Lost In Space.mkv"), root),
            episode("Futurama", 1, 4, "Love's Labours Lost In Space", Some("/tv/Futurama"))
        );
        assert_eq!(
            parse_test(Path::new("/tv/Futurama/00.04 - Futurama Live Post-Show.mkv"), root),
            episode("Futurama", 0, 4, "Futurama Live Post-Show", Some("/tv/Futurama"))
        );
        let names: Vec<String> = ["01 - Candy Monster.mkv", "02 - Dating.mkv", "poster.jpg"].map(str::to_owned).to_vec();
        assert_eq!(
            parse(Path::new("/tv/Bravest Warriors/01 - Candy Monster.mkv"), root, &names),
            episode("Bravest Warriors", 1, 1, "Candy Monster", Some("/tv/Bravest Warriors"))
        );
        let names: Vec<String> = ["01 Dating.mkv", "02 Trapped.mkv"].map(str::to_owned).to_vec();
        assert_eq!(parse(Path::new("/tv/Show Season 2/01 Dating.mkv"), root, &names), episode("Show", 2, 1, "Dating", None));
        assert_eq!(
            parse_test(Path::new("/tv/Futurama/Futurama - S03/03 - Title.mkv"), root),
            episode("Futurama", 3, 3, "Title", Some("/tv/Futurama"))
        );
        let names: Vec<String> = ["Ep. 06 - Imprisoned.mkv", "Ep. 07 - Winter Solstice Part 1.mkv"].map(str::to_owned).to_vec();
        assert_eq!(
            parse(Path::new("/tv/Avatar/Book 1/Ep. 06 - Imprisoned.mkv"), root, &names),
            episode("Avatar", 1, 6, "Imprisoned", Some("/tv/Avatar"))
        );
        assert_eq!(parse_test(Path::new("/tv/Show/Season 1/Episode 3.mkv"), root), episode("Show", 1, 3, "", Some("/tv/Show")));
        assert_eq!(
            parse_test(Path::new("/tv/The X-Files/The X-Files Season 01 Episode 12 - Fire.mkv"), root),
            episode("The X-Files", 1, 12, "Fire", Some("/tv/The X-Files"))
        );
        assert_eq!(parse_test(Path::new("/tv/Bron Säsong 2 Avsnitt 3.mkv"), root), episode("Bron", 2, 3, "", None));
        assert_eq!(
            parse_test(Path::new("/tv/Mob Psycho 100/mob psycho 100 s2 - 04.mkv"), root),
            episode("Mob Psycho 100", 2, 4, "", Some("/tv/Mob Psycho 100"))
        );
        assert_eq!(parse_test(Path::new("/tv/mob psycho 100 s2 - 04 [1080p].mkv"), root), episode("mob psycho 100", 2, 4, "", None));
        assert_eq!(
            parse_test(Path::new("/tv/Ghost Adventures/Season 4/Ghost Adventures S04 Special02 Scariest Moments.mkv"), root),
            episode("Ghost Adventures", 0, 2, "Scariest Moments", Some("/tv/Ghost Adventures"))
        );
        assert_eq!(special_marker("Show S04 Special 3"), Some((5, 18, 0, 3)));
        assert_eq!(
            parse_test(Path::new("/tv/Ghost Adventures/Ghost Adventures S04 Lockdown Edition.mkv"), root),
            episode("Ghost Adventures", 4, 0, "Lockdown Edition", Some("/tv/Ghost Adventures"))
        );
        assert_eq!(season_marker("Show S2 - 04 Title"), Some((5, 12, 2, 4)));
        assert_eq!(season_marker("Show S04 720p"), Some((5, 8, 4, 0)));
        assert_eq!(season_marker("Lost Souls"), None);
        assert_eq!(special_marker("Show S04 SP01 x"), Some((5, 13, 0, 1)));
        assert_eq!(
            parse_test(Path::new("/tv/Ghost Adventures/Ghost Adventures S03SP2 Trans-Allegheny LIVE Pt 2.mkv"), root),
            episode("Ghost Adventures", 0, 2, "Trans-Allegheny LIVE Pt 2", Some("/tv/Ghost Adventures"))
        );
        assert_eq!(special_marker("Show S03Special02"), Some((5, 17, 0, 2)));
        assert_eq!(special_marker("Show S04E02 Special Guests"), None);
        assert_eq!(worded_marker("Season 1 E04 x"), Some((0, 12, 1, 4)));
        assert_eq!(worded_marker("Series 7 of Taskmaster"), None);
        assert_eq!(leading_episode("E03 Title"), Some((3, 3)));
        assert_eq!(leading_episode("Eden"), None);
        assert_eq!(leading_episode("Episodes"), None);
        // Films that start with a number stay films.
        let films: Vec<String> = ["12 Angry Men (1957).mkv", "21 Jump Street (2012).mkv", "Heat.mkv"].map(str::to_owned).to_vec();
        assert_eq!(parse(Path::new("/m/Films/12 Angry Men (1957).mkv"), Path::new("/m"), &films), movie("12 Angry Men", Some(1957)));
        assert_eq!(parse(Path::new("/m/300.mkv"), Path::new("/m"), &films), movie("300", None));
        assert_eq!(parse_test(Path::new("/m/Movie 2.0.mkv"), Path::new("/m")), movie("Movie 2.0", None));
    }

    #[test]
    fn markers_need_word_boundaries() {
        assert_eq!(episode_marker("Glass S01E02"), Some((6, 12, 1, 2)));
        assert_eq!(episode_marker("1x02 Pilot"), Some((0, 4, 1, 2)));
        assert_eq!(episode_marker("Mass Effect"), None);
        assert_eq!(episode_marker("mob psycho 100 s2 - 04"), Some((15, 22, 2, 4)));
        assert_eq!(episode_marker("Ghost Adventures S04 - E05 - Title"), Some((17, 26, 4, 5)));
        assert_eq!(episode_marker("Ghost Adventures S04 Ep05"), Some((17, 25, 4, 5)));
        assert_eq!(episode_marker("Ghost Adventures S04 Episode 5"), Some((17, 30, 4, 5)));
        assert_eq!(episode_marker("Show S2 720p"), None);
        assert_eq!(episode_marker("Show S2 - 2019"), None);
        assert_eq!(episode_marker("Movie 1920x1080"), None);
        assert_eq!(episode_marker("Tess01E02"), None);
        assert_eq!(season_number("Season 03"), Some(3));
        assert_eq!(season_number("S1"), Some(1));
        assert_eq!(season_number("Säsong 2"), Some(2));
        assert_eq!(season_number("Sherlock"), None);
    }

    #[test]
    fn ids_sorting_and_samples() {
        let id = hash_id("/m/a.mkv");
        assert!(is_id(&id) && id != hash_id("/m/b.mkv"));
        assert!(!is_id("../etc/passwd") && !is_id("ABCDEF0123456789"));
        assert_eq!(sort_key("The Matrix"), "matrix");
        assert_eq!(normalize("Mr. Robot"), normalize("mr robot"));
        assert!(is_sample(Path::new("/m/Movie-sample.mkv")) && is_sample(Path::new("/m/sample.mkv")));
        assert!(!is_sample(Path::new("/m/Free Samples.mkv")));
    }

    #[test]
    fn scans_folders_into_movies_and_series() {
        let root = std::env::temp_dir().join(format!("ct-movies-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let big = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::File::create(path).unwrap().set_len(MIN_SIZE).unwrap();
        };
        big(&root.join("Alien (1979)/Alien.1979.mkv"));
        std::fs::write(root.join("Alien (1979)/poster.jpg"), b"x").unwrap();
        big(&root.join("Alien (1979)/Sample/alien-sample.mkv"));
        big(&root.join("Heat.1995.mkv"));
        std::fs::write(root.join("poster.jpg"), b"x").unwrap();
        std::fs::write(root.join("tiny.mkv"), b"x").unwrap();
        big(&root.join("Fargo/Season 1/Fargo S01E02.mkv"));
        big(&root.join("Fargo/Season 1/Fargo S01E01.mkv"));
        big(&root.join("Fargo/Season 2/Fargo S02E01.mkv"));
        std::fs::write(root.join("Fargo/folder.png"), b"x").unwrap();
        big(&root.join(".hidden/Secret.mkv"));
        let library = scan(std::slice::from_ref(&root));
        let titles: Vec<_> = library.movies.iter().map(|id| library.items[id].title.as_str()).collect();
        assert_eq!(titles, ["Alien", "Heat"]);
        let alien = &library.items[&library.movies[0]];
        assert_eq!(alien.art.as_deref(), Some(root.join("Alien (1979)/poster.jpg").as_path()));
        // A poster in the library root is not Heat's.
        assert_eq!(library.items[&library.movies[1]].art, None);
        assert_eq!(library.series.len(), 1);
        let fargo = &library.series[0];
        assert_eq!((fargo.name.as_str(), fargo.art.as_deref()), ("Fargo", Some(root.join("Fargo/folder.png").as_path())));
        let order: Vec<_> = fargo.episodes.iter().map(|id| library.items[id].kind.clone()).collect();
        assert_eq!(order[0], Kind::Episode { series: "fargo".into(), season: 1, episode: 1 });
        assert_eq!(order[2], Kind::Episode { series: "fargo".into(), season: 2, episode: 1 });
        let first = &library.items[&fargo.episodes[0]];
        assert_eq!(library.after(first).len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }
}
