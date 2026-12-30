import type { Precision } from './dates'

export interface Image {
  id: number
  source_path: string
  filename: string
  scan_id: string | null
  file_size: number | null
  width: number | null
  height: number | null
  year: number | null
  month: number | null
  date_precision: Precision
  title: string | null
  /// Free text about the photo, written into its copy in the archive.
  caption: string | null
  status: string
  organized_path: string | null
  enhanced_path: string | null
  thumbnail_path: string | null
  phash: string | null
  folder: string | null
  history_pos: number
  error: string | null
  created_at: string
  updated_at: string
  /// The scan this photo was cut from, when it came from a scan with several.
  parent_id: number | null
  /// Which photo of that scan it is, counting from 1.
  split_index: number | null
  split_region: string | null
  base_path: string | null
  /// How many photos were cut from this one; above 0 it is a split scan.
  parts: number
  /// Who is on the photo, in the order added.
  people: string[]
  /// Where it was taken: the name of its place, and what is known of the place.
  place: string | null
  place_lat: number | null
  place_lon: number | null
  place_city: string | null
  place_state: string | null
  place_country: string | null
  /// The print this scan is the back of. A back is only reached from its print.
  back_of: number | null
  /// The scan that is the back of this print.
  back_id: number | null
  /// Quarter turns clockwise a back is shown and filed turned by.
  turn: number
  /// How the photo came out, once checked as it is now. An edit of the picture clears it.
  review: Review | null
}

export type Review = 'good' | 'redo'

export interface ImageFilters {
  year?: number | null
  /// The first year of a decade: photos dated to just that decade.
  decade?: number | null
  month?: number | null
  status?: string | null
  step?: string | null
  folder?: string | null
  /// Photos this person is on.
  person?: string | null
  /// Photos taken at the place with this name.
  place?: string | null
  search?: string | null
  sort?: string | null
  year_unknown: boolean
  /// Only the scans that were split, which every other list leaves out.
  split?: boolean
  /// Only the photos cut from this scan.
  parent?: number | null
  /// Photos marked good or to redo, or the filed ones nobody has checked.
  review?: Review | 'todo' | null
  /// Only these photos: the ones being reviewed.
  ids?: number[] | null
}

export interface TimelineStep {
  seq: number
  label: string
  created_at: string
  available: boolean
}

/// A photo's undo stack; steps with `seq > pos` are currently undone.
export interface ImageTimeline {
  pos: number
  steps: TimelineStep[]
  base_available: boolean
}

/// A photo's place on a scan: see `regions.ts`.
export interface Region {
  x: number
  y: number
  w: number
  h: number
  angle: number
}

/// A region the detection found; `confident` says it looks like a whole print.
export interface Found {
  region: Region
  confident: boolean
}

export interface Detection {
  width: number
  height: number
  regions: Found[]
}

/// What deleting stored earlier states freed.
export interface Freed {
  photos: number
  bytes: number
}

/// The answer to undoing a split. When some photos were worked on, nothing
/// happens until it is asked again with `force`.
export interface Rejoin {
  rejoined: boolean
  photos: number
  edited: number
}

/// A place as the field holds it and the file keeps it: a name, and its
/// position and the town it is in when they are known.
export interface PlaceInfo {
  name: string
  lat: number | null
  lon: number | null
  city: string | null
  state: string | null
  country: string | null
}

/// What the place field offers: a place used before, with how many photos are
/// there, or a town, with none.
export interface PlaceSuggestion {
  place: PlaceInfo
  photos: number | null
}

/// What renaming a person or a place came to; see `renamePerson`.
export interface Renamed {
  name: string
  /// Someone else already has that name, so nothing changed yet.
  collides: boolean
  merged: boolean
  /// How many photos the renamed person is on.
  photos: number
}

/// A crop as fractions of the turned frame; see `crop.ts`.
export interface CropRect {
  x: number
  y: number
  w: number
  h: number
}

export interface ImageListResponse {
  images: Image[]
  total: number
  page: number
  per_page: number
}

export interface FilterCountItem {
  value: string
  count: number
}

export interface FilterCounts {
  years: FilterCountItem[]
  months: FilterCountItem[]
  statuses: FilterCountItem[]
  /// The filed photos by what their check came to: good, redo or todo.
  reviews: FilterCountItem[]
  steps: FilterCountItem[]
  folders: FilterCountItem[]
  /// Everyone on a photo, the most photographed first.
  people: FilterCountItem[]
  /// Every place a photo was taken at, the most photographed first.
  places: FilterCountItem[]
  total: number
  /// Scans that were split into photos; they are not part of any other count.
  split_scans: number
}

export type ArchiveFormat = 'jpeg' | 'tiff' | 'png'

export const ARCHIVE_FORMATS: { key: ArchiveFormat; label: string; ext: string; hint: string }[] = [
  {
    key: 'jpeg',
    label: 'JPEG',
    ext: 'jpg',
    hint: 'Small files that every photo library reads. Each step saves the photo again and loses a little quality.',
  },
  {
    key: 'tiff',
    label: 'TIFF',
    ext: 'tif',
    hint: 'Loses nothing, however many steps a photo goes through, but the files are several times bigger. Photo libraries read them, with fewer previews.',
  },
  {
    key: 'png',
    label: 'PNG',
    ext: 'png',
    hint: 'Loses nothing either, and opens everywhere, but the files are several times bigger than JPEG.',
  },
]

export interface AppSettings {
  source_dir: string | null
  output_dir: string | null
  thumbnail_size: number
  archive_format: ArchiveFormat
}

/// Whether an AI agent on this computer may work in the app (see `mcp.rs`).
export interface AgentAccess {
  enabled: boolean
  address: string | null
  problem: string | null
}

export interface Task {
  id: number
  status: string
  steps: string[]
  total_images: number
  completed_images: number
  failed_images: number
  error_message: string | null
  created_at: string
  started_at: string | null
  completed_at: string | null
}

/// What the archive check found; see `check.rs`.
export interface ArchiveCheck {
  /// Filed photos, and how many of them were looked at: fewer when it was stopped.
  filed: number
  checked: number
  /// Whether the scans folder was there. If not, new scans were not looked for.
  scans_found: boolean
  unfiled: UnfiledPhoto[]
  problems: ArchiveProblem[]
}

export interface UnfiledPhoto {
  id: number
  name: string
  path: string
  /// Why the last attempt to file it failed.
  error: string | null
  scan_missing: boolean
}

export interface ArchiveProblem {
  id: number
  name: string
  part: 'photo' | 'upscale' | 'back'
  path: string
  /// What is wrong with the file; null when it is missing.
  damage: string | null
}

export interface DuplicateGroup {
  /// Best quality first.
  images: Image[]
  distance: number
}

export type ProgressEvent =
  | { type: 'task_started'; task_id: number; total: number }
  | { type: 'image_started'; task_id: number; image_id: number }
  | { type: 'step_started'; task_id: number; image_id: number; step: string }
  | { type: 'step_completed'; task_id: number; image_id: number; step: string }
  | { type: 'progress'; task_id: number; image_id: number; completed: number; failed: number; total: number }
  | { type: 'image_failed'; task_id: number; image_id: number; error: string }
  | { type: 'image_split'; task_id: number; image_id: number; photos: number }
  | { type: 'image_in_colour'; task_id: number; image_id: number }
  | { type: 'task_completed'; task_id: number; status: string }

export interface ModelStatus {
  key: string
  file: string
  label: string
  approx_mb: number
  downloaded: boolean
  size_bytes: number | null
}

export type ModelEvent =
  | { type: 'started'; key: string; label: string }
  | { type: 'progress'; key: string; downloaded: number; total: number | null }
  | { type: 'finished'; key: string }
  | { type: 'failed'; key: string; error: string }
  | { type: 'all_done' }

export interface ModelDownload {
  downloaded: number
  total: number | null
  done: boolean
  error: string | null
}

export interface PipelineStep {
  key: string
  label: string
  hint: string
  icon: string
  model?: boolean
  modelKey?: string
  modelKeys?: string[]
  /// Left out of "Everything" and not remembered between visits: it changes how a
  /// photo looks, so it is only done when asked for.
  optIn?: boolean
  /// Shown under the step while it is ticked.
  note?: string
}

// Every photo is copied into the archive first ("organize", always on);
// these are the optional clean-up steps on that copy, in run order.
export const PIPELINE_STEPS: PipelineStep[] = [
  { key: 'orient', label: 'Auto-rotate', hint: 'Apply the rotation the scanner recorded', icon: 'rotateSquare' },
  {
    key: 'invert_negative',
    label: 'Invert negative',
    hint: 'Turn a film negative into a positive',
    icon: 'contrast',
    optIn: true,
    note: 'For scans of film negatives only. Every photo it is ticked for is inverted, negative or not, so it is left out of the recipes. The orange of colour film is taken from the film around the picture, or from the picture itself.',
  },
  { key: 'crop', label: 'Crop borders', hint: 'Trim scan margins and mounts, level crooked prints', icon: 'crop' },
  { key: 'auto_orient', label: 'Smart orient', hint: 'Detect which way is up', icon: 'image', model: true, modelKey: 'resnet50' },
  { key: 'deskew', label: 'Straighten', hint: 'Level photos whose lines clearly lean', icon: 'scanLine' },
  { key: 'restore_color', label: 'Restore colour', hint: 'Fix fading and contrast', icon: 'palette' },
  { key: 'remove_dust', label: 'Remove dust', hint: 'Paint out specks and hairs in calm areas', icon: 'sparkles' },
  { key: 'remove_lines', label: 'Remove scan lines', hint: 'Repair scanner streaks', icon: 'layers', model: true, modelKey: 'lama' },
  {
    key: 'colorize',
    label: 'Colourize black-and-white',
    hint: 'Adds guessed colours',
    icon: 'droplet',
    model: true,
    modelKey: 'deoldify',
    optIn: true,
    note: 'The colours are a plausible guess, not the real ones. Photos that are in colour already are left alone when you restore several at once; one photo you pick yourself is always colourized.',
  },
  { key: 'restore_faces', label: 'Restore faces', hint: 'Sharpen blurry faces', icon: 'user', model: true, modelKeys: ['scrfd', 'gfpgan'] },
  { key: 'enhance', label: 'Upscale 4×', hint: 'Slow — adds detail for printing', icon: 'wand', model: true, modelKey: 'realesrgan' },
]

const STEP_LABELS: Record<string, string> = {
  organize: 'Filed',
  rotate_left: 'Rotated left',
  rotate_right: 'Rotated right',
  mirror: 'Mirrored',
  manual_crop: 'Crop by hand',
  colorize_skipped: 'Colourize skipped, already in colour',
  split: 'Split into photos',
  convert: 'Converting',
  find_faces: 'Finding faces',
  name_faces: 'Naming faces',
  check_archive: 'Checking the archive',
}

/// The step of a batch that splits scans instead of restoring photos.
export const SPLIT_STEP = 'split'

/// The step of a batch that writes the filed photos again in the archive format.
export const CONVERT_STEP = 'convert'

/// The step of a batch that looks for the faces on photos.
export const FIND_FACES_STEP = 'find_faces'

/// The step of a batch that reads the files of the archive.
export const CHECK_STEP = 'check_archive'

/// The models finding faces needs: the detector and the recognition network.
export const FACE_MODELS = ['scrfd', 'arcface']

/// What the faces on the filed photos come to.
export interface FaceOverview {
  /// Filed photos.
  photos: number
  /// Photos whose faces were looked for, and were not moved since.
  scanned: number
  /// Photos edited since their faces were looked for.
  stale: number
  faces: number
  /// Faces big and clear enough for names to go by.
  usable: number
  /// Faces with a name linked to them.
  named: number
  /// Faces set aside as not being a person.
  ignored: number
}

/// A name a photo's faces suggest: the face is like faces linked to that person.
export interface Suggestion {
  face_id: number
  name: string
  score: number
}

/// The step of a task that names the faces of a group.
export const NAME_FACES_STEP = 'name_faces'

/// Faces that look like one person, none of them named yet.
export interface FaceGroup {
  /// The lowest id among its faces.
  id: number
  /// The faces, the most typical first. Each is on a photo of its own.
  faces: number[]
  /// A person with a name this group looks like, if that is clear.
  guess: { name: string; score: number } | null
}

/// A face of a photo, as the large view draws it.
export interface PhotoFace {
  id: number
  /// The box, in fractions of the archive copy.
  x: number
  y: number
  w: number
  h: number
  /// Big and clear enough for names to go by.
  usable: boolean
  /// Set aside as not being a person.
  ignored: boolean
  /// The name linked to the face.
  person: string | null
}

/// What is known of the faces of one photo. The faces are given only while the
/// photo is as it was when they were found.
export interface PhotoFaces {
  looked: boolean
  fresh: boolean
  width: number
  height: number
  faces: PhotoFace[]
}

/// The photos to look at for faces: never looked at, and edited since.
export interface FaceTodo {
  new: number[]
  stale: number[]
}

export function stepLabel(key: string): string {
  return STEP_LABELS[key] ?? PIPELINE_STEPS.find((s) => s.key === key)?.label ?? key
}

// The status language: where a photo is on its way into the archive.
export const STATUS: Record<string, { label: string; color: string; hint: string }> = {
  new: { label: 'New', color: 'var(--status-new)', hint: 'Not in the archive yet' },
  organized: { label: 'Filed', color: 'var(--status-organized)', hint: 'Copied into the archive as scanned' },
  restored: { label: 'Restored', color: 'var(--status-restored)', hint: 'Cleaned up and in the archive' },
  failed: { label: 'Failed', color: 'var(--status-failed)', hint: 'The last restore did not finish' },
}

// What the check of a restored photo came to.
export const REVIEW: Record<Review | 'todo', { label: string; icon: string; color: string; hint: string }> = {
  todo: { label: 'To check', icon: 'eye', color: 'var(--color-ink-dim)', hint: 'In the archive, but nobody has looked at the result yet' },
  good: { label: 'Good', icon: 'checkCircle', color: 'var(--color-success)', hint: 'Checked: came out well' },
  redo: { label: 'To redo', icon: 'refresh', color: 'var(--color-warning)', hint: 'Checked: needs another go' },
}

/// The model keys a step needs downloaded before it can run.
export function stepModelKeys(s: PipelineStep): string[] {
  return s.modelKeys ?? (s.modelKey ? [s.modelKey] : [])
}

export interface Preset {
  key: string
  label: string
  steps: string[]
  desc: string
}

// Curated bundles — a friendlier entry than the flat step checklist.
export const PRESETS: Preset[] = [
  { key: 'file', label: 'Just file', steps: [], desc: 'Copy into folders, untouched' },
  { key: 'tidy', label: 'Tidy', steps: ['orient', 'crop', 'deskew'], desc: 'Crop and straighten' },
  { key: 'restore', label: 'Restore', steps: ['crop', 'deskew', 'restore_color', 'remove_dust'], desc: 'Tidy, colour and dust' },
  {
    key: 'max',
    label: 'Everything',
    steps: PIPELINE_STEPS.filter((s) => !s.optIn).map((s) => s.key),
    desc: 'All steps but colourizing — slow',
  },
]

export const MONTHS = [
  '',
  'Januar',
  'Februar',
  'März',
  'April',
  'Mai',
  'Juni',
  'Juli',
  'August',
  'September',
  'Oktober',
  'November',
  'Dezember',
]

/// "06.1978", "1978", "c. 1975", "1970s" or null when undated.
export function dateLabel(img: { year: number | null; month: number | null; date_precision: Precision }): string | null {
  if (img.year == null) return null
  if (img.date_precision === 'circa') return `c. ${img.year}`
  if (img.date_precision === 'decade') return `${img.year}s`
  return img.month ? `${String(img.month).padStart(2, '0')}.${img.year}` : String(img.year)
}

export function fileSize(n: number): string {
  if (n < 1024 * 1024) return `${Math.round(n / 1024)} KB`
  if (n < 1024 * 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)} MB`
  return `${(n / 1024 / 1024 / 1024).toFixed(1)} GB`
}

export function plural(n: number, one: string, many = `${one}s`): string {
  return `${n} ${n === 1 ? one : many}`
}
