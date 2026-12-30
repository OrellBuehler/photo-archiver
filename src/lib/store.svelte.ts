import { Channel } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import {
  bulkDelete,
  bulkMirror,
  bulkRotate,
  bulkUpdate,
  cancelTask,
  checkArchive,
  downloadModels,
  faceGroups,
  faceOverview,
  facesTodo,
  forgetFaces,
  getSettings,
  ignoreFaces,
  imageStats,
  listImageIds,
  listImages,
  listModels,
  listTasks,
  openOutputDir,
  pickOutputFolder,
  pickSourceFolder,
  redoImage,
  rejoinScan,
  resetImages,
  revealImage,
  scanSource,
  setFolder,
  setSourceFolder,
  splitScan,
  startBatch,
  undoImage,
  unnameFace,
  cleanUpGood,
  clearHistory,
  goToStep,
  getImage,
  addPeople,
  bulkSetPlace,
  linkBack,
  manualCrop,
  nameFace,
  nameFaces,
  pairBacks,
  movePlace,
  removePeople,
  renamePerson,
  renamePlace,
  setPeople,
  setPlace,
  setReview,
  unlinkBack,
  updateImage,
  updateSettings,
  convertiblePhotos,
} from './api'
import type { Precision } from './dates'
import { cleanName, nameKey, withNames } from './people'
import { cleanPlace, placeKey, placeOf } from './places'
import { clearFaceCache, clearThumbCache, invalidateThumb } from './thumbs'
import {
  ARCHIVE_FORMATS,
  CHECK_STEP,
  CONVERT_STEP,
  FACE_MODELS,
  FIND_FACES_STEP,
  MONTHS,
  NAME_FACES_STEP,
  REVIEW,
  SPLIT_STEP,
  STATUS,
  fileSize,
  plural,
  type AppSettings,
  type ArchiveCheck,
  type ArchiveFormat,
  type CropRect,
  type FaceGroup,
  type FaceOverview,
  type FilterCounts,
  type Image,
  type ImageFilters,
  type ModelDownload,
  type ModelEvent,
  type PlaceInfo,
  type ProgressEvent,
  type Region,
  type Review,
  type Suggestion,
  type Task,
} from './types'

const emptyCounts: FilterCounts = {
  years: [],
  months: [],
  statuses: [],
  reviews: [],
  steps: [],
  folders: [],
  people: [],
  places: [],
  total: 0,
  split_scans: 0,
}

const PAGE = 120

export type View = 'grid' | 'loupe' | 'duplicates' | 'faces' | 'check'
export type InspectorTab = 'info' | 'restore'
export type MetaField = 'title' | 'caption' | 'year' | 'folder' | 'people' | 'place'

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
  caption: string | null
  year: number | null
  month: number | null
  date_precision: Precision
  folder: string | null
}

/// What "same as last" carries over: the date and folder, never a title or caption.
export type Dating = Omit<Meta, 'title' | 'caption'>

interface ActiveTask {
  id: number
  total: number
  completed: number
  failed: number
  status: string
  /// The step each photo in flight is on (several are restored at once).
  steps: Record<number, string>
  startedAt: number
  /// What a batch that splits scans has done so far.
  splitScans: number
  splitPhotos: number
  left: number
  /// Photos a colourize passed over because they are in colour.
  inColour: number
}

/// Whether a photo of a review still waits for its mark. One that was started over
/// meanwhile is a scan again, with no result to check.
export const unchecked = (i: Image) => i.review == null && i.organized_path != null

export interface Toast {
  id: number
  kind: 'info' | 'success' | 'error'
  text: string
  /// One thing to do about it, such as taking back what was just done.
  action?: { label: string; run: () => void }
}

export interface ConfirmRequest {
  title: string
  message: string
  confirmLabel: string
  danger: boolean
  /// A second way to say yes, next to the main one.
  alt?: string
  resolve: (answer: boolean | 'alt') => void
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
function loadLastMeta(): Dating | null {
  const m = loadPref<Partial<Dating> | null>('lastMeta', null)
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
  /// Filed photos that are not in the archive format of the settings.
  convertible = $state<number[]>([])
  shortcutsOpen = $state(false)
  /// The large view is cropping its photo by hand.
  cropping = $state(false)
  /// The large view is marking the photos on a scan to split it.
  splitting = $state(false)
  /// The scan whose photos are listed, for the title of that place.
  scanName = $state('')

  /// The place a review was started from, to go back to, and the photos marked in it.
  private beforeReview: ImageFilters | null = null
  private marked = new Set<number>()

  /// The date/folder last typed in, for "same as last photo".
  lastMeta = $state<Dating | null>(loadLastMeta())
  /// Which inspector field to focus once the next photo's form mounts.
  refocus = $state<MetaField | null>(null)
  /// The large view shows the back of each print that has one, until it is left.
  showBack = $state(false)

  tasks = $state<Task[]>([])
  activeTask = $state<ActiveTask | null>(null)
  processingIds = $state<Set<number>>(new Set())
  thumbVersion = $state(0)

  modelProgress = $state<Record<string, ModelDownload>>({})
  downloadingModels = $state(false)

  /// What the faces on the filed photos come to; null until asked for.
  faces = $state<FaceOverview | null>(null)
  /// The large view outlines the faces of the photo.
  showFaces = $state(false)
  /// The faces nobody has named, in groups that look like one person each; and the
  /// faces set aside. Null until worked out, and again whenever the faces change.
  faceGroups = $state<FaceGroup[] | null>(null)
  ignoredFaces = $state<FaceGroup[] | null>(null)
  groupingFaces = $state(false)

  /// What the last archive check found; null until one was made.
  archiveCheck = $state<ArchiveCheck | null>(null)
  checking = $state(false)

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

  /// A photo is being cropped or split by hand in the large view.
  get editing() {
    return this.cropping || this.splitting
  }

  /// A page that is not about the photos of one place.
  get aside() {
    return this.view === 'duplicates' || this.view === 'faces' || this.view === 'check'
  }

  /// The large view is showing the back of the focused print.
  get seeingBack() {
    return this.view === 'loupe' && this.showBack && this.focused?.back_id != null
  }

  /// The large view goes through photos to check, to mark each one good or to redo.
  get reviewing() {
    return this.view === 'loupe' && this.filters.ids != null
  }

  get hasPlace() {
    const f = this.filters
    return (
      f.ids != null ||
      f.review != null ||
      f.year != null ||
      f.decade != null ||
      f.month != null ||
      f.status != null ||
      f.folder != null ||
      f.person != null ||
      f.place != null ||
      f.year_unknown ||
      !!f.split ||
      f.parent != null
    )
  }

  get hasFilters() {
    return this.hasPlace || !!this.filters.search
  }

  /// What the main view is showing, in words.
  get placeLabel() {
    const f = this.filters
    if (f.ids) return 'Review'
    if (f.review) return REVIEW[f.review].label
    if (f.split) return 'Split scans'
    if (f.parent != null) return this.scanName ? `Photos from ${this.scanName}` : 'Photos from one scan'
    if (f.status) return f.status === 'new' ? 'Inbox' : (STATUS[f.status]?.label ?? f.status)
    if (f.folder) return f.folder
    if (f.person) return f.person
    if (f.place) return f.place
    if (f.year_unknown) return 'Needs a date'
    if (f.decade != null) return `${f.decade}s`
    if (f.year != null) return f.month != null ? `${MONTHS[f.month]} ${f.year}` : String(f.year)
    return 'All photos'
  }

  statusCount(value: string) {
    return this.counts.statuses.find((s) => s.value === value)?.count ?? 0
  }

  reviewCount(value: Review | 'todo') {
    return this.counts.reviews.find((r) => r.value === value)?.count ?? 0
  }

  async init() {
    this.followAgent()
    try {
      this.settings = await getSettings()
      await this.loadTasks()
      if (this.settings?.source_dir) await this.refresh()
      void this.cleanUpGood()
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

  /// Jump into a field of the focused photo.
  private editField(field: MetaField) {
    if (this.focusedId == null && this.images.length) this.click(this.images[0].id)
    if (this.focusedId == null) return
    if (this.selected.size > 1) this.click(this.focusedId)
    this.openInspector('info')
    this.refocus = field
  }

  editDate() {
    this.editField('year')
  }

  editCaption() {
    this.editField('caption')
  }

  editPeople() {
    this.editField('people')
  }

  editPlace() {
    this.editField('place')
  }

  // ── Feedback ────────────────────────────────────────────────────────────────

  toast(text: string, kind: Toast['kind'] = 'info', action?: Toast['action']) {
    const id = ++this.toastSeq
    this.toasts = [...this.toasts, { id, kind, text, action }]
    setTimeout(() => this.dismissToast(id), kind === 'error' ? 8000 : action ? 8000 : 4000)
  }

  dismissToast(id: number) {
    this.toasts = this.toasts.filter((t) => t.id !== id)
  }

  fail(e: unknown) {
    this.toast(String(e), 'error')
  }

  confirm(opts: {
    title: string
    message: string
    confirmLabel?: string
    danger?: boolean
    alt?: string
  }): Promise<boolean | 'alt'> {
    this.confirmRequest?.resolve(false)
    return new Promise((resolve) => {
      this.confirmRequest = {
        title: opts.title,
        message: opts.message,
        confirmLabel: opts.confirmLabel ?? 'Confirm',
        danger: opts.danger ?? false,
        alt: opts.alt,
        resolve: (answer) => {
          this.confirmRequest = null
          resolve(answer)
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
    this.settings = await updateSettings({ thumbnailSize: size })
    this.bustThumbs()
  }

  async setArchiveFormat(format: ArchiveFormat) {
    try {
      this.settings = await updateSettings({ archiveFormat: format })
      await this.refreshConvertible()
    } catch (e) {
      this.fail(e)
    }
  }

  async refreshConvertible() {
    try {
      this.convertible = await convertiblePhotos()
    } catch (e) {
      this.fail(e)
    }
  }

  // ── Listing ─────────────────────────────────────────────────────────────────

  /// Reload the list. `keep` pins the photo being edited in place even if the
  /// edit just moved it out of this view, so its form doesn't vanish mid-typing.
  async refresh(keep?: Image) {
    this.loading = true
    const prevIdx = this.images.findIndex((i) => i.id === this.focusedId)
    try {
      const [list, counts, ids] = await Promise.all([
        // All of a review at once: what is left to check is counted from the list.
        listImages(this.filters, 1, Math.max(this.loadedPages * PAGE, this.filters.ids?.length ?? 0)),
        imageStats(this.filters),
        this.selected.size > 1 ? listImageIds(this.filters) : null,
      ])
      let images = list.images
      const order = this.filters.ids
      if (order) {
        // A review keeps its order, whatever is edited on the way.
        const at = new Map(order.map((id, i) => [id, i]))
        images = images.sort((a, b) => (at.get(a.id) ?? 0) - (at.get(b.id) ?? 0))
      }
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
    if (this.aside) this.view = 'grid'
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
    if (this.images.find((i) => i.id === target)?.parts) return this.toast('This scan is split into photos. Rejoin them to crop it.')
    this.showBack = false
    this.openLoupe(target)
    this.splitting = false
    this.cropping = true
  }

  /// Mark the photos on a scan with several, to split it, in the large view.
  startSplit(id?: number) {
    if (this.busy) return this.toast('Wait for the restore to finish first')
    const target = id ?? this.focusedId ?? this.images[0]?.id
    if (target == null) return
    const img = this.images.find((i) => i.id === target)
    if (img && img.parts > 0) return this.toast('This scan is already split. Rejoin its photos to split it again.')
    if (img?.back_id != null) return this.toast('This print has a back. Unlink it to split the scan.')
    this.showBack = false
    this.openLoupe(target)
    this.cropping = false
    this.splitting = true
  }

  step(delta: number) {
    if (!this.images.length) return
    const idx = this.images.findIndex((i) => i.id === this.focusedId)
    const next = Math.min(this.images.length - 1, Math.max(0, idx < 0 ? 0 : idx + delta))
    this.click(this.images[next].id)
    if (next >= this.images.length - 10) this.loadMore()
  }

  // ── Review ──────────────────────────────────────────────────────────────────

  /// Go through the filed photos nobody has checked yet: those among `only`, those
  /// listed when the place shown is the photos to check, or all. The list stays as
  /// it is until the review is left, so one can go back to a photo just marked.
  async startReview({ only, at }: { only?: number[]; at?: number } = {}) {
    if (this.editing) return
    if (this.reviewing) return this.toast('Leave this review first. The other photos wait under “To check”.')
    const todo: ImageFilters = { year_unknown: false, sort: this.sort, review: 'todo' }
    const listed = this.filters.review === 'todo' ? this.filters : todo
    try {
      const ids = await listImageIds(only ? { ...todo, ids: only } : listed)
      if (!ids.length) return this.toast('No photo is waiting to be checked')
      const first = at != null && ids.includes(at) ? at : ids[0]
      this.beforeReview = this.filters
      this.marked.clear()
      this.view = 'grid'
      this.applyFilters({ year_unknown: false, sort: this.sort, ids })
      this.focusedId = first
      await this.refresh()
      if (this.images.some((i) => i.id === first)) this.openLoupe(first)
    } catch (e) {
      this.fail(e)
    }
  }

  /// The photo a review goes on to from this one: the next without a mark, or
  /// one that was skipped before.
  nextUnchecked(id: number): Image | undefined {
    const at = this.images.findIndex((i) => i.id === id)
    return this.images.slice(at + 1).find(unchecked) ?? this.images.find((i) => i.id !== id && unchecked(i))
  }

  /// Say how the photo being reviewed came out, and go on to the next one without a mark.
  async mark(review: Review) {
    const image = this.focused
    if (!this.reviewing || !image?.organized_path) return
    const { id, review: before } = image
    const show = (r: Review | null) => {
      const now = this.images.find((i) => i.id === id)
      if (now) now.review = r
    }
    show(review)
    this.marked.add(id)
    const next = this.nextUnchecked(id)
    if (next) this.click(next.id)
    try {
      await setReview([id], review)
      // A list asked for before the mark was stored may have come in since.
      show(review)
      if (this.loading) await this.refresh()
      else this.counts = await imageStats(this.filters)
    } catch (e) {
      show(before)
      this.fail(e)
    }
  }

  /// The review was left, whichever way: say what came of it and go back to where
  /// it was started, unless another place was chosen.
  async reviewClosed() {
    const checked = this.images.filter((i) => i.review && this.marked.has(i.id))
    this.marked.clear()
    void this.cleanUpGood()
    if (this.filters.ids) {
      this.filters = this.beforeReview ?? { year_unknown: false, sort: this.sort }
      this.loadedPages = 1
      await this.refresh()
    }
    if (!checked.length) return
    const redo = checked.filter((i) => i.review === 'redo').length
    const good = checked.length - redo
    const parts = [good && `${good} good`, redo && `${redo} to redo`].filter(Boolean).join(' · ')
    this.toast(
      `Checked ${plural(checked.length, 'photo')}: ${parts}`,
      'success',
      redo ? { label: 'Show to redo', run: () => this.show({ review: 'redo' }) } : undefined,
    )
  }

  /// Mark every target, or with null take the marks off again.
  async markTargets(review: Review | null) {
    const ids = this.targetIds
    if (!ids.length) return
    try {
      const n = await setReview(ids, review)
      await this.refresh()
      const left = n < ids.length ? ` · ${ids.length - n} not filed yet` : ''
      const what = review === 'good' ? `Marked ${plural(n, 'photo')} good` : review === 'redo' ? `Marked ${plural(n, 'photo')} to redo` : `${plural(n, 'photo')} to check again`
      this.toast(what + left, n ? 'success' : 'info')
    } catch (e) {
      this.fail(e)
    }
  }

  // ── Mutations ───────────────────────────────────────────────────────────────

  bustThumbs() {
    clearThumbCache()
    this.thumbVersion++
  }

  async deleteTargets() {
    const ids = this.targetIds
    if (!ids.length) return
    const backs = ids.filter((id) => this.images.find((i) => i.id === id)?.back_id != null).length
    const answer = await this.confirm({
      title: `Remove ${plural(ids.length, 'photo')}?`,
      message:
        'They leave the library and their copies in the archive are deleted. The original scans are not touched — a rescan brings them back.' +
        (backs
          ? ` ${backs === 1 ? 'One has a back' : `${backs} have a back`}: it goes back to the inbox as a scan of its own, unless you remove it too.`
          : ''),
      confirmLabel: 'Remove',
      danger: true,
      alt: backs ? (backs === 1 ? 'Remove its back too' : 'Remove their backs too') : undefined,
    })
    if (!answer) return
    try {
      const n = await bulkDelete(ids, answer === 'alt')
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

  /// Delete the undo copies of the photos marked good.
  async cleanUpGood() {
    try {
      const { photos, bytes } = await cleanUpGood()
      if (!photos) return
      this.thumbVersion++
      this.toast(`Freed ${fileSize(bytes)}: deleted the undo copies of ${plural(photos, 'good photo')}`, 'success')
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
      // First what the photos are now: the large view would ask for the copy that is gone.
      await this.refresh()
      this.bustThumbs()
    } catch (e) {
      this.fail(e)
    }
  }

  private remember(m: Dating) {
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
      if (
        m.title !== image.title ||
        m.caption !== image.caption ||
        m.year !== image.year ||
        m.month !== image.month ||
        m.date_precision !== image.date_precision
      ) {
        await updateImage(image.id, m.year, m.month, m.date_precision, m.title, m.caption)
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

  /// Make `names` the people on one photo. The photo stays in view even if this
  /// takes it out of the person being shown.
  async setPeople(image: Image, names: string[]) {
    try {
      await setPeople(image.id, names)
      await this.refresh({ ...image, people: names })
    } catch (e) {
      this.fail(e)
    }
  }

  /// Take up a name the faces of a photo suggested: the person is put on the
  /// photo and linked to that face.
  async acceptSuggestion(image: Image, suggestion: Suggestion) {
    return this.nameOneFace(image, suggestion.face_id, suggestion.name)
  }

  /// Say that this face of the photo is `name`: the person is put on the photo and
  /// linked to the face. Returns whether it worked.
  async nameOneFace(image: Image, faceId: number, name: string) {
    try {
      await this.refresh(await nameFace(image.id, faceId, name))
      this.forgetFaceGroups()
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Take the name off a face; the person stays on the photo.
  async unnameOneFace(image: Image, faceId: number) {
    try {
      await unnameFace(image.id, faceId)
      this.forgetFaceGroups()
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Put `names` on every target, after the people already on them.
  async addPeopleTargets(names: string[]) {
    const ids = this.targetIds
    if (!ids.length || !names.length) return false
    try {
      await addPeople(ids, names)
      await this.refresh()
      this.toast(`Added ${names.join(', ')} to ${plural(ids.length, 'photo')}`, 'success')
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Take `names` off every target.
  async removePeopleTargets(names: string[]) {
    const ids = this.targetIds
    if (!ids.length || !names.length) return false
    try {
      await removePeople(ids, names)
      await this.refresh()
      this.toast(`Took ${names.join(', ')} off ${plural(ids.length, 'photo')}`, 'success')
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// The photo before this one in the list.
  previousOf(id: number | null): Image | null {
    const idx = this.images.findIndex((i) => i.id === id)
    return idx > 0 ? this.images[idx - 1] : null
  }

  /// Put the people of the photo before this one on it, and say whose they were.
  async samePeople() {
    const image = this.focused
    if (!image || this.selected.size > 1 || image.parts > 0) return
    const prev = this.previousOf(image.id)
    if (!prev) return this.toast('There is no photo before this one')
    const from = prev.title ?? prev.scan_id ?? prev.filename
    if (!prev.people.length) return this.toast(`Nobody is on the photo before this one (${from})`)
    const next = withNames(image.people, prev.people)
    if (next.length === image.people.length) return this.toast(`${prev.people.join(', ')} from ${from} ${prev.people.length === 1 ? 'is' : 'are'} on this photo already`)
    await this.setPeople(image, next)
    this.toast(`Added ${prev.people.join(', ')} from the photo before (${from})`, 'success')
  }

  /// Spell a person differently on every photo. A name somebody else has
  /// already merges the two, after asking.
  async renamePerson(from: string, to: string) {
    const name = cleanName(to)
    if (!name || name === from) return false
    try {
      let r = await renamePerson(from, name, false)
      if (r.collides) {
        const ok = await this.confirm({
          title: `Merge ${from} into ${r.name}?`,
          message: `${r.name} is somebody you have already. Merging makes them one person, spelled “${name}”, on all their photos. ${from} is on ${plural(r.photos, 'photo')}.`,
          confirmLabel: 'Merge',
        })
        if (!ok) return false
        r = await renamePerson(from, name, true)
      }
      if (this.filters.person && nameKey(this.filters.person) === nameKey(from)) {
        this.filters = { ...this.filters, person: r.name }
      }
      await this.refresh()
      this.toast(r.merged ? `Merged into ${r.name}` : `Renamed to ${r.name}`, 'success')
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Make `place` where one photo was taken, or none. The photo stays in view
  /// even if this takes it out of the place being shown.
  async setPlace(image: Image, place: PlaceInfo | null) {
    try {
      const next = await setPlace(image.id, place)
      await this.refresh(next)
      return next
    } catch (e) {
      this.fail(e)
      return null
    }
  }

  /// Give a place another position, or none, on every photo there.
  async movePlace(name: string, position: [number, number] | null) {
    try {
      const n = await movePlace(name, position)
      await this.refresh()
      this.toast(
        position
          ? `Moved ${name} on ${plural(n, 'photo')}`
          : `Took the position of ${name} off ${plural(n, 'photo')}`,
        'success',
      )
    } catch (e) {
      this.fail(e)
    }
  }

  /// Make `place` where every target was taken, or none.
  async setPlaceTargets(place: PlaceInfo | null) {
    const ids = this.targetIds
    if (!ids.length) return false
    try {
      await bulkSetPlace(ids, place)
      await this.refresh()
      this.toast(
        place ? `Put ${plural(ids.length, 'photo')} at ${place.name}` : `Took the place off ${plural(ids.length, 'photo')}`,
        'success',
      )
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Give the photo the place of the photo before this one, and say whose it was.
  async samePlace() {
    const image = this.focused
    if (!image || this.selected.size > 1 || image.parts > 0) return
    const prev = this.previousOf(image.id)
    if (!prev) return this.toast('There is no photo before this one')
    const from = prev.title ?? prev.scan_id ?? prev.filename
    const place = placeOf(prev)
    if (!place) return this.toast(`The photo before this one (${from}) has no place`)
    if (image.place != null && placeKey(image.place) === placeKey(place.name)) {
      return this.toast(`This photo is at ${place.name} already`)
    }
    await this.setPlace(image, place)
    this.toast(`Put it at ${place.name}, like the photo before (${from})`, 'success')
  }

  /// Spell a place differently on every photo. A name another place has
  /// already merges the two, after asking.
  async renamePlace(from: string, to: string) {
    const name = cleanPlace(to)
    if (!name || name === from) return false
    try {
      let r = await renamePlace(from, name, false)
      if (r.collides) {
        const ok = await this.confirm({
          title: `Merge ${from} into ${r.name}?`,
          message: `${r.name} is a place you have already. Merging makes them one place, spelled “${name}”, on all its photos. ${from} has ${plural(r.photos, 'photo')}.`,
          confirmLabel: 'Merge',
        })
        if (!ok) return false
        r = await renamePlace(from, name, true)
      }
      if (this.filters.place && placeKey(this.filters.place) === placeKey(from)) {
        this.filters = { ...this.filters, place: r.name }
      }
      await this.refresh()
      this.toast(r.merged ? `Merged into ${r.name}` : `Renamed to ${r.name}`, 'success')
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Change what is given for the targets; a null title or caption is left as it is.
  async editTargets(
    year: number | null,
    month: number | null,
    precision: Precision,
    title: string | null,
    caption: string | null,
  ) {
    const ids = this.targetIds
    if (!ids.length) return
    try {
      await bulkUpdate(ids, year, month, precision, title, caption)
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
      if (last.year != null) await bulkUpdate(ids, last.year, last.month, last.date_precision, null, null)
      if (last.folder) await setFolder(ids, last.folder)
      if (advance && nextId != null) this.click(nextId)
      await this.refresh()
      if (ids.length > 1) this.toast(`Dated ${plural(ids.length, 'photo')}`, 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  /// Turn the scan of the back of a print, which is filed turned the same way.
  rotateBack(front: Image, clockwise: boolean) {
    return front.back_id == null ? undefined : this.rotateIds([front.back_id], clockwise)
  }

  /// Rotate the selection, or the back of the print the large view is showing.
  rotateTargets(clockwise: boolean) {
    const back = this.seeingBack ? this.focused?.back_id : null
    return this.rotateIds(back != null ? [back] : this.targetIds, clockwise)
  }

  /// Mirror the selection: a slide scanned back to front reads the right way again.
  async mirrorTargets() {
    if (this.seeingBack) return this.toast('The back of a print can only be turned')
    const ids = this.targetIds
    if (!ids.length) return
    try {
      const n = await bulkMirror(ids)
      this.bustThumbs()
      await this.refresh()
      if (n < ids.length) this.toast(`${plural(ids.length - n, 'photo')} could not be mirrored`, 'error')
    } catch (e) {
      this.fail(e)
    }
  }

  private async rotateIds(ids: number[], clockwise: boolean) {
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

  // ── Backs of prints ─────────────────────────────────────────────────────────

  /// Flip the large view between a print and its back. From the grid, open the
  /// large view on the back.
  flip(id?: number) {
    if (this.editing || this.view === 'duplicates' || this.view === 'check') return
    if (this.view === 'loupe' && this.showBack) {
      this.showBack = false
      return
    }
    if (this.view !== 'loupe' && id == null && this.selected.size > 1) return
    const img = id != null ? this.images.find((i) => i.id === id) : this.focused
    if (!img) return
    if (img.back_id == null) return this.toast('This photo has no back linked')
    this.showBack = true
    if (this.view !== 'loupe') this.openLoupe(img.id)
  }

  /// The selected photos in the order the grid lists them.
  get selectedInOrder(): Image[] {
    return this.images.filter((i) => this.selected.has(i.id))
  }

  /// Whether a photo can be a print with a back, or a back.
  loose(img: Image) {
    return img.parts === 0 && img.back_id == null && img.back_of == null
  }

  private named(img: Image) {
    return img.title ?? img.scan_id ?? img.filename
  }

  /// Make `back` the back of `front`: a scan of the other side of the print.
  async linkBack(front: Image, back: Image) {
    if (this.busy) return this.toast('Wait for the restore to finish first')
    if (front.id === back.id) return this.toast('A photo cannot be its own back', 'error')
    if (!this.loose(front) || !this.loose(back)) {
      return this.toast('A scan that was split, or that already has a back or is one, cannot be linked', 'error')
    }
    if (back.organized_path) {
      const ok = await this.confirm({
        title: 'Use a filed scan as a back?',
        message: `${this.named(back)} has a copy in the archive. A back is only filed as a copy of its scan next to its print, so that copy and every step on it are removed. The scan itself is not touched.`,
        confirmLabel: 'Use as a back',
        danger: true,
      })
      if (!ok) return
    }
    try {
      await linkBack(front.id, back.id)
      invalidateThumb(back.id)
      this.click(front.id)
      await this.refresh()
      this.toast(`${this.named(back)} is now the back of ${this.named(front)}`, 'success', {
        label: 'Unlink',
        run: () => this.unlinkBack(front.id),
      })
    } catch (e) {
      this.fail(e)
      await this.refresh()
    }
  }

  /// With two photos selected: the second, in the grid's order, is the back of the first.
  linkSelected(swap = false) {
    const [a, b] = this.selectedInOrder
    if (this.selected.size !== 2 || !a || !b) return
    return swap ? this.linkBack(b, a) : this.linkBack(a, b)
  }

  /// The photo is the back of the one before it in the list.
  linkToPrevious(image: Image) {
    const prev = this.previousOf(image.id)
    if (!prev) return this.toast('There is no photo before this one')
    return this.linkBack(prev, image)
  }

  /// The back is a photo of its own again, in the inbox.
  async unlinkBack(frontId: number) {
    const back = this.images.find((i) => i.id === frontId)?.back_id
    try {
      await unlinkBack(frontId)
      if (back != null) invalidateThumb(back)
      this.showBack = false
      this.thumbVersion++
      await this.refresh()
      this.toast('Unlinked: the back is a photo of its own again, in the inbox', 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  /// Every second selected scan becomes the back of the one before it.
  async pairSelected() {
    if (this.busy) return this.toast('Wait for the restore to finish first')
    const chosen = this.selected
    if (chosen.size < 2 || chosen.size % 2) return this.toast('Select an even number of scans to pair them')
    try {
      const order = (await listImageIds(this.filters)).filter((id) => chosen.has(id))
      const photos = new Map(this.images.map((i) => [i.id, i]))
      const blocked = order.filter((id) => {
        const img = photos.get(id)
        return img && !this.loose(img)
      })
      if (blocked.length) {
        return this.toast(`${plural(blocked.length, 'selected photo')} cannot be paired: split scans, and photos that have a back or are one`, 'error')
      }
      const pairs = order.length / 2
      const what = pairs === 1 ? '1 print with its back' : `${pairs} prints with their backs`
      const [first, second] = [photos.get(order[0]), photos.get(order[1])]
      const filed = order.filter((id, i) => i % 2 === 1 && photos.get(id)?.organized_path).length
      const ok = await this.confirm({
        title: `Pair ${what}?`,
        message:
          'In the order of the grid, every second scan becomes the back of the one before it' +
          (first && second ? `: ${this.named(second)} the back of ${this.named(first)}, and so on.` : '.') +
          ' The backs leave the grid and are shown with their prints. ' +
          (filed ? `${plural(filed, 'back')} already filed lose that copy. ` : '') +
          'Sort by file name first if the scans are numbered in the order the scanner made them.',
        confirmLabel: `Pair ${pairs}`,
      })
      if (!ok) return
      await pairBacks(order)
      const fronts = order.filter((_, i) => i % 2 === 0)
      for (const id of order.filter((_, i) => i % 2 === 1)) invalidateThumb(id)
      this.clearSelection()
      this.click(fronts[0])
      await this.refresh()
      this.toast(`Paired ${what}`, 'success', {
        label: 'Undo',
        run: async () => {
          for (const id of fronts) await unlinkBack(id).catch(() => null)
          this.bustThumbs()
          await this.refresh()
        },
      })
    } catch (e) {
      this.fail(e)
      await this.refresh()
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

  /// Split a scan into the photos at `regions` and move on to the first one;
  /// resolves to whether it worked.
  async splitImage(id: number, regions: Region[]) {
    const img = this.images.find((i) => i.id === id)
    if (img?.organized_path) {
      const ok = await this.confirm({
        title: 'Split a scan that is already filed?',
        message:
          'Its copy in the archive, with every step on it, is replaced by the photos cut from the scan. The photos can be rejoined later, but the old copy does not come back.',
        confirmLabel: 'Split',
        danger: true,
      })
      if (!ok) return false
    }
    try {
      const photos = await splitScan(id, regions)
      invalidateThumb(id)
      this.thumbVersion++
      this.click(photos[0].id)
      await this.refresh(photos[0])
      this.toast(`Split into ${plural(photos.length, 'photo')}`, 'success')
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Put a split scan back together. When some of its photos were worked on,
  /// that is asked about first.
  async rejoin(scanId: number) {
    try {
      let r = await rejoinScan(scanId, false)
      if (!r.rejoined) {
        const ok = await this.confirm({
          title: 'Rejoin the scan?',
          message: `${r.edited === r.photos ? (r.photos === 1 ? 'The photo' : `All ${r.photos} photos`) : `${r.edited} of ${r.photos} photos`} cut from it ${r.edited === 1 ? 'was' : 'were'} worked on since: filed, restored, or given a date, title or folder of their own. Rejoining removes ${r.photos === 1 ? 'it' : 'them'} with that work and puts the whole scan back in the inbox. The scan file itself is never touched.`,
          confirmLabel: 'Rejoin',
          danger: true,
        })
        if (!ok) return false
        r = await rejoinScan(scanId, true)
      }
      this.bustThumbs()
      const scan = await getImage(scanId)
      if (this.filters.parent != null) await this.show({ status: 'new' })
      else {
        this.focusedId = scanId
        this.selected = new Set([scanId])
        await this.refresh(scan ?? undefined)
        if (this.filters.split && this.counts.split_scans === 0) await this.show({ status: 'new' })
      }
      if (this.view !== 'loupe' && scan && this.images.some((i) => i.id === scanId)) this.click(scanId)
      this.toast(`Rejoined ${plural(r.photos, 'photo')} into the scan`, 'success')
      return true
    } catch (e) {
      this.fail(e)
      return false
    }
  }

  /// Go to the whole scan a photo was cut from.
  async showScan(photo: Image) {
    if (photo.parent_id == null) return
    try {
      const scan = await getImage(photo.parent_id)
      if (!scan) return
      await this.show({ split: true })
      this.click(scan.id)
      this.openLoupe(scan.id)
    } catch (e) {
      this.fail(e)
    }
  }

  /// List the photos cut from a split scan.
  showParts(scan: Image) {
    this.scanName = scan.scan_id ?? scan.filename.replace(/\.[^.]*$/, '')
    return this.show({ parent: scan.id })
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
          splitScans: 0,
          splitPhotos: 0,
          left: 0,
          inColour: 0,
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
        if (this.activeTask?.steps[e.image_id] !== CHECK_STEP) {
          invalidateThumb(e.image_id)
          this.thumbVersion++
          this.refreshSoon()
        }
        if (this.activeTask) {
          delete this.activeTask.steps[e.image_id]
          this.activeTask.completed = e.completed
          this.activeTask.failed = e.failed
        }
        break
      }
      case 'image_split':
        if (!this.activeTask) break
        if (e.photos > 0) {
          this.activeTask.splitScans++
          this.activeTask.splitPhotos += e.photos
        } else this.activeTask.left++
        break
      case 'image_in_colour':
        if (this.activeTask) this.activeTask.inColour++
        break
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
  restore(ids: number[], steps: string[], force = false) {
    return this.run(ids, ['organize', ...steps], force, (t) => {
      const kept = t.inColour ? ` · ${t.inColour} already in colour, left as they are` : ''
      const done = `${plural(t.completed, 'photo')} done${kept}`
      const review = t.completed && !this.reviewing ? { label: 'Review', run: () => this.startReview({ only: ids }) } : undefined
      if (t.status === 'cancelled') this.toast(`Stopped · ${t.completed} of ${t.total} done${kept}`, 'info', review)
      else if (t.failed) this.toast(`${done} · ${t.failed} failed`, 'error', review)
      else this.toast(done, 'success', review)
    })
  }

  /// Look for scans with several photos among `ids` and split those that clearly
  /// show two or more prints. The others are left alone.
  splitMany(ids: number[]) {
    return this.run(ids, [SPLIT_STEP], false, (t) => {
      const made = `Split ${plural(t.splitScans, 'scan')} into ${plural(t.splitPhotos, 'photo')}`
      const rest = t.left ? ` · ${t.left} left alone` : ''
      if (t.status === 'cancelled') this.toast(`Stopped · ${made}${rest}`)
      else if (t.failed) this.toast(`${made}${rest} · ${t.failed} could not be read`, 'error')
      else if (t.splitScans === 0)
        this.toast('No scan clearly showed several photos. Open one and press S to mark them by hand.')
      else this.toast(`${made}${rest}`, 'success')
    })
  }

  /// Write the filed photos that are in another format again in the archive
  /// format. Their steps and undo history stay.
  async convertArchive() {
    const ids = [...this.convertible]
    const target = ARCHIVE_FORMATS.find((f) => f.key === this.settings?.archive_format)
    if (this.busy || !target || ids.length === 0) return
    const lossy = target.key === 'jpeg'
    const ok = await this.confirm({
      title: `Convert ${plural(ids.length, 'photo')} to ${target.label}?`,
      message: `${ids.length === 1 ? 'It is' : 'They are'} written again as ${target.label} from how ${ids.length === 1 ? 'it looks' : 'they look'} now, and the old file${ids.length === 1 ? ' is' : 's are'} removed. Every step stays and can still be undone.${lossy ? ' JPEG loses a little quality, and what it loses does not come back.' : ' The files take more disk space.'} Your scans are not touched. You can stop it, and convert back the same way.`,
      confirmLabel: 'Convert',
      danger: lossy,
    })
    if (!ok) return
    this.settingsOpen = false
    await this.run(ids, [CONVERT_STEP], false, (t) => {
      const done = `${plural(t.completed, 'photo')} converted to ${target.label}`
      if (t.status === 'cancelled') this.toast(`Stopped · ${done}`)
      else if (t.failed) this.toast(`${done} · ${t.failed} failed`, 'error')
      else this.toast(done, 'success')
    })
    await this.refreshConvertible()
  }

  /// Look for new scans and read every file of the archive.
  async checkArchive() {
    if (this.busy || this.checking) return
    this.checking = true
    const channel = new Channel<ProgressEvent>()
    channel.onmessage = (e) => this.onProgress(e)
    try {
      this.archiveCheck = await checkArchive(channel)
    } catch (e) {
      this.fail(e)
    } finally {
      await this.runEnded()
      this.checking = false
    }
  }

  /// Open one photo in the large view, whatever is listed now.
  async openPhoto(id: number) {
    try {
      const image = await getImage(id)
      if (!image) return this.toast('This photo is not in the library any more')
      await this.show()
      this.click(id)
      this.view = 'loupe'
      await this.refresh(image)
    } catch (e) {
      this.fail(e)
    }
  }

  async refreshFaces() {
    try {
      this.faces = await faceOverview()
    } catch (e) {
      this.fail(e)
    }
  }

  /// Make sure the models `keys` name are on this computer, asking first when one
  /// has to be downloaded, since `why` is a reason to. Returns whether they are.
  private async ensureModels(keys: string[], why: string): Promise<boolean> {
    const missing = (await listModels()).filter((m) => keys.includes(m.key) && !m.downloaded)
    if (missing.length === 0) return true
    const ok = await this.confirm({
      title: `Download ${plural(missing.length, 'model')}?`,
      message: `${why} It needs ${missing.map((m) => `${m.label} (about ${m.approx_mb} MB)`).join(' and ')}, downloaded once and run on this computer; no photo leaves it.`,
      confirmLabel: 'Download and continue',
      danger: false,
    })
    return ok === true && (await this.downloadModelFiles(missing.map((m) => m.key)))
  }

  /// Look for the faces on the filed photos among `only` (all of them when left
  /// out) that were not looked at yet or were edited since. Nothing about the
  /// photos changes, and it can be stopped and continued later.
  async findFaces(only?: number[]) {
    if (this.busy) return
    try {
      const todo = await facesTodo(only ?? null)
      const ids = [...todo.new, ...todo.stale]
      if (ids.length === 0) {
        this.toast('Faces were looked for on every one of these photos already')
        return
      }
      const licence =
        'Faces are found and compared on this computer only. The recognition model is InsightFace’s, which says its pretrained models are for non-commercial research purposes only; the README has the details.'
      if (!(await this.ensureModels(FACE_MODELS, licence))) return
      let last: ActiveTask | null = null
      await this.run(ids, [FIND_FACES_STEP], false, (t) => (last = t))
      this.forgetFaceGroups()
      await this.refreshFaces()
      const t = last as ActiveTask | null
      if (!t) return
      const looked = `Looked for faces on ${plural(t.completed, 'photo')}`
      const found = this.faces ? ` · ${plural(this.faces.faces, 'face')} in all` : ''
      if (t.status === 'cancelled') this.toast(`Stopped · ${looked}${found}`)
      else if (t.failed) this.toast(`${looked} · ${t.failed} could not be read`, 'error')
      else this.toast(`${looked}${found}`, 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  /// Delete every face and every number the recognition made of one, after asking.
  async forgetAllFaces() {
    if (this.busy) return
    const ok = await this.confirm({
      title: 'Forget all faces?',
      message:
        'Every face, every number kept to recognise it and every small picture of a face is deleted from the library, and the boxes of named faces are taken out of the archive copies. The people named on your photos stay, and the faces can be looked for again.',
      confirmLabel: 'Forget all faces',
      danger: true,
    })
    if (!ok) return
    try {
      const n = await forgetFaces()
      this.forgetFaceGroups()
      void clearFaceCache()
      await this.refreshFaces()
      this.toast(n === 1 ? 'Forgot 1 face' : `Forgot ${n} faces`, 'success')
    } catch (e) {
      this.fail(e)
    }
  }

  toggleFaces() {
    this.showFaces = !this.showFaces
    if (this.showFaces) this.refreshFaces()
  }

  /// The groups of faces were made from faces that have changed since.
  private forgetFaceGroups() {
    this.faceGroups = null
    this.ignoredFaces = null
    if (this.view === 'faces') this.loadFaceGroups()
  }

  /// Show the faces nobody has named, in groups.
  openFaces() {
    this.view = 'faces'
    this.refreshFaces()
    if (!this.faceGroups) this.loadFaceGroups()
  }

  /// Work out the groups of faces nobody has named (or, with `ignored`, of the faces set aside).
  async loadFaceGroups(ignored = false) {
    if (this.groupingFaces) return
    this.groupingFaces = true
    try {
      const groups = await faceGroups(ignored)
      if (ignored) this.ignoredFaces = groups
      else this.faceGroups = groups
    } catch (e) {
      this.fail(e)
    } finally {
      this.groupingFaces = false
    }
  }

  /// The groups without these faces; a group they leave empty is gone.
  private withoutFaces(groups: FaceGroup[] | null, ids: number[]) {
    if (!groups) return null
    const gone = new Set(ids)
    return groups
      .map((g) => {
        const faces = g.faces.filter((f) => !gone.has(f))
        // What is left of a group is no longer the group that was guessed about.
        return faces.length === g.faces.length ? g : { id: Math.min(...faces), faces, guess: null }
      })
      .filter((g) => g.faces.length > 0)
      .sort((a, b) => b.faces.length - a.faces.length || a.id - b.id)
  }

  /// Say that these faces are `name`, on each of their photos, as a task that can be
  /// stopped. The groups are left as they are but without these faces, unless some
  /// of them could not be named.
  async nameFaceGroup(name: string, ids: number[]) {
    let last: ActiveTask | null = null
    await this.run(
      ids,
      [NAME_FACES_STEP],
      false,
      (t) => {
        last = t
        const named = `${cleanName(name)} on ${plural(t.completed, 'photo')}`
        if (t.status === 'cancelled') this.toast(`Stopped · ${named}`)
        else if (t.failed) this.toast(`${named} · ${t.failed} could not be named, they were edited since`, 'error')
        else this.toast(named, 'success')
      },
      (c) => nameFaces(name, ids, c),
    )
    const t = last as ActiveTask | null
    if (t?.status === 'completed' && t.failed === 0) this.faceGroups = this.withoutFaces(this.faceGroups, ids)
    else this.faceGroups = null
    await this.refreshFaces()
    if (!this.faceGroups && this.view === 'faces') this.loadFaceGroups()
  }

  /// Set these faces aside as not being a person, or take them back.
  async setFacesAside(ids: number[], aside: boolean) {
    try {
      await ignoreFaces(ids, aside)
      if (aside) {
        this.faceGroups = this.withoutFaces(this.faceGroups, ids)
        this.ignoredFaces = null
      } else {
        this.ignoredFaces = this.withoutFaces(this.ignoredFaces, ids)
        this.faceGroups = null
      }
      await this.refreshFaces()
    } catch (e) {
      this.fail(e)
    }
  }

  private async run(
    ids: number[],
    steps: string[],
    force: boolean,
    report: (t: ActiveTask) => void,
    start: (channel: Channel<ProgressEvent>) => Promise<unknown> = (c) => startBatch(ids, steps, force, c),
  ) {
    if (this.busy || ids.length === 0) return
    const channel = new Channel<ProgressEvent>()
    channel.onmessage = (e) => this.onProgress(e)
    try {
      await start(channel)
      if (this.activeTask) report(this.activeTask)
    } catch (e) {
      this.fail(e)
    } finally {
      await this.runEnded()
    }
  }

  private runEnded(keep?: Image) {
    this.bustThumbs()
    this.processingIds = new Set()
    this.activeTask = null
    return Promise.all([this.loadTasks(), this.refresh(keep)])
  }

  /// An agent works on the library past this window: show what it does.
  private followAgent() {
    listen<number[]>('agent-changed', (e) => {
      for (const id of e.payload) invalidateThumb(id)
      this.thumbVersion++
      this.refresh(this.focused ?? undefined)
    })
    listen<ProgressEvent>('agent-progress', (e) => this.onProgress(e.payload))
    listen<string | null>('agent-finished', async (e) => {
      const t = this.activeTask
      if (e.payload) this.fail(e.payload)
      else if (t) {
        const failed = t.failed ? ` · ${t.failed} failed` : ''
        const review = t.completed && !this.reviewing ? { label: 'Review', run: () => this.startReview() } : undefined
        this.toast(`Your agent did ${plural(t.completed, 'photo')}${failed}`, t.failed ? 'error' : 'success', review)
      }
      await this.runEnded(this.focused ?? undefined)
    })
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
