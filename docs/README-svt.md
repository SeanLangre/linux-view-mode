# SVT Play mode

Status: **step 1 implemented (2026-12-11)**: browsing, search, live channels and playback with resume. It was tested against the real SVT Play from this machine (in Sweden): the endpoints with curl, playback of a programme and a live channel in headless Firefox (position reports advanced in real time), and the screens in headless Chromium. **It has not been tried on the TV yet.**

## What it does

Choose **TV** on the first screen, then **SVT Play**. There are no SVT profiles: it opens straight on Home.

- **Home**: a menu (Live channels, Categories, Search, Switch service), then **Continue watching** (kept on this box), then **Local news · Göteborg** (the newest broadcasts of Lokala Nyheter Väst), then SVT's own rows (Vi rekommenderar, Nytt på Play, Populärt, …).
- **Live channels**: SVT 1, SVT 2, SVT Barn, Kunskapskanalen and SVT 24, each with what is on now.
- **Categories** → a category's rows. **Search** (`/`) finds programmes.
- A series opens its page: description, then one row per season (and SVT's extras).
- **Enter** on a video plays it in the CouchTube window, from where you stopped. **R** plays it from the start. **U** refreshes.

In the player: **Space** pause, **← →** ±10 s, **↑ ↓** ±60 s, **9**/**0** volume, **M** mute, **C** subtitles (Swedish; on live channels too, when SVT sends them; the choice is remembered for the next programme or channel), **I** title and timeline, **Esc**/**Q** stop. Live channels cannot seek; pausing one and pressing Space again continues from now.

## How it works

- **Catalogue**: SVT's public GraphQL API (`https://api.svt.se/contento/graphql`), the one svtplay.se uses. No key or account. Queries are in `src/svt.rs`; answers are cached in memory (pages 10 min, channels 1 min). It is undocumented: if the screens say "could not reach SVT Play", read the backend log; a schema change means updating the queries.
- **Location**: Göteborg, set by `LOCATION` and `LOCAL_NEWS` (the programme id) in `src/svt.rs`. It only chooses the local news row: SVT keeps its own region setting for signed-in accounts, and its API lists no regional versions of the live channels.
- **Streams**: `https://api.svt.se/video/<id>` lists the stream addresses. The backend passes the HLS ones to the player page in this order: H.264 (`hls-cmaf-avc`, `hls-ts-avc`, `hls`) first, the HEVC sets last.
- **Player**: `/svt.html` (`frontend/svt.html`, `frontend/src/svtPlayer.ts`) plays with hls.js and reports to `/api/player/report` like the YouTube and Twitch pages, so the phone remote's pause, seek, volume, mute and subtitles work. There is no mpv fallback.
- **Resume**: `svt_progress` in the SQLite database (one list for the box, newest 500 kept). Saved every 5 s and on stop.

## Limits

- Most programmes are **only available in Sweden**. Elsewhere the player says so (SVT gives no stream).
- Programmes with DRM are refused with a message (none seen yet; SVT marks them `drmCopyProtection`).
- Upcoming episodes appear in rows before they air; playing one says SVT has no stream yet.
- No SVT account features (Min lista, SVT's own history).
- Phone remote: playback controls work; "play a link" does not support SVT yet.

## API

| Method | Path | Returns |
|---|---|---|
| GET | `/api/svt/start` | `{title, description, sections:[{id, title, cards}]}`; Continue watching first, then the local news |
| GET | `/api/svt/channels`, `/api/svt/categories` | the same shape, one section |
| GET | `/api/svt/category/{id}`, `/api/svt/title/{id}` | a category's rows, a programme's seasons |
| GET | `/api/svt/search?q=` | one section of results |
| GET | `/api/svt/video/{id}` | `{title, live, duration, streams, error, code}` for the player page; `{id}` may be a channel (`ch-svt1`) |
| POST | `/api/svt/play` | `{video, start?, title?, art?}` or `{channel}`; the page to show comes from `/api/status` |

All GETs take `?refresh=true`. A card is `{kind, id, title, meta, art, length, live, resume, completed}`; `kind` is `video`, `title`, `category` or `channel`.

## Possible next steps

- SVT profiles (separate resume lists), if more than one person watches.
- Load more on long rows (rows are capped at 24 cards).
- Phone remote: play an svtplay.se link.
