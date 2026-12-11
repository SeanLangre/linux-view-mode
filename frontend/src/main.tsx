import { StrictMode } from 'react'
import { createRoot } from 'react-dom/client'
import './styles.css'
import ModeGate from './ModeGate.tsx'
import { keyActivity } from './api'

// Any key wakes the TV after the keyboard has been idle (see src/cec.rs). Capture phase, so no screen can swallow it.
window.addEventListener('keydown', () => keyActivity(), { capture: true })

createRoot(document.getElementById('root')!).render(
  <StrictMode>
    <ModeGate />
  </StrictMode>,
)
