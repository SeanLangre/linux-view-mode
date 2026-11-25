// Streamers watched, kept in the kiosk browser's localStorage per profile (Guest included).
// Storage can be unavailable (private mode, cleared profile), so every access is guarded.

const PREFIX = 'couchtube.twitchHistory'
const MAX = 50

export type WatchedStreamer = { login: string; name: string; art: string; at: number }

export function loadHistory(profileId: string): WatchedStreamer[] {
  try {
    const value = JSON.parse(localStorage.getItem(`${PREFIX}:${profileId}`) ?? '[]')
    return Array.isArray(value)
      ? value.filter((v): v is WatchedStreamer => v && typeof v.login === 'string' && typeof v.name === 'string' && typeof v.at === 'number')
        .map((v) => ({ ...v, art: typeof v.art === 'string' ? v.art : '' }))
      : []
  } catch {
    return []
  }
}

/** Moves the streamer to the front of the history (most recently watched first). */
export function addHistory(entry: WatchedStreamer, profileId: string): WatchedStreamer[] {
  const next = [entry, ...loadHistory(profileId).filter((h) => h.login !== entry.login)].slice(0, MAX)
  try {
    localStorage.setItem(`${PREFIX}:${profileId}`, JSON.stringify(next))
  } catch {
    // Not saved; the list still works for this session.
  }
  return next
}
