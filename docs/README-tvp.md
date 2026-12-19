# TVP mode

Status: **implemented 2026-12-19**: three live channels of Polish public television. **Not tried on the TV yet.**

Choose **TV** on the first screen, then **TVP**: **TVP Info**, **TVP Polonia** and **TVP World** (in English), each with what is on now. **Enter** watches, **Esc** goes back, **U** refreshes. No account is needed.

In the player: **Space** pause (continues from now), **9**/**0** volume, **M** mute, **C** subtitles when the channel sends them, **I** title, **Esc**/**Q** stop. The phone remote's playback controls work too.

## Why only these three

TVP blocks most of its service outside Poland. Checked from Sweden on 2026-12-19, these were the only ones of its 46 live channels that gave a stream; the rest answered `GEOIP_FILTER_FAILED`. Some programmes can be watched abroad (Ranczo, for example) but TVP's on-demand servers only let pages on vod.tvp.pl load them, so they would need mpv or a proxy in the backend. They are left out.

## How it works

- **API**: `https://vod.tvp.pl/api/products`, the one vod.tvp.pl uses; undocumented, so it may change. `lives/programmes` is the guide (cached 1 min), `<id>/videos/playlist?videoType=LIVE` gives the streams (with a token, so never cached). TVP's address redirects to a CDN; the redirect only admits pages on vod.tvp.pl while the CDN admits any, so the backend follows it and the page gets the CDN's address. It expires after about 3 hours: the page then asks for a new one ("Reconnecting…"). `COUCHTUBE_TVP_URL` replaces the address.
- **Channels**: `CHANNELS` in `src/tvp.rs`. `lives?lang=pl&platform=BROWSER` lists every channel's id.
- **Player**: SVT Play's page, as `/svt.html?tvp=<id>`.

| Method | Path | Returns |
|---|---|---|
| GET | `/api/tvp/channels` | one section of channel cards, in SVT Play's shape; `?refresh=true` skips the cache |
| GET | `/api/tvp/video/{id}` | `{title, live, streams, error, code}` for the player page |
| POST | `/api/tvp/play` | `{channel}`; the page to show comes from `/api/status` |
