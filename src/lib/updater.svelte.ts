import { getVersion } from '@tauri-apps/api/app'
import { relaunch } from '@tauri-apps/plugin-process'
import { check, type Update } from '@tauri-apps/plugin-updater'

export const RELEASES_URL = 'https://github.com/OrellBuehler/photo-archiver/releases/latest'
const RECHECK_MS = 6 * 60 * 60 * 1000

export type UpdatePhase = 'idle' | 'checking' | 'current' | 'available' | 'downloading' | 'ready' | 'error'

class Updater {
  version = $state('')
  phase = $state<UpdatePhase>('idle')
  next = $state<{ version: string; notes: string | null } | null>(null)
  progress = $state<number | null>(null)
  error = $state<string | null>(null)

  private pending: Update | null = null

  init() {
    getVersion()
      .then((v) => (this.version = v))
      .catch(() => {})
    void this.check(true)
    setInterval(() => void this.check(true), RECHECK_MS)
  }

  /// A silent check (startup, every few hours) keeps quiet when offline.
  async check(silent = false) {
    if (this.phase === 'checking' || this.phase === 'downloading' || this.phase === 'ready') return
    this.phase = 'checking'
    this.error = null
    try {
      const found = await check()
      this.pending = found
      this.next = found ? { version: found.version, notes: found.body ?? null } : null
      this.phase = found ? 'available' : 'current'
    } catch (e) {
      if (silent) {
        this.phase = this.pending ? 'available' : 'idle'
      } else {
        this.error = "Couldn't reach the update server. Check your connection and try again."
        this.phase = 'error'
        console.warn('update check failed', e)
      }
    }
  }

  async install() {
    const update = this.pending
    if (!update || this.phase === 'downloading') return
    this.phase = 'downloading'
    this.progress = null
    this.error = null
    let total = 0
    let done = 0
    try {
      await update.downloadAndInstall((e) => {
        if (e.event === 'Started') total = e.data.contentLength ?? 0
        else if (e.event === 'Progress') done += e.data.chunkLength
        if (total) this.progress = Math.min(100, (done / total) * 100)
      })
      this.phase = 'ready'
    } catch (e) {
      this.error = e instanceof Error ? e.message : String(e)
      this.phase = 'error'
    }
  }

  restart() {
    return relaunch()
  }
}

export const updater = new Updater()
