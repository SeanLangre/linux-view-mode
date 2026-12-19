import { useCallback, useEffect, useRef, useState } from 'react'
import * as api from './api'
import BuildVersion from './BuildVersion'
import { spatial, type Direction } from './nav'

export const TVP_COLOR = '#d6001c'
/** What is on changes while the screen is open. */
const GUIDE_REFRESH_MS = 60_000

const navButtons = (root: HTMLElement | null) => Array.from(root?.querySelectorAll<HTMLButtonElement>('[data-nav]:not(:disabled)') ?? [])

/** TVP: the Polish public TV channels that can be watched abroad. One screen, live only, no profiles. */
export default function TvpHome({ onService }: { onService: () => void }) {
  const [channels, setChannels] = useState<api.SvtCard[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  const [playback, setPlayback] = useState<api.PlayerStatus | null>(null)
  const [playbackError, setPlaybackError] = useState<string | null>(null)
  const [starting, setStarting] = useState<string | null>(null)
  const panel = useRef<HTMLElement>(null)
  const startingRef = useRef(false)
  const playbackRevision = useRef(0)
  const lastFocus = useRef(0)
  const isPlaying = Boolean(playback?.playing)
  const covered = isPlaying || starting !== null

  const focusPlayerFrame = useCallback((frame: HTMLIFrameElement | null) => frame?.focus(), [])

  const load = useCallback((refresh = false) => api.tvpChannels(refresh).then((screen) => {
    setChannels(screen.sections.flatMap((section) => section.cards))
    setError(null)
  }, (err: Error) => setError(err.message)), [])

  useEffect(() => {
    if (isPlaying) return
    void load()
    const timer = window.setInterval(() => void load(), GUIDE_REFRESH_MS)
    return () => window.clearInterval(timer)
  }, [isPlaying, load])

  // Focus the first channel when they appear, and the one just watched when the player closes.
  const loaded = channels !== null
  useEffect(() => {
    if (loaded && !covered) navButtons(panel.current)[lastFocus.current]?.focus()
  }, [loaded, covered])

  async function start(card: api.SvtCard) {
    if (startingRef.current) return
    startingRef.current = true
    playbackRevision.current++
    lastFocus.current = Math.max(0, navButtons(panel.current).indexOf(document.activeElement as HTMLButtonElement))
    setStarting(card.title)
    setPlaybackError(null)
    try {
      await api.tvpPlay(card.id)
      setPlayback({ playing: true, id: `tvp:live:${card.id}`, title: card.title, position: null, duration: null, paused: false, error: null })
    } catch (err) { setPlaybackError((err as Error).message) }
    finally {
      startingRef.current = false
      setStarting(null)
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

  // Follow the backend's player: it tells us which page to show and when the channel stopped.
  useEffect(() => {
    let cancelled = false
    let timer: number
    async function poll() {
      const revision = playbackRevision.current
      try {
        const status = await api.playerStatus()
        if (!cancelled && revision === playbackRevision.current && !startingRef.current
          && (!status.playing || (status.id ?? '').startsWith('tvp:'))) {
          setPlayback(status)
          setPlaybackError(status.error)
        }
      } catch { /* the next poll tries again */ }
      if (!cancelled) timer = window.setTimeout(poll, 1000)
    }
    void poll()
    return () => { cancelled = true; window.clearTimeout(timer) }
  }, [])

  // Leaving TVP stops whatever is playing.
  useEffect(() => () => { void api.stop().catch(() => {}) }, [])

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.ctrlKey || event.altKey || event.metaKey) return
      const leave = event.key === 'Escape' || event.key === 'Backspace'
      // While a channel plays, Esc stops it (also when the player page does not have the focus).
      if (covered) {
        if (leave) { event.preventDefault(); if (isPlaying) void stopPlayback() }
        else if (event.key.startsWith('Arrow') || event.key === 'Enter') event.preventDefault()
        return
      }
      if (playbackError) {
        setPlaybackError(null)
        void api.stop().catch(() => {})
        if (event.key === 'Escape') { event.preventDefault(); return }
      }
      if (leave) { event.preventDefault(); onService(); return }
      if (event.key === 'u') { void load(true); return }
      const arrow = ({ ArrowLeft: 'left', ArrowRight: 'right', ArrowUp: 'up', ArrowDown: 'down' } as Record<string, Direction>)[event.key]
      if (!arrow) return
      event.preventDefault()
      const buttons = navButtons(panel.current)
      const target = spatial(buttons.map((b) => b.getBoundingClientRect()), buttons.indexOf(document.activeElement as HTMLButtonElement), arrow)
      buttons[Math.max(0, target)]?.focus()
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  })

  return (
    <main className="app profiles-page" ref={panel}>
      <div inert={covered}>
        <header className="top"><div className="brand"><span className="logo" style={{ color: TVP_COLOR }}>▶</span> CouchTube · TVP</div></header>
        <h1 className="page-title">Live channels</h1>
        {error && <p className="status error" role="alert">{error} <button data-nav onClick={() => void load()}>Retry</button></p>}
        {!channels && !error && <p className="status">Loading…</p>}
        {channels && <div className="tw-grid">
          {channels.map((card) => <button type="button" data-nav key={card.id} className="card tw-card" onClick={() => void start(card)}>
            <div className="thumb">
              {card.art && <img key={card.art} src={card.art} alt="" onError={(e) => { e.currentTarget.style.visibility = 'hidden' }} />}
              <span className="badge live">LIVE</span>
            </div>
            <div className="card-title">{card.title}</div>
            {card.meta && <div className="card-meta">{card.meta}</div>}
          </button>)}
        </div>}
        {starting && <p className="status" role="status">Starting {starting}…</p>}
      </div>
      {playbackError && <p className="status error" role="alert">{playbackError}</p>}
      {playback?.playing && playback.page && (
        <iframe key={playback.page} className="player-frame" src={playback.page} title="TVP player" allow="autoplay; fullscreen"
          ref={focusPlayerFrame} onLoad={(e) => e.currentTarget.contentWindow?.focus()} />
      )}
      <footer className="hints"><span><kbd>← →</kbd>Move</span><span><kbd>Enter</kbd>Watch</span><span><kbd>Esc</kbd>Switch service</span><span><kbd>U</kbd>Refresh</span></footer>
      <BuildVersion />
    </main>
  )
}
