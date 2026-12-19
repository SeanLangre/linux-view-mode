# Movies mode

Status: **step 1 implemented (2026-12-12)**: folders chosen on the TV, films and series from file names, optional TMDB details, mpv playback with resume and next episode. It was tested on the dev machine with generated videos: the endpoints with curl, playback in a real mpv (with video and audio switched off), and the screens in headless Chromium. **It has not been tried on the TV yet, and TMDB has not been tried with a real key.**

## What it does

Choose **Movies** on the first screen. There are no profiles: one resume list for the box, like SVT Play.

- **Settings** (in the Home menu): **+ Add a folder…** opens a folder browser (Home, `~/Videos`, `/mnt`, `/media`, `/run/media/<you>`, `/srv`); go into a folder and choose **Add this folder**. Enter on a folder in the list, then Enter again, removes it (the files stay). Also: the subtitle choice (each file's default, off, Swedish, English), **Scan the folders again**, and the TMDB key.
- **Home**: a menu (Films, Series, Search, Settings, Switch service), then **Continue watching** (unfinished films and episodes, and the next episode of a series whose last watched episode is finished), then **Recently added**.
- **Films**: every film, A–Z (`The` and `A` are ignored). **Series** → a series page: its description, then one row per season (season 0 is **Specials**).
- The focused card's title, year, rating and description show above the rows.
- **Enter** plays a film or episode from where you stopped. **R** plays from the start. **W** marks it watched (or clears it; on a series, all episodes). **U** scans the folders again. **/** searches films and series by name. **G** on a film or episode lists subtitles from OpenSubtitles (see below).

In the player (mpv's own keys, `config/mpv/input.conf`): **Space** pause, **← →** ±10 s, **↑ ↓** ±60 s, **9**/**0** volume, **M** mute, **C** subtitles, **Z**/**X** subtitles 0.1 s earlier/later (with Shift: 1 s; **B**: back to zero), **G** get subtitles, **A** audio track, **I** title and time, **N** next episode, **Esc**/**Q** stop. When an episode ends, the next one in the series starts by itself. The CouchTube window sends the same keys to mpv if it still has the keyboard (in case mpv's window did not take the focus).

## How files are understood

- Videos: `mkv mp4 m4v avi mov webm ts m2ts wmv mpg mpeg ogv flv divx`, at least 10 MB. Hidden folders, `Sample`, `Extras`, `Featurettes`, `Trailers` and similar folders, and files named `…sample` are left out. Symlinks are followed (each real folder once), up to 8 folders deep.
- **Episodes**: `S01E02`, `s1e2`, `S01.E02`, `S04 - E05`, `S04 Ep 05`, `s2 - 04`, `1x02` in the name; `Season 01 Episode 12`, `Season 1 E12`, `Säsong 1 Avsnitt 2` anywhere in the name; `01.04 - Title` (season.episode at the start, `00.04` is a special); or a file starting with a number (`03 - Title`, `03 Title`, `Ep. 03 - Title`, `Episode 3`, `E03`) inside a season folder, or in a folder where most videos start with a number (season 1 unless a season folder says otherwise; a file with a year, like `12 Angry Men (1957)`, stays a film). Season folders are `Season 2`, `Series 3`, `Staffel 1`, `Säsong 4`, `Book 1`, `S2`, also with the show's name in them (`Futurama Season 1`, `Futurama - S01`). The series name comes from the show's folder (the first folder above that is not a season folder), else from a season folder's name (`Futurama Season 1`), else from the text before `S01E02`. `Specials` is season 0, and so is a special named inside a season (`S04 Special02 Title`, `S04 SP02`, `S03SP2`). For `S01E01E02` the first number is used.
- Finally, any name with a standalone `S01`–`S99` is an episode of that season: the episode number is the first separate number after it (`S04 - 05`), else 0, and such files sort by name.
- **Films**: everything else. `The.Matrix.1999.1080p.BluRay.x264` becomes *The Matrix* (1999): dots and underscores become spaces (unless the name already has spaces, as in *Mr. Nobody*), `[tags]` go, and the name is cut at the year or the first release word (`1080p`, `BluRay`, `WEB-DL`, `x265`, …). A file without a year in a folder with one (`Alien (1979)/alien.mkv`) takes the folder's.
- **Pictures**, in this order: a picture next to the file (`<name>-poster.jpg`, `<name>.jpg`; for a film alone in its folder also `poster`, `folder`, `cover`; for a series `poster`/`folder`/`cover`/`show` in its folder; for an episode `<name>-thumb.jpg`), then TMDB's, then a frame grabbed with `ffmpeg` (7 minutes into a film, 2½ into an episode). Grabbed frames and TMDB pictures are kept in `<data>/movies-art/`.
- **Subtitles**: mpv loads the file's own tracks and subtitle files next to it (`Movie.srt`, `Movie.sv.srt`, `--sub-auto=fuzzy`). The setting picks the language (`--slang`) or turns them off.
- **Ids** are made from the path: renaming or moving a file makes it new (its resume point is lost).
- The folders are scanned when CouchTube starts, when a folder is added or removed, on **U**, and again in the background when a screen opens and the last scan is more than 10 minutes old.

## Subtitles: offset and OpenSubtitles

- **Offset**: changed with **Z**/**X**/**B** while playing and remembered for each file (`movie_sub_delay` table). New subtitles for a file start at zero again.
- **OpenSubtitles** needs an API key (opensubtitles.com/consumers): `OPENSUBTITLES_API_KEY`, and optionally `OPENSUBTITLES_USERNAME` and `OPENSUBTITLES_PASSWORD` for more downloads a day. They are read when CouchTube starts, from the environment or from `~/.config/subtitles_matcher/.env` (the file the `subtitles_matcher` tool uses; the search and ranking come from there too). Without a key nothing is sent.
- **G on a card** lists what there is, best first: made for this exact file (by hash), then frame rate, release name and popularity. Machine translations and other titles are left out. **Enter** downloads one.
- **G while playing** downloads the best one and shows it at once; **G** again tries the next. Every download counts against the day's limit, searching does not.
- The language is the one in the subtitle setting, or English. The file is saved as `<video>.<language>.srt` next to the video, so the folder must be writable. The first file it replaces is kept as `.srt.bak`.
- The video's hash, or its title, year and season/episode, are sent, and only when **G** is pressed.

## TMDB (optional)

With a key, films and series get TMDB's title, year, rating, description and poster, and episodes their names, descriptions and pictures. Get a free key at themoviedb.org → Settings → API (the **API key** or the **API read access token**; both work). Either type it on the settings screen (saved in the database), or set `COUCHTUBE_TMDB_KEY` (which then wins). `COUCHTUBE_TMDB_LANGUAGE` sets the language of the answers (default `en-US`, e.g. `sv-SE`).

Only the title and year parsed from each file name are sent, one request at a time. Answers are kept in the `movie_meta` table: a film is looked up once; one TMDB did not find is asked again after a week. **Look everything up again** on the settings screen forgets them all (after renaming files, or when a match was wrong). Without a key nothing is sent anywhere.

## Limits

- mpv opens its own fullscreen window above the kiosk. On KDE Wayland KWin may keep Firefox in front (see [`legacy-mpv.md`](legacy-mpv.md)): if so, add a window rule for mpv (force fullscreen, keep above, accept focus).
- No profiles: everyone shares one resume list.
- The phone remote's pause, seek, volume, mute, CC, next and stop work; it cannot choose what to play.
- Matching is by name only; a wrong TMDB match cannot be corrected one film at a time yet (rename the file, then **Look everything up again**).
- A file on a disk that is not mounted disappears from the lists at the next scan; its resume point comes back with it.

## API

| Method | Path | Returns |
|---|---|---|
| GET | `/api/movies/home`, `/api/movies/films`, `/api/movies/series` | `{title, description, sections:[{id, title, cards}], busy, folders}` |
| GET | `/api/movies/series/{id}` | a series: one section per season |
| GET | `/api/movies/search?q=` | one section of films and series |
| GET | `/api/movies/art/{id}` | the card's picture (local, TMDB or a grabbed frame), 404 if none |
| POST | `/api/movies/play` | `{id, start?}`; plays in mpv from the saved position unless `start` is given |
| POST | `/api/movies/command` | `{cmd, value?}`: `pause`, `seek`, `volume`, `mute`, `subtitles`, `sub_delay` (seconds to add, 0 resets), `get_subs`, `audio`, `info`, `next` while mpv plays |
| GET | `/api/movies/subs/{id}?lang=` | `{configured, language, candidates:[{file_id, release, downloads, exact, fps}]}` from OpenSubtitles |
| POST | `/api/movies/subs` | `{id, lang, file_id}`: downloads it; `{file, remaining, warning}` |
| POST | `/api/movies/watched` | `{id, watched}`; on a series, all its episodes |
| GET/PUT | `/api/movies/settings` | `{folders:[{path, exists}], tmdb, tmdb_error, language, subtitles, opensubtitles, films, series, episodes, busy}`; PUT `{tmdb_key?, subtitles?}` (`""` forgets the key / uses each file's default) |
| POST/DELETE | `/api/movies/folders` | `{path}`: an absolute, existing folder |
| GET | `/api/movies/browse?path=` | `{path, parent, folders:[{name, path}]}`; without `path`, the starting places |
| POST | `/api/movies/rescan` | `{details?}`: scan again; `details: true` also asks TMDB about everything again |

A card is `{kind, id, title, meta, overview, poster, resume, completed, length}`; `kind` is `movie`, `episode` or `series`. `busy` is true while the folders are scanned or titles looked up: the screens ask again every 3 s. `length` is known once a file has been played.

Code: `src/movies.rs` (routes, cards, pictures, background jobs), `src/movies_library.rs` (scan and name parsing), `src/movies_tmdb.rs`, `src/movies_subs.rs` (OpenSubtitles), `src/movies_db.rs` (tables `movie_folders`, `movie_progress`, `movie_sub_delay`, `movie_meta`); `frontend/src/MoviesHome.tsx`.

## Possible next steps

- Fix a wrong TMDB match by hand (search TMDB from the card).
- Profiles, if more than one person watches.
- Collections (film series), genres, sorting by year or date added.
- Phone remote: browse and start a film.
