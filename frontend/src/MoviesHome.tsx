import { useEffect, useRef, useState } from 'react'
import * as api from './api'
import BuildVersion from './BuildVersion'
import { formatDuration } from './format'
import { spatial, type Direction } from './nav'

export const MOVIES_COLOR = '#e0a83e'

type Screen =
  | { kind: 'home' }
  | { kind: 'films' }
  | { kind: 'series' }
  | { kind: 'show'; id: string; name: string }
  | { kind: 'search' }
  | { kind: 'settings' }
  | { kind: 'browse'; path: string | null }
  | { kind: 'subs'; id: string; name: string; lang: string | null }
type Entry = { screen: Screen; focus: number }

const MENU: { label: string; note: string; screen: Screen }[] = [
  { label: 'Films', note: 'Every film, A–Z', screen: { kind: 'films' } },
  { label: 'Series', note: 'Every series, by season', screen: { kind: 'series' } },
  { label: 'Search', note: 'Find a film or series', screen: { kind: 'search' } },
  { label: 'Settings', note: 'Folders, subtitles, TMDB', screen: { kind: 'settings' } },
]
const SUBTITLES: { value: string; label: string }[] = [
  { value: '', label: 'Each file’s default' },
  { value: 'off', label: 'Off' },
  { value: 'sv', label: 'Swedish' },
  { value: 'en', label: 'English' },
]
const NO_SUBS_KEY = 'Set OPENSUBTITLES_API_KEY (and, for more downloads a day, OPENSUBTITLES_USERNAME and OPENSUBTITLES_PASSWORD) in ~/.config/subtitles_matcher/.env on this box, then restart CouchTube.'
const isCardScreen = (screen: Screen) => screen.kind !== 'settings' && screen.kind !== 'browse' && screen.kind !== 'subs'
const isGridScreen = (screen: Screen) => screen.kind === 'films' || screen.kind === 'series' || screen.kind === 'search'

function fetchScreen(screen: Screen, query: string): Promise<api.MovieScreen> {
  const none: api.MovieScreen = { title: '', description: '', sections: [], busy: false, folders: 1 }
  switch (screen.kind) {
    case 'home': return api.moviesHome()
    case 'films': return api.moviesFilms()
    case 'series': return api.moviesSeriesList()
    case 'show': return api.moviesSeries(screen.id)
    case 'search': return query ? api.moviesSearch(query) : Promise.resolve(none)
    default: return Promise.resolve(none)
  }
}

const screenKey = (screen: Screen, query: string) =>
  screen.kind === 'show' ? `show:${screen.id}` : screen.kind === 'search' ? `search:${query}` : screen.kind === 'browse' ? `browse:${screen.path ?? ''}`
    : screen.kind === 'subs' ? `subs:${screen.id}:${screen.lang ?? ''}` : screen.kind
const titleOf = (screen: Screen) =>
  ({ home: 'Movies', films: 'Films', series: 'Series', search: 'Search', settings: 'Movies settings', browse: 'Add a folder' } as Record<string, string>)[screen.kind]
    ?? (screen.kind === 'show' ? screen.name : screen.kind === 'subs' ? `Subtitles · ${screen.name}` : '')

const navButtons = (root: HTMLElement | null) => Array.from(root?.querySelectorAll<HTMLButtonElement>('[data-nav]:not(:disabled)') ?? [])

/** Keys pressed here while mpv plays (in case mpv's window did not take the keyboard). */
const PLAYER_KEYS: Record<string, [string, number?]> = {
  ' ': ['pause'], ArrowLeft: ['seek', -10], ArrowRight: ['seek', 10], ArrowUp: ['seek', 60], ArrowDown: ['seek', -60],
  '9': ['volume', -2], '0': ['volume', 2], m: ['mute'], c: ['subtitles'], a: ['audio'], i: ['info'], n: ['next'],
  z: ['sub_delay', -0.1], x: ['sub_delay', 0.1], Z: ['sub_delay', -1], X: ['sub_delay', 1], b: ['sub_delay', 0], g: ['get_subs'],
}

/** Movies: films and series from this box's folders, played with mpv. No profiles: one resume list for the box. */
export default function MoviesHome({ onService }: { onService: () => void }) {
  const [stack, setStack] = useState<Entry[]>([{ screen: { kind: 'home' }, focus: 0 }])
  const [data, setData] = useState<api.MovieScreen | null>(null)
  const [settings, setSettings] = useState<api.MovieSettings | null>(null)
  const [folders, setFolders] = useState<api.MovieFolders | null>(null)
  const [subs, setSubs] = useState<api.MovieSubs | null>(null)
  const savingSub = useRef(false)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [note, setNote] = useState<string | null>(null)
  const [draft, setDraft] = useState('')
  const [query, setQuery] = useState('')
  const [keyDraft, setKeyDraft] = useState('')
  const [confirmRemove, setConfirmRemove] = useState<string | null>(null)
  const [focused, setFocused] = useState<api.MovieCard | null>(null)
  const [revision, setRevision] = useState(0)
  const panel = useRef<HTMLElement>(null)
  const request = useRef(0)
  const focusAfter = useRef<number | null>(null)
  // Watching: mpv covers the screen; this page follows it through /api/status.
  const [playback, setPlayback] = useState<api.PlayerStatus | null>(null)
  const [playbackError, setPlaybackError] = useState<string | null>(null)
  const [starting, setStarting] = useState(false)
  const startingRef = useRef(false)
  const playbackRevision = useRef(0)
  const focusBeforePlay = useRef(0)
  const prevPlaying = useRef(false)

  const entry = stack[stack.length - 1]
  const screen = entry.screen
  const key = screenKey(screen, query)

  // Load the screen whenever it (or the search text, or a refresh) changes. `quiet` reloads keep the screen as it is.
  function load(quiet: boolean) {
    const mine = ++request.current
    if (!quiet) { setLoading(true); setError(null) }
    const done = () => { if (request.current === mine) setLoading(false) }
    const failed = (err: Error) => { if (request.current === mine && !quiet) { setData(null); setError(err.message) } }
    if (screen.kind === 'settings') {
      api.moviesSettings().then((next) => {
        if (request.current !== mine) return
        setSettings(next)
        if (!quiet && focusAfter.current === null) focusAfter.current = entry.focus
      }, failed).finally(done)
    } else if (screen.kind === 'browse') {
      api.browseFolders(screen.path).then((next) => {
        if (request.current !== mine) return
        setFolders(next)
        if (focusAfter.current === null) focusAfter.current = entry.focus
      }, failed).finally(done)
    } else if (screen.kind === 'subs') {
      setSubs(null)
      api.moviesSubs(screen.id, screen.lang).then((next) => {
        if (request.current !== mine) return
        setSubs(next)
        // The best match, after the language button.
        if (focusAfter.current === null) focusAfter.current = next.candidates.length > 0 ? 1 : 0
      }, failed).finally(done)
    } else {
      fetchScreen(screen, query).then((next) => {
        if (request.current !== mine) return
        setData(next)
        if (!quiet && focusAfter.current === null) focusAfter.current = entry.focus
      }, failed).finally(done)
    }
  }
  useEffect(() => {
    load(false)
    // `entry.focus` is only the position to return to; it must not reload the screen.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, revision])

  // While the folders are scanned or titles looked up, ask again every few seconds.
  const busy = Boolean((isCardScreen(screen) ? data?.busy : screen.kind === 'settings' ? settings?.busy : false))
  useEffect(() => {
    if (!busy) return
    const timer = window.setTimeout(() => load(true), 3000)
    return () => window.clearTimeout(timer)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [busy, data, settings])

  // Focus: the search box when it opens empty, otherwise the remembered button.
  useEffect(() => {
    if (loading) return
    if (screen.kind === 'search' && !query) { panel.current?.querySelector<HTMLInputElement>('input')?.focus(); return }
    if (focusAfter.current === null) return
    const buttons = navButtons(panel.current)
    const target = buttons[Math.min(focusAfter.current, buttons.length - 1)]
    focusAfter.current = null
    target?.focus()
    target?.scrollIntoView({ block: 'center', inline: 'nearest' })
    // Focus only when the screen or its data change.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, data, settings, folders, subs, loading])

  const focusIndex = () => Math.max(0, navButtons(panel.current).indexOf(document.activeElement as HTMLButtonElement))

  function push(next: Screen) {
    const focus = focusIndex()
    setNote(null)
    setData(null)
    setFocused(null)
    setConfirmRemove(null)
    focusAfter.current = null
    setStack((s) => [...s.slice(0, -1), { ...s[s.length - 1], focus }, { screen: next, focus: 0 }])
  }
  function back() {
    setNote(null)
    setConfirmRemove(null)
    if (stack.length === 1) { onService(); return }
    if (screen.kind === 'search') { setQuery(''); setDraft('') }
    setData(null)
    setFocused(null)
    focusAfter.current = null
    setStack((s) => s.slice(0, -1))
  }
  /** Back to the settings screen from the folder browser, however deep it went. */
  function backToSettings() {
    focusAfter.current = null
    setStack((s) => s.slice(0, s.findIndex((e) => e.screen.kind === 'settings') + 1))
  }

  function open(card: api.MovieCard, fromStart = false) {
    if (card.kind === 'series') push({ kind: 'show', id: card.id, name: card.title })
    else void start(card, fromStart ? 0 : undefined)
  }

  async function start(card: api.MovieCard, from?: number) {
    if (startingRef.current) return
    startingRef.current = true
    playbackRevision.current++
    focusBeforePlay.current = focusIndex()
    setStarting(true)
    setPlaybackError(null)
    setNote(`Starting ${card.title}…`)
    try {
      await api.moviesPlay(card.id, from)
      setPlayback({ playing: true, id: `movies:${card.id}`, title: card.title, position: null, duration: null, paused: false, error: null })
    } catch (err) {
      setPlaybackError((err as Error).message)
      setNote(null)
    } finally {
      startingRef.current = false
      setStarting(false)
    }
  }

  async function stopPlayback() {
    playbackRevision.current++
    try {
      await api.stop()
      setPlayback(null)
      setPlaybackError(null)
    } catch (err) { setPlaybackError((err as Error).message) }
  }

  // Follow the backend's player: what plays, and when it ended.
  useEffect(() => {
    let cancelled = false
    let timer: number
    async function poll() {
      const revision = playbackRevision.current
      try {
        const status = await api.playerStatus()
        if (!cancelled && revision === playbackRevision.current && !startingRef.current) {
          if (!status.playing || (status.id ?? '').startsWith('movies:')) {
            setPlayback(status)
            setPlaybackError(status.error)
            if (status.playing) setNote(null)
          }
        }
      } catch { /* the next poll tries again */ }
      if (!cancelled) timer = window.setTimeout(poll, 1000)
    }
    void poll()
    return () => { cancelled = true; window.clearTimeout(timer) }
  }, [])

  // Leaving Movies stops whatever is playing.
  useEffect(() => () => { void api.stop().catch(() => {}) }, [])

  // When a film ends, reload the screen (resume marks change) and return to the card it started from.
  const isPlaying = Boolean(playback?.playing)
  useEffect(() => {
    if (!isPlaying && prevPlaying.current) {
      focusAfter.current = focusBeforePlay.current
      setRevision((r) => r + 1)
    }
    prevPlaying.current = isPlaying
  }, [isPlaying])

  async function settingsAction(action: () => Promise<api.MovieSettings>, done?: string): Promise<boolean> {
    setError(null)
    try {
      setSettings(await action())
      if (done) setNote(done)
      return true
    } catch (err) { setError((err as Error).message); return false }
  }

  async function saveSub(id: string, lang: string, sub: api.MovieSub) {
    if (savingSub.current) return
    savingSub.current = true
    const mine = request.current
    setNote('Downloading…')
    let result: string
    try {
      const saved = await api.moviesSaveSub(id, lang, sub.file_id)
      result = `Saved ${saved.file}.${saved.remaining !== null ? ` ${saved.remaining} downloads left today.` : ''}${saved.warning ? ` ${saved.warning}` : ''}`
    } catch (err) { result = (err as Error).message }
    savingSub.current = false
    if (request.current === mine) setNote(result)
  }

  async function toggleWatched(card: api.MovieCard) {
    try {
      await api.moviesWatched(card.id, !card.completed)
      focusAfter.current = focusIndex()
      setRevision((r) => r + 1)
    } catch (err) { setNote((err as Error).message) }
  }

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.ctrlKey || event.altKey || event.metaKey) return
      if (starting || playback?.playing) {
        event.preventDefault()
        if (starting) return
        if (event.key === 'Escape' || event.key === 'Backspace' || event.key === 'q') { void stopPlayback(); return }
        const command = PLAYER_KEYS[event.key]
        if (command) void api.moviesCommand(...command).catch(() => {})
        return
      }
      if (playbackError) {
        setPlaybackError(null)
        void api.stop().catch(() => {})
        if (event.key === 'Escape') { event.preventDefault(); return }
      }
      const typing = event.target instanceof HTMLInputElement
      if (event.key === 'Escape' || (event.key === 'Backspace' && !typing)) { event.preventDefault(); back(); return }
      if (typing) {
        if (event.key === 'ArrowDown') { event.preventDefault(); navButtons(panel.current)[0]?.focus() }
        if (event.key === 'ArrowUp' && screen.kind === 'settings') { event.preventDefault(); navButtons(panel.current).at(-1)?.focus() }
        return
      }
      const arrow = ({ ArrowLeft: 'left', ArrowRight: 'right', ArrowUp: 'up', ArrowDown: 'down' } as Record<string, Direction>)[event.key]
      if (arrow) {
        event.preventDefault()
        setConfirmRemove(null)
        const buttons = navButtons(panel.current)
        const index = buttons.indexOf(document.activeElement as HTMLButtonElement)
        const boxes = buttons.map((b) => { const r = b.getBoundingClientRect(); return { left: r.left, top: r.top, width: r.width, height: r.height } })
        let target = spatial(boxes, index, arrow)
        // Up from the first row of results returns to the search box; down from settings' last button to the key field.
        if (screen.kind === 'search' && target === index && arrow === 'up') { panel.current?.querySelector<HTMLInputElement>('input')?.focus(); return }
        if (screen.kind === 'settings' && target === index && arrow === 'down') {
          const input = panel.current?.querySelector<HTMLInputElement>('input')
          if (input) { input.focus(); return }
        }
        if (target < 0) target = 0
        buttons[target]?.focus()
        buttons[target]?.scrollIntoView({ block: 'center', inline: 'nearest' })
        return
      }
      if (event.key === 'u') {
        void api.moviesRescan().then(() => { focusAfter.current = focusIndex(); setRevision((r) => r + 1) }, () => {})
      } else if (event.key === '/' && screen.kind !== 'search') { event.preventDefault(); push({ kind: 'search' }) }
      else if (event.key === 'r' || event.key === 'w' || event.key === 'g') {
        const card = cardFor(document.activeElement)
        if (!card) return
        if (event.key === 'r' && card.kind !== 'series') open(card, true)
        if (event.key === 'w') void toggleWatched(card)
        if (event.key === 'g' && card.kind !== 'series') push({ kind: 'subs', id: card.id, name: card.title, lang: null })
      }
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  })

  const cards = isCardScreen(screen) ? data?.sections.flatMap((s) => s.cards) ?? [] : []
  function cardFor(element: Element | null) {
    const index = element instanceof HTMLElement && element.dataset.card !== undefined ? Number(element.dataset.card) : -1
    return index >= 0 ? cards[index] : undefined
  }

  let counter = 0
  const renderCard = (card: api.MovieCard, section: string) => {
    const index = counter++
    const resume = card.resume !== null ? `Resume ${formatDuration(card.resume)}` : null
    return <button type="button" data-nav data-card={index} key={`${section}:${card.id}:${index}`}
      className={`card tw-card ${card.poster ? 'mv-poster' : ''}`} onClick={() => open(card)} onFocus={() => setFocused(card)}>
      <div className="thumb">
        <span className="mv-fallback">{card.title}</span>
        <img src={api.movieArt(card.id)} alt="" loading="lazy" onError={(e) => { e.currentTarget.style.visibility = 'hidden' }} />
        {(resume || card.completed) && <span className={`resume-badge ${card.completed ? 'watched-badge' : ''}`}>{card.completed ? '✓ Watched' : resume}</span>}
        {card.length && <span className="badge">{card.length}</span>}
      </div>
      <div className="card-title">{card.title}</div>
      {card.meta && <div className="card-meta">{card.meta}</div>}
    </button>
  }

  const subtitleLabel = SUBTITLES.find((s) => s.value === (settings?.subtitles ?? ''))?.label ?? settings?.subtitles
  const nextSubtitles = () => {
    const at = SUBTITLES.findIndex((s) => s.value === (settings?.subtitles ?? ''))
    return SUBTITLES[(at + 1) % SUBTITLES.length].value
  }

  const renderSettings = () => settings && <div className="mv-settings">
    <h2 className="row-title">Folders</h2>
    <p className="status">{settings.folders.length === 0 ? 'No folders yet. ' : ''}
      {settings.films} films, {settings.series} series ({settings.episodes} episodes){settings.busy ? ' · scanning…' : ''}</p>
    <div className="mv-list">
      {settings.folders.map((folder) => <button type="button" data-nav key={folder.path} className={confirmRemove === folder.path ? 'mv-danger' : ''}
        onClick={() => {
          if (confirmRemove !== folder.path) { setConfirmRemove(folder.path); return }
          setConfirmRemove(null)
          void settingsAction(() => api.removeMoviesFolder(folder.path), `Removed ${folder.path}`)
        }}>
        📁 {folder.path}{folder.exists ? '' : ' (not found: is its disk mounted?)'}
        <span className="profile-note">{confirmRemove === folder.path ? 'Press Enter again to remove it from the library (the files stay)' : 'Enter: remove'}</span>
      </button>)}
      <button type="button" data-nav onClick={() => push({ kind: 'browse', path: null })}>+ Add a folder…</button>
    </div>
    <h2 className="row-title">Playback</h2>
    <div className="mv-list">
      <button type="button" data-nav onClick={() => void settingsAction(() => api.setMoviesSettings({ subtitles: nextSubtitles() }))}>
        Subtitles: {subtitleLabel}<span className="profile-note">Enter: change. Files can still switch with C while playing</span>
      </button>
      <button type="button" data-nav onClick={() => { void api.moviesRescan().then(() => load(true)); setNote('Scanning the folders…') }}>
        Scan the folders again<span className="profile-note">New files are also found by themselves every 10 minutes</span>
      </button>
    </div>
    <h2 className="row-title">Subtitles from OpenSubtitles</h2>
    <p className="status">{settings.opensubtitles ? 'A key is set. Press G on a film or episode to pick subtitles, or while it plays to get the best match.' : NO_SUBS_KEY}</p>
    <h2 className="row-title">Details from TMDB</h2>
    <p className="status">
      {settings.tmdb === 'env' && 'Using the key from COUCHTUBE_TMDB_KEY. '}
      {settings.tmdb === 'saved' && 'A key is saved. '}
      {settings.tmdb === 'none' && 'Optional: with a free TMDB key (themoviedb.org → Settings → API), films and series get posters, descriptions and ratings. Only titles and years are sent. '}
      Language: {settings.language}.
    </p>
    {settings.tmdb_error && <p className="status error">TMDB: {settings.tmdb_error}</p>}
    <div className="mv-list">
      {settings.tmdb !== 'none' && <button type="button" data-nav onClick={() => { void api.moviesRescan(true).then(() => load(true)); setNote('Looking everything up again…') }}>
        Look everything up again<span className="profile-note">After renaming files, or if a match was wrong</span></button>}
      {settings.tmdb === 'saved' && <button type="button" data-nav onClick={() => void settingsAction(() => api.setMoviesSettings({ tmdb_key: '' }), 'The key was removed.')}>
        Forget the saved key</button>}
    </div>
    {settings.tmdb !== 'env' && <form className="profile-form" onSubmit={(event) => {
      event.preventDefault()
      const text = keyDraft.trim()
      if (!text) return
      void settingsAction(() => api.setMoviesSettings({ tmdb_key: text }), 'Saved. Looking titles up…').then(() => setKeyDraft(''))
    }}>
      <input className="search-box" value={keyDraft} maxLength={600} placeholder={settings.tmdb === 'saved' ? 'Type a new key and press Enter' : 'TMDB API key or read access token, then Enter'}
        aria-label="TMDB key" autoComplete="off" spellCheck={false} onChange={(event) => setKeyDraft(event.target.value)} />
    </form>}
  </div>

  const renderBrowse = () => folders && <div className="mv-settings">
    <p className="status">{folders.path ?? 'Choose where to start. Disks and network shares are usually under /mnt, /media or /run/media.'}</p>
    <div className="mv-list">
      {folders.path && <button type="button" data-nav onClick={() => {
        const path = folders.path as string
        void settingsAction(() => api.addMoviesFolder(path), `Added ${path}. Scanning…`).then((ok) => { if (ok) backToSettings() })
      }}>✓ Add this folder<span className="profile-note">Everything inside it, including subfolders</span></button>}
      {folders.path && <button type="button" data-nav onClick={() => push({ kind: 'browse', path: folders.parent && folders.parent !== folders.path ? folders.parent : null })}>⬆ Up</button>}
    </div>
    <div className="tw-grid">
      {folders.folders.map((folder) => <button type="button" data-nav key={folder.path} className="profile-card svt-menu mv-folder"
        onClick={() => push({ kind: 'browse', path: folder.path })}>📁 {folder.name}</button>)}
    </div>
    {folders.path && folders.folders.length === 0 && <p className="status">No folders inside.</p>}
  </div>

  const renderSubs = () => screen.kind === 'subs' && subs && (subs.configured ? <div className="mv-settings">
    <div className="mv-list">
      <button type="button" data-nav onClick={() => {
        const languages = SUBTITLES.filter((s) => s.value && s.value !== 'off').map((s) => s.value)
        const lang = languages[(languages.indexOf(subs.language) + 1) % languages.length]
        setNote(null)
        focusAfter.current = 0
        setStack((s) => [...s.slice(0, -1), { screen: { ...screen, lang }, focus: 0 }])
      }}>Language: {SUBTITLES.find((s) => s.value === subs.language)?.label ?? subs.language}<span className="profile-note">Enter: change</span></button>
      {subs.candidates.map((sub) => <button type="button" data-nav key={sub.file_id} onClick={() => void saveSub(screen.id, subs.language, sub)}>
        {sub.release || 'Unnamed release'}
        <span className="profile-note">{sub.exact ? '✓ Made for this file · ' : ''}{sub.downloads.toLocaleString('en')} downloads{sub.fps ? ` · ${sub.fps} fps` : ''}</span>
      </button>)}
    </div>
    <p className="status">{subs.candidates.length > 0 ? 'Best match first. Enter saves it next to the video.' : 'No subtitles found in this language.'}</p>
  </div> : <p className="status">{NO_SUBS_KEY}</p>)

  const empty = !loading && !error && isCardScreen(screen) && data && cards.length === 0 && (screen.kind !== 'search' || query)
  const showDetails = isCardScreen(screen) && screen.kind !== 'search'
  return (
    <main className="app profiles-page" ref={panel}>
      <div inert={isPlaying || starting}>
        <header className="top"><div className="brand"><span className="logo" style={{ color: MOVIES_COLOR }}>▶</span> CouchTube · Movies</div></header>
        <h1 className="page-title">{titleOf(screen)}</h1>
        {data?.description && screen.kind === 'show' && <p className="status svt-description">{data.description}</p>}
        {screen.kind === 'home' && <div className="carousel">
          {MENU.map((item) => <button type="button" data-nav key={item.label} className="profile-card svt-menu" onClick={() => push(item.screen)}>
            <strong>{item.label}</strong><span className="profile-note">{item.note}</span></button>)}
          <button type="button" data-nav className="profile-card svt-menu" onClick={onService}>
            <strong>Switch service</strong><span className="profile-note">YouTube, Twitch, Music or SVT Play</span></button>
        </div>}
        {screen.kind === 'search' && <form className="profile-form" onSubmit={(event) => {
          event.preventDefault()
          const text = draft.trim()
          if (text) setQuery(text)
        }}>
          <input className="search-box" value={draft} maxLength={100} placeholder="Search films and series" aria-label="Search films and series"
            onChange={(event) => setDraft(event.target.value)} />
        </form>}
        {showDetails && cards.length > 0 && <div className="mv-details">
          {focused && cards.some((c) => c.id === focused.id) && <>
            <strong>{focused.title}</strong>{focused.meta && <span className="card-meta"> {focused.meta}</span>}
            {focused.overview && <p>{focused.overview}</p>}</>}
        </div>}
        {error && <p className="status error" role="alert">{error} <button data-nav onClick={() => setRevision((r) => r + 1)}>Retry</button></p>}
        {loading && (screen.kind === 'subs' ? <p className="status">Searching OpenSubtitles…</p> : !data && !settings && !folders && <p className="status">Loading…</p>)}
        {isCardScreen(screen) && data && data.folders === 0 && <p className="status">
          No folders yet. Add the folders with your films and series: <button type="button" data-nav onClick={() => push({ kind: 'settings' })}>Open settings</button></p>}
        {isCardScreen(screen) && data?.busy && cards.length === 0 && <p className="status">Looking through the folders…</p>}
        {empty && data.folders > 0 && !data.busy && <p className="status">{screen.kind === 'search' ? 'Nothing found.' : screen.kind === 'home' ? 'Nothing to continue yet: open Films or Series.' : 'Nothing here.'}</p>}
        {screen.kind === 'settings' && renderSettings()}
        {screen.kind === 'browse' && renderBrowse()}
        {!loading && renderSubs()}
        {isCardScreen(screen) && data && isGridScreen(screen) && data.sections.map((section) => <div key={section.id}
          className={`tw-grid ${section.cards.every((c) => c.poster) ? 'mv-grid' : ''}`}>
          {section.cards.map((card) => renderCard(card, section.id))}
        </div>)}
        {isCardScreen(screen) && data && !isGridScreen(screen) && data.sections.map((section) => <section key={section.id}>
          {section.title && <h2 className="row-title">{section.title}</h2>}
          <div className="carousel">{section.cards.map((card) => renderCard(card, section.id))}</div>
        </section>)}
        {note && <p className="status" role="status">{note}</p>}
      </div>
      {playbackError && <p className="status error" role="alert">{playbackError}</p>}
      {(isPlaying || starting) && <div className="mv-playing">
        <strong>{playback?.title ?? note ?? 'Starting…'}</strong>
        {playback?.duration ? <span>{playback.paused ? '⏸ ' : ''}{formatDuration(playback.position ?? 0)} / {formatDuration(playback.duration)}</span> : null}
        <span className="profile-note">Playing in mpv. Space pause · ← → 10 s · ↑ ↓ 1 min · C subtitles · Z X subtitle offset · G get subtitles · A audio · N next episode · Esc stop</span>
      </div>}
      <footer className="hints"><span><kbd>← ↑ ↓ →</kbd>Move</span><span><kbd>Enter</kbd>Open</span><span><kbd>Esc</kbd>Back</span>
        {isCardScreen(screen) && <>
          {screen.kind !== 'search' && <span><kbd>/</kbd>Search</span>}
          <span><kbd>R</kbd>From the start</span><span><kbd>W</kbd>Watched</span><span><kbd>G</kbd>Get subtitles</span><span><kbd>U</kbd>Rescan</span></>}</footer>
      {screen.kind === 'home' && <BuildVersion />}
    </main>
  )
}
