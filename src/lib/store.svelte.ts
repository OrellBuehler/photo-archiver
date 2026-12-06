import { Channel } from '@tauri-apps/api/core'
import {
  bulkDelete,
  bulkRotate,
  bulkUpdate,
  cancelTask,
  downloadModels,
  getSettings,
  imageStats,
  listImageIds,
  listImages,
  listTasks,
  openOutputDir,
  pickOutputFolder,
  pickSourceFolder,
  redoImage,
  resetImages,
  revealImage,
  scanSource,
  setFolder,
  setSourceFolder,
  startBatch,
  undoImage,
  clearHistory,
  goToStep,
  getImage,
  manualCrop,
  updateImage,
  updateSettings,
} from './api'
import type { Precision } from './dates'
import { clearThumbCache, invalidateThumb } from './thumbs'
import {
  MONTHS,
  STATUS,
  plural,
  type AppSettings,
  type CropRect,
  type FilterCounts,
  type Image,
  type ImageFilters,
  type ModelDownload,
  type ModelEvent,
  type ProgressEvent,
  type Task,
} from './types'

const emptyCounts: FilterCounts = {
  years: [],
  months: [],
  statuses: [],
  steps: [],
  folders: [],
  total: 0,
}

const PAGE = 120

export type View = 'grid' | 'loupe' | 'duplicates'
export type InspectorTab = 'info' | 'restore'
export type MetaField = 'title' | 'year' | 'folder'

export const SORTS = [
  { key: 'newest', label: 'Newest first' },
  { key: 'oldest', label: 'Oldest first' },
  { key: 'changed', label: 'Recently changed' },
  { key: 'name', label: 'File name' },
] as const
export type Sort = (typeof SORTS)[number]['key']

/// One place in the sidebar: everything but the search text.
export type Place = Omit<Partial<ImageFilters>, 'search' | 'sort'>

export interface Meta {
  title: string | null
  year: number | null
  month: number | null
  date_precision: Precision
  folder: string | null
}

interface ActiveTask {
  id: number
  total: number
  completed: number
  failed: number
  status: string
  /// The step each photo in flight is on (several are restored at once).
  steps: Record<number, string>
  startedAt: number
}

export interface Toast {
  id: number
  kind: 'info' | 'success' | 'error'
  text: string
}

export interface ConfirmRequest {
  title: string
  message: string
  confirmLabel: string
  danger: boolean
  resolve: (ok: boolean) => void
}

export interface MenuItem {
  label: string
  icon?: string
  hint?: string
  danger?: boolean
  separator?: boolean
  /// Radio-style entry: shows a tick when true, leaves room for one when false.
  checked?: boolean
  run: () => void
}

function loadPref<T>(key: string, fallback: T): T {
  try {
    const raw = localStorage.getItem(`photo-archiver:${key}`)
    return raw == null ? fallback : (JSON.parse(raw) as T)
  } catch {
    return fallback
  }
}

function savePref(key: string, value: unknown) {
  try {
    localStorage.setItem(`photo-archiver:${key}`, JSON.stringify(value))
  } catch {}
}

/// The saved "same as last", which older versions stored without a precision.
function loadLastMeta(): Omit<Meta, 'title'> | null {
  const m = loadPref<Partial<Omit<Meta, 'title'>> | null>('lastMeta', null)
  if (!m) return null
  return { year: m.year ?? null, month: m.month ?? null, date_precision: m.date_precision ?? 'exact', folder: m.folder ?? null }
}

class AppStore {
  settings = $state<AppSettings | null>(null)
  ready = $state(false)
  sort = $state<Sort>(loadPref('sort', 'newest'))
  filters = $state<ImageFilters>({ year_unknown: false, sort: loadPref('sort', 'newest') })
  images = $state<Image[]>([])
  total = $state(0)
  private loadedPages = 1
  counts = $state<FilterCounts>(emptyCounts)
  loading = $state(false)
  loadingMore = $state(false)
  scanning = $state(false)

  view = $state<View>('grid')
  selected = $state<Set<number>>(new Set())
  focusedId = $state<number | null>(null)
  private anchorId: number | null = null

  sidebarOpen = $state(loadPref('sidebar', true))
  inspectorOpen = $state(loadPref('inspector', true))
  inspectorTab = $state<InspectorTab>('info')
  gridSize = $state(loadPref('gridSize', 150))
  gridFit = $state(loadPref('gridFit', true))
  settingsOpen = $state(false)
  shortcutsOpen = $state(false)
  /// The large view is cropping its photo by hand.
  cropping = $state(false)

  /// The date/folder last typed in, for "same as last photo".
  lastMeta = $state<Omit<Meta, 'title'> | null>(loadLastMeta())
  /// Which inspector field to focus once the next photo's form mounts.
  refocus = $state<MetaField | null>(null)

  tasks = $state<Task[]>([])
  activeTask = $state<ActiveTask | null>(null)
  processingIds = $state<Set<number>>(new Set())
  thumbVersion = $state(0)

  modelProgress = $state<Record<string, ModelDownload>>({})
  downloadingModels = $state(false)

  toasts = $state<Toast[]>([])
  confirmRequest = $state<ConfirmRequest | null>(null)
  menu = $state<{ x: number; y: number; items: MenuItem[] } | null>(null)
  private toastSeq = 0

  get hasMore() {
    return this.images.length < this.total
  }

  get busy() {
    return this.activeTask?.status === 'running'
  }

  get libraryTotal() {
    return this.counts.statuses.reduce((n, s) => n + s.count, 0)
  }

  get undated() {
    return this.counts.years.find((y) => y.value === 'unknown')?.count ?? 0
  }

  get focused(): Image | null {
    if (this.focusedId == null) return null
    return this.images.find((i) => i.id === this.focusedId) ?? null
  }

  get hasPlace() {
    const f = this.filters
    return f.year != null || f.decade != null || f.month != null || f.status != null || f.folder != null || f.year_unknown
  }

  get hasFilters() {
    return this.hasPlace || !!this.filters.search
  }

  /// What the main view is showing, in words.
  get placeLabel() {
    const f = this.filters
    if (f.status) return f.status === 'new' ? 'Inbox' : (STATUS[f.status]?.label ?? f.status)
    if (f.folder) return f.folder
    if (f.year_unknown) return 'Needs a date'
    if (f.decade != null) return `${f.decade}s`
    if (f.year != null) return f.month != null ? `${MONTHS[f.month]} ${f.year}` : String(f.year)
    return 'All photos'
  }

  statusCount(value: string) {
    return this.counts.statuses.find((s) => s.value === value)?.count ?? 0
  }

  async init() {
    try {
      this.settings = await getSettings()
      await this.loadTasks()
      if (this.settings?.source_dir) await this.refresh()
    } catch (e) {
      this.fail(e)
    } finally {
      this.ready = true
    }
  }

  // ── Layout prefs ────────────────────────────────────────────────────────────

  toggleSidebar() {
    this.sidebarOpen = !this.sidebarOpen
    savePref('sidebar', this.sidebarOpen)
  }

  toggleInspector() {
    this.inspectorOpen = !this.inspectorOpen
    savePref('inspector', this.inspectorOpen)
  }

  setGridSize(px: number) {
    this.gridSize = Math.min(320, Math.max(90, Math.round(px)))
    savePref('gridSize', this.gridSize)
  }

  toggleGridFit() {
    this.gridFit = !this.gridFit
    savePref('gridFit', this.gridFit)
  }

  openInspector(tab: InspectorTab) {
    this.inspectorTab = tab
    if (!this.inspectorOpen) this.toggleInspector()
  }

  /// Jump into the date field of the focused photo.
  editDate() {
    if (this.focusedId == null && this.images.length) this.click(this.images[0].id)
    if (this.focusedId == null) return
    if (this.selected.size > 1) this.click(this.focusedId)
    this.openInspector('info')
    this.refocus = 'year'
  }

  // ── Feedback ────────────────────────────────────────────────────────────────

  toast(text: string, kind: Toast['kind'] = 'info') {
    const id = ++this.toastSeq
    this.toasts = [...this.toasts, { id, kind, text }]
    setTimeout(() => this.dismissToast(id), kind === 'error' ? 8000 : 4000)
  }

  dismissToast(id: number) {
    this.toasts = this.toasts.filter((t) => t.id !== id)
  }

  fail(e: unknown) {
    this.toast(String(e), 'error')
  }

  confirm(opts: { title: string; message: string; confirmLabel?: string; danger?: boolean }): Promise<boolean> {
    this.confirmRequest?.resolve(false)
    return new Promise((resolve) => {
      this.confirmRequest = {
        title: opts.title,
        message: opts.message,
        confirmLabel: opts.confirmLabel ?? 'Confirm',
        danger: opts.danger ?? false,
        resolve: (ok) => {
          this.confirmRequest = null
          resolve(ok)
        },
      }
    })
  }

  // ── Folders ─────────────────────────────────────────────────────────────────

  async pickFolder() {
    try {
      const next = await pickSourceFolder()
      if (next) {
        this.settings = next
        this.resetView()
        await this.scan()
      }
    } catch (e) {
      this.fail(e)
    }
  }

  async setSourcePath(path: string) {
    try {
      const next = await setSourceFolder(path)
      if (next) {
        this.settings = next
        this.resetView()
        await this.scan()
      }
    } catch (e) {
      this.fail(e)
    }
  }

  private resetView() {
    this.filters = { year_unknown: false, sort: this.sort }
    this.clearSelection()
    this.focusedId = null
    this.view = 'grid'
  }

  async scan() {
    if (!this.settings?.source_dir) return
    this.scanning = true
    try {
      const n = await scanSource()
      this.loadedPages = 1
      await this.refresh()
      this.toast(n > 0 ? `Found ${plural(n, 'new photo')}` : 'No new photos — the library is up to date', n > 0 ? 'success' : 'info')
    } catch (e) {
      this.fail(e)
    } finally {
      this.scanning = false
    }
  }

  async pickOutput() {
    const filed = this.libraryTotal - this.statusCount('new')
    if (filed > 0) {
      const ok = await this.confirm({
        title: 'Change the archive folder?',
        message: `${plural(filed, 'photo')} already filed will not be moved. Move the contents of the current archive folder to the new one yourself, or those photos lose their copies.`,
        confirmLabel: 'Choose folder',
      })
      if (!ok) return
    }
    try {
      const next = await pickOutputFolder()
      if (next) {
        this.settings = next
        this.bustThumbs()
      }
    } catch (e) {
      this.fail(e)
    }
  }

  async openOutput() {
    try {
      await openOutputDir()
    } catch (e) {
      this.fail(e)
    }
  }

  async reveal(id: number) {
    try {
      await revealImage(id)
    } catch (e) {
      this.fail(e)
    }
  }

  async setThumbnailSize(size: number) {
    this.settings = await updateSettings(size)
    this.bustThumbs()
  }

  // ── Listing ─────────────────────────────────────────────────────────────────

  /// Reload the list. `keep` pins the photo being edited in place even if the
  /// edit just moved it out of this view, so its form doesn't vanish mid-typing.
  async refresh(keep?: Image) {
    this.loading = true
    const prevIdx = this.images.findIndex((i) => i.id === this.focusedId)
    try {
      const [list, counts, ids] = await Promise.all([
        listImages(this.filters, 1, this.loadedPages * PAGE),
        imageStats(this.filters),
        this.selected.size > 1 ? listImageIds(this.filters) : null,
      ])
      let images = list.images
      const present = new Set(images.map((i) => i.id))
      if (this.focusedId != null && !present.has(this.focusedId)) {
        // The large view stays on its photo, like a develop screen: a restore
        // that moves it out of this list must not swap in its neighbour.
        const pinned =
          keep && keep.id === this.focusedId
            ? keep
            : this.view === 'loupe'
              ? await getImage(this.focusedId).catch(() => null)
              : null
        if (this.focusedId == null || present.has(this.focusedId)) {
          // Focus moved on while the photo was being looked up.
        } else if (pinned && pinned.id === this.focusedId) {
          images = [...images]
          images.splice(Math.min(Math.max(prevIdx, 0), images.length), 0, pinned)
        } else if (this.view === 'loupe' && images.length) {
          this.focusedId = images[Math.min(Math.max(prevIdx, 0), images.length - 1)].id
          this.selected = new Set([this.focusedId])
        } else {
          this.focusedId = null
          if (this.view === 'loupe') this.view = 'grid'
        }
      }
      this.images = images
      this.total = list.total
      this.counts = counts
      const valid = ids ? new Set(ids) : new Set(images.map((i) => i.id))
      if ([...this.selected].some((id) => !valid.has(id))) {
        this.selected = new Set([...this.selected].filter((id) => valid.has(id)))
      }
    } catch (e) {
      this.fail(e)
    } finally {
      this.loading = false
    }
  }

  async loadMore() {
    if (this.loadingMore || this.loading || !this.hasMore) return
    this.loadingMore = true
    try {
      const list = await listImages(this.filters, this.loadedPages + 1, PAGE)
      this.loadedPages++
      const seen = new Set(this.images.map((i) => i.id))
      this.images = [...this.images, ...list.images.filter((i) => !seen.has(i.id))]
      this.total = list.total
    } catch (e) {
      this.fail(e)
    } finally {
      this.loadingMore = false
    }
  }

  private applyFilters(next: ImageFilters) {
    this.filters = next
    this.loadedPages = 1
    this.clearSelection()
    if (this.view === 'duplicates') this.view = 'grid'
  }

  /// Go to one place in the library (the search text carries over).
  show(place: Place = {}) {
    this.applyFilters({ year_unknown: false, search: this.filters.search, sort: this.sort, ...place })
    this.focusedId = null
    this.view = 'grid'
    return this.refresh()
  }

  private searchTimer: ReturnType<typeof setTimeout> | undefined
  setSearch(q: string) {
    this.applyFilters({ ...this.filters, search: q })
    if (this.searchTimer) clearTimeout(this.searchTimer)
    this.searchTimer = setTimeout(() => this.refresh(), 220)
  }

  clearFilters() {
    this.applyFilters({ year_unknown: false, sort: this.sort })
    this.refresh()
  }

  setSort(sort: Sort) {
    if (sort === this.sort) return
    this.sort = sort
    savePref('sort', sort)
    this.filters = { ...this.filters, sort }
    this.loadedPages = 1
    return this.refresh()
  }

  /// The steps photos are on right now.
  get runningSteps(): Set<string> {
    return new Set(Object.values(this.activeTask?.steps ?? {}))
  }

  // ── Selection & focus ───────────────────────────────────────────────────────

  /// Click semantics: plain = select only this, toggle (ctrl/cmd) = add/remove,
  /// range (shift) = everything between the anchor and this image.
  click(id: number, mode: 'single' | 'toggle' | 'range' = 'single') {
    if (mode === 'range' && this.anchorId != null) {
      const a = this.images.findIndex((i) => i.id === this.anchorId)
      const b = this.images.findIndex((i) => i.id === id)
      if (a >= 0 && b >= 0) {
        const [lo, hi] = a < b ? [a, b] : [b, a]
        this.selected = new Set(this.images.slice(lo, hi + 1).map((i) => i.id))
      }
    } else if (mode === 'toggle') {
      const next = new Set(this.selected)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      this.selected = next
      this.anchorId = id
    } else {
      this.selected = new Set([id])
      this.anchorId = id
    }
    this.focusedId = id
  }

  focus(id: number, extend = false) {
    if (extend) this.click(id, 'range')
    else this.click(id)
  }

  /// Everything in the current view, including pages not loaded yet.
  async selectAll() {
    try {
      this.selected = new Set(this.hasMore ? await listImageIds(this.filters) : this.images.map((i) => i.id))
    } catch (e) {
      this.fail(e)
    }
  }

  clearSelection() {
    this.selected = new Set()
    this.anchorId = null
  }

  /// The images an action applies to: the selection, or the focused image.
  get targetIds(): number[] {
    if (this.selected.size) return [...this.selected]
    return this.focusedId != null ? [this.focusedId] : []
  }

  /// The large view always acts on the one photo shown, so the selection
  /// collapses to it.
  openLoupe(id?: number) {
    const target = id ?? this.focusedId ?? this.images[0]?.id
    if (target == null) return
    this.click(target)
    this.view = 'loupe'
  }

  /// Crop and straighten a photo by hand in the large view.
  startCrop(id?: number) {
    if (this.busy) return this.toast('Wait for the restore to finish first')
    const target = id ?? this.focusedId ?? this.images[0]?.id
    if (target == null) return
    this.openLoupe(target)
    this.cropping = true
  }

  step(delta: number) {
    if (!this.images.length) return
    const idx = this.images.findIndex((i) => i.id === this.focusedId)
    const next = Math.min(this.images.length - 1, Math.max(0, idx < 0 ? 0 : idx + delta))
    this.click(this.images[next].id)
    if (next >= this.images.length - 10) this.loadMore()
  }

  // ── Mutations ───────────────────────────────────────────────────────────────

  bustThumbs() {
    clearThumbCache()
    this.thumbVersion++
  }

  async deleteTargets() {
    const ids = this.targetIds
    if (!ids.length) return
    const ok = await this.confirm({
      title: `Remove ${plural(ids.length, 'photo')}?`,
      message:
        'They leave the library and their copies in the archive are deleted. The original scans are not touched — a rescan brings them back.',
      confirmLabel: 'Remove',
      danger: true,
    })
    if (!ok) return
    try {
      const n = await bulkDelete(ids)
      this.clearSelection()
      await this.refresh()
      this.toast(`Removed ${plural(n, 'photo')}`)
    } catch (e) {
      this.fail(e)
    }
  }

  /// Throw away the archive copies and every edit; the photos are new again.
  async clearHistoryTargets() {
    const ids = this.targetIds
    if (!ids.length) return
    const ok = await this.confirm({
      title: `Clear the history of ${plural(ids.length, 'photo')}?`,
      message:
        'The stored earlier states are deleted to free space, so these steps can no longer be undone. The photos stay exactly as they are now, and you can still start over from the scan.',
      confirmLabel: 'Clear history',
      danger: true,
    })
    if (!ok) return
    try {
      await clearHistory(ids)
      this.thumbVersion++
      this.toast(`History cleared for ${plural(ids.length, 'photo')}`, 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  async resetTargets() {
    const ids = this.targetIds
    if (!ids.length) return
    const ok = await this.confirm({
      title: `Start over with ${plural(ids.length, 'photo')}?`,
      message: 'Their copies in the archive and all restoration steps are discarded. They go back to the inbox as untouched scans.',
      confirmLabel: 'Start over',
      danger: true,
    })
    if (!ok) return
    try {
      await resetImages(ids)
      this.bustThumbs()
      await this.refresh()
    } catch (e) {
      this.fail(e)
    }
  }

  private remember(m: Omit<Meta, 'title'>) {
    if (m.year == null && !m.folder) return
    this.lastMeta = { year: m.year, month: m.month, date_precision: m.date_precision, folder: m.folder }
    savePref('lastMeta', this.lastMeta)
  }

  /// Save one photo's details. With `advance`, move on to the next photo and
  /// keep typing in the same field — the fast way through a stack of scans.
  async saveMeta(image: Image, m: Meta, advance: MetaField | null = null) {
    const idx = this.images.findIndex((i) => i.id === image.id)
    const nextId = (this.images[idx + 1] ?? this.images[idx - 1])?.id
    try {
      if (m.title !== image.title || m.year !== image.year || m.month !== image.month || m.date_precision !== image.date_precision) {
        await updateImage(image.id, m.year, m.month, m.date_precision, m.title)
      }
      if (m.folder !== image.folder) await setFolder([image.id], m.folder)
      this.remember(m)
      if (advance && nextId != null && this.focusedId === image.id) {
        this.click(nextId)
        this.refocus = advance
        await this.refresh()
      } else {
        await this.refresh({ ...image, ...m })
      }
    } catch (e) {
      this.fail(e)
    }
  }

  async editTargets(year: number | null, month: number | null, precision: Precision, title: string | null) {
    const ids = this.targetIds
    if (!ids.length) return
    try {
      await bulkUpdate(ids, year, month, precision, title)
      if (year != null) this.remember({ year, month, date_precision: precision, folder: null })
      await this.refresh()
      this.toast(`Updated ${plural(ids.length, 'photo')}`, 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  /// Give the targets the same date (and folder) as the last photo edited.
  async applyLast(advance = false) {
    const last = this.lastMeta
    const ids = this.targetIds
    if (!last || !ids.length) return
    const idx = this.images.findIndex((i) => i.id === this.focusedId)
    const nextId = ids.length === 1 ? (this.images[idx + 1] ?? this.images[idx - 1])?.id : undefined
    try {
      if (last.year != null) await bulkUpdate(ids, last.year, last.month, last.date_precision, null)
      if (last.folder) await setFolder(ids, last.folder)
      if (advance && nextId != null) this.click(nextId)
      await this.refresh()
      if (ids.length > 1) this.toast(`Dated ${plural(ids.length, 'photo')}`, 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  async rotateTargets(clockwise: boolean) {
    const ids = this.targetIds
    if (!ids.length) return
    try {
      const n = await bulkRotate(ids, clockwise)
      this.bustThumbs()
      await this.refresh()
      if (n < ids.length) this.toast(`${plural(ids.length - n, 'photo')} could not be rotated`, 'error')
    } catch (e) {
      this.fail(e)
    }
  }

  /// Crop and straighten one photo; resolves to whether it worked.
  async cropImage(id: number, angle: number, rect: CropRect) {
    try {
      await manualCrop(id, angle, rect)
      invalidateThumb(id)
      this.thumbVersion++
      await this.refresh()
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  async setFolderTargets(folder: string | null) {
    const ids = this.targetIds
    if (!ids.length) return
    try {
      await setFolder(ids, folder)
      if (folder) this.remember({ year: null, month: null, date_precision: 'exact', ...this.lastMeta, folder })
      await this.refresh()
      this.toast(folder ? `Moved to “${folder}”` : 'Removed from folder', 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  undoRedo(id: number, redo: boolean) {
    return this.history(id, () => (redo ? redoImage(id) : undoImage(id)))
  }

  /// Jump to one state of a photo's history; 0 is the filed copy before any step.
  goToStep(id: number, seq: number) {
    return this.history(id, () => goToStep(id, seq))
  }

  private async history(id: number, change: () => Promise<unknown>) {
    try {
      await change()
      invalidateThumb(id)
      this.thumbVersion++
      await this.refresh()
    } catch (e) {
      this.fail(e)
    }
  }

  // ── Processing ──────────────────────────────────────────────────────────────

  async loadTasks() {
    try {
      this.tasks = await listTasks()
    } catch (e) {
      this.fail(e)
    }
  }

  private onProgress(e: ProgressEvent) {
    switch (e.type) {
      case 'task_started':
        this.activeTask = {
          id: e.task_id,
          total: e.total,
          completed: 0,
          failed: 0,
          status: 'running',
          steps: {},
          startedAt: Date.now(),
        }
        break
      case 'image_started':
        this.processingIds = new Set([...this.processingIds, e.image_id])
        break
      case 'step_started':
        if (this.activeTask) this.activeTask.steps[e.image_id] = e.step
        break
      case 'progress': {
        const ids = new Set(this.processingIds)
        ids.delete(e.image_id)
        this.processingIds = ids
        invalidateThumb(e.image_id)
        this.thumbVersion++
        this.refreshSoon()
        if (this.activeTask) {
          delete this.activeTask.steps[e.image_id]
          this.activeTask.completed = e.completed
          this.activeTask.failed = e.failed
        }
        break
      }
      case 'task_completed':
        if (this.activeTask) this.activeTask.status = e.status
        break
    }
  }

  /// While a restore runs, let the grid follow along without reloading per photo.
  private liveTimer: ReturnType<typeof setTimeout> | undefined
  private refreshSoon() {
    if (this.liveTimer) return
    this.liveTimer = setTimeout(() => {
      this.liveTimer = undefined
      // Pin the photo being looked at or typed into, even if it just left this view.
      if (this.activeTask) this.refresh(this.focused ?? undefined)
    }, 2000)
  }

  /// Run the clean-up `steps` on `ids`. Photos are always filed first; steps a
  /// photo already has are skipped unless `force` starts it over.
  async restore(ids: number[], steps: string[], force = false) {
    if (this.busy || ids.length === 0) return
    const channel = new Channel<ProgressEvent>()
    channel.onmessage = (e) => this.onProgress(e)
    try {
      await startBatch(ids, ['organize', ...steps], force, channel)
      const t = this.activeTask
      if (t) {
        const done = `${plural(t.completed, 'photo')} done`
        if (t.status === 'cancelled') this.toast(`Stopped · ${t.completed} of ${t.total} done`)
        else if (t.failed) this.toast(`${done} · ${t.failed} failed`, 'error')
        else this.toast(done, 'success')
      }
    } catch (e) {
      this.fail(e)
    } finally {
      this.bustThumbs()
      this.processingIds = new Set()
      this.activeTask = null
      await Promise.all([this.loadTasks(), this.refresh()])
    }
  }

  async cancelActive() {
    if (this.activeTask) await cancelTask(this.activeTask.id)
  }

  /// Download the given model keys (or all missing when null), streaming
  /// progress into `modelProgress`. Returns true if none failed.
  async downloadModelFiles(keys: string[] | null): Promise<boolean> {
    if (this.downloadingModels) return false
    this.downloadingModels = true
    this.modelProgress = {}
    let ok = true
    const prev = (key: string): ModelDownload =>
      this.modelProgress[key] ?? { downloaded: 0, total: null, done: false, error: null }

    const channel = new Channel<ModelEvent>()
    channel.onmessage = (e: ModelEvent) => {
      switch (e.type) {
        case 'started':
          this.modelProgress = { ...this.modelProgress, [e.key]: { downloaded: 0, total: null, done: false, error: null } }
          break
        case 'progress':
          this.modelProgress = {
            ...this.modelProgress,
            [e.key]: { downloaded: e.downloaded, total: e.total, done: false, error: null },
          }
          break
        case 'finished':
          this.modelProgress = { ...this.modelProgress, [e.key]: { ...prev(e.key), done: true, error: null } }
          break
        case 'failed':
          ok = false
          this.modelProgress = { ...this.modelProgress, [e.key]: { ...prev(e.key), done: false, error: e.error } }
          break
      }
    }
    try {
      await downloadModels(keys, channel)
    } catch (e) {
      ok = false
      this.fail(e)
    } finally {
      this.downloadingModels = false
    }
    return ok
  }
}

export const store = new AppStore()
