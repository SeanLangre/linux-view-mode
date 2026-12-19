// The SVT Play and TVP player page (`/svt.html`): plays one SVT video, or a live channel of either
// (`?tvp=<id>` for TVP, whose streams come from `/api/tvp/video/<id>`), with hls.js and
// mirrors what the YouTube page does. The backend gets position, duration and pause state from
// here and sends back the same commands the phone remote and keyboard use. The streams come from
// `/api/svt/video/<id>`, tried in the backend's order (H.264 first) until one plays.
import Hls, { ErrorTypes, Events, type ErrorData } from 'hls.js'

type Playable = { title: string; live: boolean; duration: number | null; streams: string[]; error: string | null; code: number | null }

const params = new URLSearchParams(location.search)
const videoId = /^[A-Za-z0-9_-]{3,40}$/.test(params.get('v') ?? '') ? params.get('v')! : ''
const channel = /^ch-[a-z0-9-]{1,37}$/.test(params.get('c') ?? '') ? params.get('c')! : ''
const tvp = /^[0-9]{1,12}$/.test(params.get('tvp') ?? '') ? params.get('tvp')! : ''
const service = tvp ? 'TVP' : 'SVT Play'
const startAt = Math.max(0, Math.floor(Number(params.get('t')) || 0))
const session = Number(params.get('s'))

// What the backend is told when the page gives up (see `svt_error` and `tvp_error` in src/player.rs).
const SCRIPT_FAILED = -1
const NO_DECODER = -5
const UNKNOWN = -8

const video = document.getElementById('video') as HTMLVideoElement
let hls: Hls | null = null
let title = ''
let live = Boolean(channel || tvp)
let ready = false
let finished = false
// Subtitles stay as you last left them (C), for programmes and live channels alike.
const SUBTITLES_KEY = tvp ? 'couchtube.tvp.subtitles' : 'couchtube.svt.subtitles'
let captions = localStorage.getItem(SUBTITLES_KEY) === 'on'
// TVP's stream addresses expire after about three hours: a channel that breaks gets new ones.
const RECONNECT_TRIES = 6
const RECONNECT_WAIT_MS = 3000
let reconnects = 0
let osdTimer = 0
let barTimer = 0

function show(text: string, ms = 2500, badge = false) {
  const osd = document.getElementById('osd')!
  osd.replaceChildren()
  if (badge) {
    const mark = document.createElement('span')
    mark.id = 'live'
    mark.textContent = 'LIVE'
    osd.appendChild(mark)
  }
  osd.appendChild(document.createTextNode(text))
  osd.classList.add('on')
  window.clearTimeout(osdTimer)
  osdTimer = window.setTimeout(() => osd.classList.remove('on'), ms)
}

function wait(text: string | null) {
  const element = document.getElementById('wait')!
  element.textContent = text ?? ''
  element.classList.toggle('off', text === null)
}

function clock(seconds: number) {
  seconds = Math.max(0, Math.floor(seconds || 0))
  const h = Math.floor(seconds / 3600), m = Math.floor((seconds % 3600) / 60), s = seconds % 60
  const pad = (n: number) => String(n).padStart(2, '0')
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${m}:${pad(s)}`
}

const length = () => (!live && Number.isFinite(video.duration) && video.duration > 0 ? video.duration : NaN)

function showBar(ms = 3000) {
  document.getElementById('bar')!.classList.add('on')
  window.clearTimeout(barTimer)
  barTimer = window.setTimeout(() => { if (!video.paused) document.getElementById('bar')!.classList.remove('on') }, ms)
}

function drawTimeline() {
  if (!ready) return
  const total = length()
  const share = total > 0 ? Math.min(100, Math.max(0, (video.currentTime / total) * 100)) : live ? 100 : 0
  document.getElementById('fill')!.style.width = `${share}%`
  document.getElementById('now')!.textContent = live ? title : clock(video.currentTime)
  document.getElementById('total')!.textContent = total > 0 ? clock(total) : 'Live'
}

function snapshot() {
  if (!ready) return {}
  const total = length()
  return {
    // The backend treats the first position as "it started", so only send one once playing.
    position: video.currentTime > 0 || !video.paused ? video.currentTime : undefined,
    duration: total > 0 ? total : undefined,
    paused: video.paused,
    title: title || undefined,
  }
}

async function report(extra: Record<string, unknown> = {}) {
  try {
    const res = await fetch('/api/player/report', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session, ...snapshot(), ...extra }),
    })
    if (!res.ok) return
    const body = await res.json() as { commands?: unknown[] }
    for (const command of body.commands ?? []) run(command)
  } catch { /* the backend is gone or restarting */ }
}

function finish(outcome: 'eof' | 'quit' | 'error', code?: number) {
  if (finished) return
  finished = true
  hls?.destroy()
  void report({ outcome, ...(code === undefined ? {} : { code }) })
}

// The commands are mpv's, as sent by the remote: ["cycle","pause"], ["seek",10], ["add","volume",2].
function run(command: unknown) {
  if (!ready || !Array.isArray(command)) return
  const [name, a, b] = command as [unknown, unknown, unknown]
  if (name === 'cycle' && a === 'pause') togglePause()
  else if (name === 'cycle' && a === 'mute') { video.muted = !video.muted; show(video.muted ? 'Muted' : 'Mute off', 1200) }
  else if (name === 'cycle' && a === 'sub') toggleCaptions()
  else if (name === 'seek' && typeof a === 'number') {
    if (live) return
    const total = length()
    const target = Math.max(0, video.currentTime + a)
    video.currentTime = total > 0 ? Math.min(target, Math.max(0, total - 1)) : target
    show(`${a > 0 ? '+' : '−'}${Math.abs(a)} s · ${clock(target)}`, 1500)
    drawTimeline()
    showBar()
  } else if (name === 'add' && a === 'volume' && typeof b === 'number') {
    // mpv's volume is 0-100; the video element's is 0-1.
    video.volume = Math.min(1, Math.max(0, video.volume + b / 100))
    if (video.volume > 0) video.muted = false
    show(`Volume ${Math.round(video.volume * 100)}`, 1200)
  }
}

function togglePause() {
  if (live && video.paused) {
    // A paused live channel continues from now, not from where it stopped.
    const end = video.seekable.length ? video.seekable.end(video.seekable.length - 1) : NaN
    if (Number.isFinite(end)) video.currentTime = Math.max(0, end - 10)
  }
  if (video.paused) { void video.play(); show('Playing', 1200); showBar() }
  else { video.pause(); show('Paused', 1200); showBar(600000) }
}

function toggleCaptions() {
  if (!hls || hls.subtitleTracks.length === 0) { show('No subtitles'); return }
  captions = !captions
  localStorage.setItem(SUBTITLES_KEY, captions ? 'on' : 'off')
  const track = applyCaptions(hls)
  show(captions ? `Subtitles: ${track?.name || track?.lang || 'on'}` : 'Subtitles off', 1500)
}

/** Shows or hides subtitles as `captions` says; on means the full track, not the forced one. */
function applyCaptions(player: Hls) {
  const tracks = player.subtitleTracks
  const index = Math.max(0, tracks.findIndex((t) => !t.forced))
  player.subtitleDisplay = captions
  player.subtitleTrack = captions && tracks.length > 0 ? index : -1
  return tracks[index]
}

// A key wakes the TV if the keyboard had been idle (the backend decides; see src/cec.rs).
let lastActivity = 0
document.addEventListener('keydown', () => {
  if (Date.now() - lastActivity < 60_000) return
  lastActivity = Date.now()
  void fetch('/api/system/wake', { method: 'POST' }).catch(() => {})
}, true)

document.addEventListener('keydown', (event) => {
  if (event.ctrlKey || event.altKey || event.metaKey) return
  const key = event.key
  const handled = ['Escape', 'q', ' ', 'MediaPlayPause', 'ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', '9', '0', 'm', 'i', 'c'].includes(key)
  if (!handled) return
  event.preventDefault()
  if (key === 'Escape' || key === 'q') finish('quit')
  else if (key === ' ' || key === 'MediaPlayPause') { if (ready) togglePause() }
  else if (key === 'ArrowLeft') run(['seek', -10])
  else if (key === 'ArrowRight') run(['seek', 10])
  else if (key === 'ArrowUp') run(['seek', 60])
  else if (key === 'ArrowDown') run(['seek', -60])
  else if (key === '9') run(['add', 'volume', -2])
  else if (key === '0') run(['add', 'volume', 2])
  else if (key === 'm') run(['cycle', 'mute'])
  else if (key === 'c') run(['cycle', 'sub'])
  else if (key === 'i' && ready) { show(title, 4000, live); drawTimeline(); showBar(4000) }
})

/** Asks for the channel's streams again after it broke while playing. */
function reconnect() {
  hls?.destroy()
  hls = null
  if (++reconnects > RECONNECT_TRIES) { finish('error', SCRIPT_FAILED); return }
  show('Reconnecting…', RECONNECT_WAIT_MS)
  window.setTimeout(() => {
    if (finished) return
    fetch(`/api/tvp/video/${tvp}`).then((res) => res.ok ? res.json() as Promise<Playable> : Promise.reject(new Error(String(res.status))))
      .then((playable) => attach(playable.streams, 0), reconnect)
  }, RECONNECT_WAIT_MS)
}

/** Plays `streams[index]`; on a fatal error tries the next one. */
function attach(streams: string[], index: number) {
  if (finished) return
  if (index >= streams.length) {
    if (tvp && ready) reconnect()
    else finish('error', NO_DECODER)
    return
  }
  hls?.destroy()
  let recovered = false
  const player = new Hls({
    startPosition: live ? -1 : startAt, enableWebVTT: true, renderTextTracksNatively: true,
    // With subtitles on, hls.js picks the Swedish (TVP: Polish) track itself as soon as the stream lists it.
    ...(captions ? { subtitlePreference: { lang: tvp ? 'pl' : 'sv', forced: false } } : {}),
  })
  hls = player
  player.subtitleDisplay = captions
  player.on(Events.MANIFEST_PARSED, () => { applyCaptions(player); void video.play().catch(() => {}) })
  player.on(Events.SUBTITLE_TRACKS_UPDATED, () => applyCaptions(player))
  player.on(Events.ERROR, (_event, data: ErrorData) => {
    if (!data.fatal || hls !== player) return
    // One recovery for a decoding hiccup; anything else moves on to the next stream.
    if (data.type === ErrorTypes.MEDIA_ERROR && !recovered) { recovered = true; player.recoverMediaError(); return }
    console.warn(`${service} stream failed`, data.details)
    attach(streams, index + 1)
  })
  player.loadSource(streams[index])
  player.attachMedia(video)
}

video.addEventListener('playing', () => {
  reconnects = 0
  if (!ready) {
    ready = true
    wait(null)
    show(title, 3000, live)
  }
})
video.addEventListener('ended', () => { if (!live) finish('eof') })

async function begin() {
  const id = videoId || channel || tvp
  if (!id || !Number.isFinite(session)) { finish('error', SCRIPT_FAILED); return }
  let playable: Playable
  try {
    const res = await fetch(`/api/${tvp ? 'tvp' : 'svt'}/video/${encodeURIComponent(id)}`)
    if (res.status === 404) { finish('error', UNKNOWN); return }
    if (!res.ok) throw new Error(String(res.status))
    playable = await res.json() as Playable
  } catch { finish('error', SCRIPT_FAILED); return }
  title = playable.title
  live = live || playable.live
  if (playable.streams.length === 0) {
    wait(playable.error ?? `${service} has no stream for this.`)
    finish('error', playable.code ?? -7)
    return
  }
  if (!Hls.isSupported()) { finish('error', NO_DECODER); return }
  wait(`Starting ${title}…`)
  attach(playable.streams, 0)
}

void begin()
window.setInterval(() => { if (!finished) void report() }, 500)
window.setInterval(drawTimeline, 250)
window.setInterval(() => window.focus(), 2000)
