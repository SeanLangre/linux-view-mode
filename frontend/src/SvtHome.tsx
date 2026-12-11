import { useCallback, useEffect, useRef, useState } from 'react'
import * as api from './api'
import BuildVersion from './BuildVersion'
import { formatDuration } from './format'
import { spatial, type Direction } from './nav'

export const SVT_COLOR = '#1ed760'

type Screen =
  | { kind: 'home' }
  | { kind: 'live' }
  | { kind: 'categories' }
  | { kind: 'category'; id: string; name: string }
  | { kind: 'title'; id: string; name: string }
  | { kind: 'search' }
type Entry = { screen: Screen; focus: number }

const MENU: { label: string; note: string; screen: Screen }[] = [
  { label: 'Live channels', note: 'SVT1, SVT2, SVT24, Barn, Kunskapskanalen', screen: { kind: 'live' } },
  { label: 'Categories', note: 'Series, films, documentaries, children…', screen: { kind: 'categories' } },
  { label: 'Search', note: 'Find a programme', screen: { kind: 'search' } },
]
/** Screens whose single section is shown as a grid rather than rows. */
const isGridScreen = (screen: Screen) => screen.kind === 'live' || screen.kind === 'categories' || screen.kind === 'search'

function fetchScreen(screen: Screen, query: string, refresh: boolean): Promise<api.SvtScreen> {
  switch (screen.kind) {
    case 'home': return api.svtStart(refresh)
    case 'live': return api.svtChannels(refresh)
    case 'categories': return api.svtCategories(refresh)
    case 'category': return api.svtCategory(screen.id, refresh)
    case 'title': return api.svtTitle(screen.id, refresh)
    case 'search': return query ? api.svtSearch(query, refresh) : Promise.resolve({ title: '', description: '', sections: [] })
  }
}

const screenKey = (screen: Screen, query: string) =>
  screen.kind === 'category' || screen.kind === 'title' ? `${screen.kind}:${screen.id}` : screen.kind === 'search' ? `search:${query}` : screen.kind
const titleOf = (screen: Screen) =>
  ({ home: 'SVT Play', live: 'Live channels', categories: 'Categories', search: 'Search SVT Play' } as Record<string, string>)[screen.kind]
    ?? (screen.kind === 'category' || screen.kind === 'title' ? screen.name : '')

const navButtons = (root: HTMLElement | null) => Array.from(root?.querySelectorAll<HTMLButtonElement>('[data-nav]:not(:disabled)') ?? [])

/** SVT Play: Swedish public television's programmes and live channels. No profiles: one resume list for the box. */
export default function SvtHome({ onService }: { onService: () => void }) {
  const [stack, setStack] = useState<Entry[]>([{ screen: { kind: 'home' }, focus: 0 }])
  const [data, setData] = useState<api.SvtScreen | null>(null)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [note, setNote] = useState<string | null>(null)
  const [draft, setDraft] = useState('')
  const [query, setQuery] = useState('')
  const [revision, setRevision] = useState(0)
  const panel = useRef<HTMLElement>(null)
  const request = useRef(0)
  const refreshNext = useRef(false)
  const focusAfter = useRef<number | null>(null)
  // Watching: the player page covers this screen, like on the YouTube and Twitch sides.
  const [playback, setPlayback] = useState<api.PlayerStatus | null>(null)
  const [playbackError, setPlaybackError] = useState<string | null>(null)
  const [starting, setStarting] = useState(false)
  const startingRef = useRef(false)
  const playbackRevision = useRef(0)
  const focusBeforePlay = useRef(0)
  const prevPlaying = useRef(false)

  const focusPlayerFrame = useCallback((frame: HTMLIFrameElement | null) => frame?.focus(), [])

  const entry = stack[stack.length - 1]
  const screen = entry.screen
  const key = screenKey(screen, query)

  // Load the screen whenever it (or the search text, or a refresh) changes.
  useEffect(() => {
    const mine = ++request.current
    const refresh = refreshNext.current
    refreshNext.current = false
    setLoading(true)
    setError(null)
    fetchScreen(screen, query, refresh).then((next) => {
      if (request.current !== mine) return
      setData(next)
      if (focusAfter.current === null) focusAfter.current = entry.focus
    }, (err: Error) => { if (request.current === mine) { setData(null); setError(err.message) } })
      .finally(() => { if (request.current === mine) setLoading(false) })
    // `entry.focus` is only the position to return to; it must not reload the screen.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key, revision])

  // Focus: the search box when it opens empty, otherwise the remembered card.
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
  }, [key, data, loading])

  const focusIndex = () => Math.max(0, navButtons(panel.current).indexOf(document.activeElement as HTMLButtonElement))

  function push(next: Screen) {
    const focus = focusIndex()
    setNote(null)
    setData(null)
    focusAfter.current = null
    setStack((s) => [...s.slice(0, -1), { ...s[s.length - 1], focus }, { screen: next, focus: 0 }])
  }
  function back() {
    setNote(null)
    if (stack.length === 1) { onService(); return }
    if (screen.kind === 'search') { setQuery(''); setDraft('') }
    setData(null)
    focusAfter.current = null
    setStack((s) => s.slice(0, -1))
  }

  function open(card: api.SvtCard, fromStart = false) {
    if (card.kind === 'title') push({ kind: 'title', id: card.id, name: card.title })
    else if (card.kind === 'category') push({ kind: 'category', id: card.id, name: card.title })
    else void start(card, fromStart ? 0 : undefined)
  }

  async function start(card: api.SvtCard, from?: number) {
    if (startingRef.current) return
    startingRef.current = true
    playbackRevision.current++
    focusBeforePlay.current = focusIndex()
    setStarting(true)
    setPlaybackError(null)
    setNote(`Starting ${card.title}…`)
    try {
      await api.svtPlay(card, from)
      const id = card.kind === 'channel' ? `svt:live:${card.id}` : `svt:${card.id}`
      setPlayback({ playing: true, id, title: card.title, position: null, duration: null, paused: false, error: null })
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

  // Follow the backend's player: it tells us which page to show and when the video ended.
  useEffect(() => {
    let cancelled = false
    let timer: number
    async function poll() {
      const revision = playbackRevision.current
      try {
        const status = await api.playerStatus()
        if (!cancelled && revision === playbackRevision.current && !startingRef.current) {
          const ours = !status.playing || (status.id ?? '').startsWith('svt:')
          if (ours) {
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

  // Leaving SVT Play stops whatever is playing.
  useEffect(() => () => { void api.stop().catch(() => {}) }, [])

  // When a video ends, reload the screen (resume marks change) and return to the card it started from.
  const isPlaying = Boolean(playback?.playing)
  useEffect(() => {
    if (!isPlaying && prevPlaying.current) {
      focusAfter.current = focusBeforePlay.current
      setRevision((r) => r + 1)
    }
    prevPlaying.current = isPlaying
  }, [isPlaying])

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.ctrlKey || event.altKey || event.metaKey) return
      // While a video plays, Esc stops it (also when the player page does not have the focus).
      if (starting || playback?.playing) {
        if (event.key === 'Escape' || event.key === 'Backspace') { event.preventDefault(); if (!starting) void stopPlayback() }
        else if (event.key.startsWith('Arrow') || event.key === 'Enter' || event.key === '/') event.preventDefault()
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
        return
      }
      const arrow = ({ ArrowLeft: 'left', ArrowRight: 'right', ArrowUp: 'up', ArrowDown: 'down' } as Record<string, Direction>)[event.key]
      if (arrow) {
        event.preventDefault()
        const buttons = navButtons(panel.current)
        const index = buttons.indexOf(document.activeElement as HTMLButtonElement)
        const boxes = buttons.map((b) => { const r = b.getBoundingClientRect(); return { left: r.left, top: r.top, width: r.width, height: r.height } })
        let target = spatial(boxes, index, arrow)
        // Up from the first row of results returns to the search box.
        if (screen.kind === 'search' && target === index && arrow === 'up') { panel.current?.querySelector<HTMLInputElement>('input')?.focus(); return }
        if (target < 0) target = 0
        buttons[target]?.focus()
        buttons[target]?.scrollIntoView({ block: 'center', inline: 'nearest' })
        return
      }
      if (event.key === 'u') { refreshNext.current = true; focusAfter.current = focusIndex(); setRevision((r) => r + 1) }
      else if (event.key === '/' && screen.kind !== 'search') { event.preventDefault(); push({ kind: 'search' }) }
      else if (event.key === 'r') {
        // Play from the beginning instead of resuming.
        const card = cardFor(document.activeElement)
        if (card?.kind === 'video') open(card, true)
      }
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  })

  const cards = data?.sections.flatMap((s) => s.cards) ?? []
  function cardFor(element: Element | null) {
    const index = element instanceof HTMLElement && element.dataset.card !== undefined ? Number(element.dataset.card) : -1
    return index >= 0 ? cards[index] : undefined
  }

  let counter = 0
  const renderCard = (card: api.SvtCard, section: string) => {
    const index = counter++
    const resume = card.resume !== null ? `Resume ${formatDuration(card.resume)}` : null
    return <button type="button" data-nav data-card={index} key={`${section}:${card.kind}:${card.id}:${index}`} className="card tw-card"
      onClick={() => open(card)}>
      <div className="thumb">
        {card.art && <img src={card.art} alt="" loading="lazy" onError={(e) => { e.currentTarget.style.visibility = 'hidden' }} />}
        {(resume || card.completed) && <span className={`resume-badge ${card.completed ? 'watched-badge' : ''}`}>{card.completed ? '✓ Watched' : resume}</span>}
        {card.live && <span className="badge live">LIVE</span>}
        {card.length && <span className="badge">{card.length}</span>}
      </div>
      <div className="card-title">{card.title}</div>
      {card.meta && <div className="card-meta">{card.meta}</div>}
    </button>
  }

  const empty = !loading && !error && data && cards.length === 0 && (screen.kind !== 'search' || query)
  return (
    <main className="app profiles-page" ref={panel}>
      <div inert={isPlaying || starting}>
        <header className="top"><div className="brand"><span className="logo" style={{ color: SVT_COLOR }}>▶</span> CouchTube · SVT Play</div></header>
        <h1 className="page-title">{titleOf(screen)}</h1>
        {data?.description && screen.kind === 'title' && <p className="status svt-description">{data.description}</p>}
        {screen.kind === 'home' && <div className="carousel">
          {MENU.map((item) => <button type="button" data-nav key={item.label} className="profile-card svt-menu" onClick={() => push(item.screen)}>
            <strong>{item.label}</strong><span className="profile-note">{item.note}</span></button>)}
          <button type="button" data-nav className="profile-card svt-menu" onClick={onService}>
            <strong>Switch service</strong><span className="profile-note">YouTube, Twitch or Music</span></button>
        </div>}
        {screen.kind === 'search' && <form className="profile-form" onSubmit={(event) => {
          event.preventDefault()
          const text = draft.trim()
          if (text) setQuery(text)
        }}>
          <input className="search-box" value={draft} maxLength={100} placeholder="Search programmes" aria-label="Search programmes"
            onChange={(event) => setDraft(event.target.value)} />
        </form>}
        {error && <p className="status error" role="alert">{error} <button data-nav onClick={() => setRevision((r) => r + 1)}>Retry</button></p>}
        {loading && !data && <p className="status">Loading…</p>}
        {empty && <p className="status">{screen.kind === 'search' ? 'Nothing found.' : 'Nothing here right now.'}</p>}
        {data && isGridScreen(screen) && data.sections.map((section) => <div key={section.id} className={`tw-grid ${screen.kind === 'categories' ? 'tw-six' : ''}`}>
          {section.cards.map((card) => renderCard(card, section.id))}
        </div>)}
        {data && !isGridScreen(screen) && data.sections.map((section) => <section key={section.id}>
          {section.title && <h2 className="row-title">{section.title}</h2>}
          <div className="carousel">{section.cards.map((card) => renderCard(card, section.id))}</div>
        </section>)}
        {note && <p className="status" role="status">{note}</p>}
      </div>
      {playbackError && <p className="status error" role="alert">{playbackError}</p>}
      {playback?.playing && playback.page && (
        <iframe key={playback.page} className="player-frame" src={playback.page} title="SVT Play player" allow="autoplay; fullscreen"
          ref={focusPlayerFrame} onLoad={(e) => e.currentTarget.contentWindow?.focus()} />
      )}
      <footer className="hints"><span><kbd>← ↑ ↓ →</kbd>Move</span><span><kbd>Enter</kbd>Open</span><span><kbd>Esc</kbd>Back</span>
        {screen.kind !== 'search' && <span><kbd>/</kbd>Search</span>}
        <span><kbd>R</kbd>From the start</span><span><kbd>U</kbd>Refresh</span></footer>
      {screen.kind === 'home' && <BuildVersion />}
    </main>
  )
}
