import { useEffect, useRef, useState } from 'react'
import * as api from './api'
import BuildVersion from './BuildVersion'
import MoviesHome, { MOVIES_COLOR } from './MoviesHome'
import MusicGate from './MusicGate'
import ProfileGate from './ProfileGate'
import SvtHome, { SVT_COLOR } from './SvtHome'
import TvpHome, { TVP_COLOR } from './TvpHome'
import TwitchGate from './TwitchGate'

type Service = { mode: api.Mode; name: string; note: string; color: string }
type Category = { mode: 'tv'; name: string; note: string; color: string }

/** The public TV services, chosen on their own screen behind the TV card. */
const TV_SERVICES: Service[] = [
  { mode: 'svt', name: 'SVT Play', note: 'Swedish TV: programmes and live channels', color: SVT_COLOR },
  { mode: 'tvp', name: 'TVP', note: 'Polish TV: Info, Polonia and World, live', color: TVP_COLOR },
]

const SERVICES: (Service | Category)[] = [
  { mode: 'youtube', name: 'YouTube', note: 'Videos, subscriptions and your own recommendations', color: '#e0443e' },
  { mode: 'twitch', name: 'Twitch', note: 'Live streams, categories and channels', color: '#9146ff' },
  { mode: 'music', name: 'Music', note: 'Your playlists, favorites and lyrics', color: '#53a888' },
  { mode: 'tv', name: 'TV', note: 'SVT Play and TVP: programmes and live channels', color: '#2f7fd1' },
  { mode: 'movies', name: 'Movies', note: 'Films and series from this box’s folders', color: MOVIES_COLOR },
]

/** The first screen: choose YouTube, Twitch, Music, TV (SVT Play or TVP) or Movies. Each service has its own profiles and screens. */
export default function ModeGate() {
  const [mode, setMode] = useState<api.Mode | null>(null)
  const [tvOpen, setTvOpen] = useState(false)
  const [last, setLast] = useState<api.Mode>('youtube')
  const [loading, setLoading] = useState(true)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const panel = useRef<HTMLElement>(null)
  const leftTv = useRef(false)
  const shown = tvOpen ? TV_SERVICES : SERVICES

  useEffect(() => {
    let cancelled = false
    api.getMode().then((saved) => { if (!cancelled && saved) setLast(saved) }, () => {})
      .finally(() => { if (!cancelled) setLoading(false) })
    return () => { cancelled = true }
  }, [])

  // The service used last is highlighted, so the usual case is a single Enter.
  useEffect(() => {
    if (mode || loading) return
    const buttons = panel.current?.querySelectorAll<HTMLButtonElement>('[data-nav]')
    const target = !tvOpen && (leftTv.current || TV_SERVICES.some((service) => service.mode === last)) ? 'tv' : last
    buttons?.[Math.max(0, shown.findIndex((service) => service.mode === target))]?.focus()
  }, [mode, loading, last, tvOpen, shown])

  useEffect(() => {
    if (mode) return
    function onKeyDown(event: KeyboardEvent) {
      if (tvOpen && (event.key === 'Escape' || event.key === 'Backspace')) {
        event.preventDefault()
        // A held key that just closed a service must not also close this screen.
        if (!event.repeat && !busy) { leftTv.current = true; setError(null); setTvOpen(false) }
        return
      }
      const offset = ({ ArrowLeft: -1, ArrowRight: 1 } as Record<string, number>)[event.key]
      if (offset === undefined) return
      event.preventDefault()
      const buttons = Array.from(panel.current?.querySelectorAll<HTMLButtonElement>('[data-nav]') ?? [])
      const index = buttons.indexOf(document.activeElement as HTMLButtonElement)
      buttons[Math.max(0, Math.min(buttons.length - 1, index + offset))]?.focus()
    }
    window.addEventListener('keydown', onKeyDown)
    return () => window.removeEventListener('keydown', onKeyDown)
  }, [mode, tvOpen, busy])

  async function choose(next: Service['mode'] | Category['mode']) {
    if (busy) return
    if (next === 'tv') { setError(null); setTvOpen(true); return }
    setBusy(true)
    setError(null)
    try {
      await api.setMode(next) // also stops anything that is playing
      leftTv.current = false
      setLast(next)
      setMode(next)
    } catch (err) { setError((err as Error).message) }
    finally { setBusy(false) }
  }

  if (mode === 'youtube') return <ProfileGate onService={() => setMode(null)} />
  if (mode === 'twitch') return <TwitchGate onService={() => setMode(null)} />
  if (mode === 'music') return <MusicGate onService={() => setMode(null)} />
  if (mode === 'svt') return <SvtHome onService={() => setMode(null)} />
  if (mode === 'tvp') return <TvpHome onService={() => setMode(null)} />
  if (mode === 'movies') return <MoviesHome onService={() => setMode(null)} />

  return (
    <main className="app profiles-page" ref={panel}>
      <header className="top"><div className="brand"><span className="logo">▶</span> CouchTube</div></header>
      <h1 className="page-title">{tvOpen ? 'TV' : 'What are we watching?'}</h1>
      {loading ? <p className="status">Loading…</p> : <div className="mode-grid">
        {shown.map((service) => <button type="button" data-nav key={service.mode} className="profile-card mode-card"
          disabled={busy} onClick={() => void choose(service.mode)}>
          <span className="profile-avatar" style={{ background: service.color }}>{service.name.slice(0, 1)}</span>
          <strong>{service.name}</strong>
          <span className="profile-note">{service.note}</span>
        </button>)}
      </div>}
      <footer className="hints"><span><kbd>← →</kbd>Move</span><span><kbd>Enter</kbd>Choose</span>{tvOpen && <span><kbd>Esc</kbd>Back</span>}</footer>
      <BuildVersion />
      {error && <p className="status error" role="alert">{error}</p>}
    </main>
  )
}
