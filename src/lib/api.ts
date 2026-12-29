import { Channel, invoke } from '@tauri-apps/api/core'
import type { Precision } from './dates'
import type {
  AgentAccess,
  AppSettings,
  ArchiveCheck,
  ArchiveFormat,
  CropRect,
  Detection,
  DuplicateGroup,
  FaceGroup,
  FaceOverview,
  FaceTodo,
  FilterCountItem,
  FilterCounts,
  Freed,
  Image,
  ImageFilters,
  ImageListResponse,
  ImageTimeline,
  ModelEvent,
  ModelStatus,
  PhotoFaces,
  PlaceInfo,
  PlaceSuggestion,
  ProgressEvent,
  Region,
  Rejoin,
  Renamed,
  Review,
  Suggestion,
  Task,
} from './types'

export const getSettings = () => invoke<AppSettings>('get_settings')

export const pickSourceFolder = () =>
  invoke<AppSettings | null>('pick_source_folder')

export const setSourceFolder = (path: string) =>
  invoke<AppSettings | null>('set_source_folder', { path })

export const scanSource = () => invoke<number>('scan_source')

export const listImages = (filters: ImageFilters, page: number, perPage: number) =>
  invoke<ImageListResponse>('list_images', { filters, page, perPage })

export const imageStats = (filters: ImageFilters) =>
  invoke<FilterCounts>('image_stats', { filters })

export const getImage = (id: number) => invoke<Image | null>('get_image', { id })
export const listImageIds = (filters: ImageFilters) => invoke<number[]>('list_image_ids', { filters })

export function startBatch(imageIds: number[], steps: string[], force: boolean, onEvent: Channel<ProgressEvent>) {
  return invoke<Task>('start_batch', { imageIds, steps, force, onEvent })
}

export const cancelTask = (taskId: number) => invoke<boolean>('cancel_task', { taskId })
export const listTasks = () => invoke<Task[]>('list_tasks')
export const imageTimeline = (id: number) => invoke<ImageTimeline>('image_timeline', { id })

export const bulkRotate = (ids: number[], clockwise: boolean) =>
  invoke<number>('bulk_rotate', { ids, clockwise })

export const bulkMirror = (ids: number[]) => invoke<number>('bulk_mirror', { ids })

export const manualCrop = (id: number, angle: number, rect: CropRect) =>
  invoke<Image>('manual_crop', { id, angle, rect })

export const looksLikeNegative = (id: number) => invoke<boolean>('looks_like_negative', { id })
export const archiveDepth = (id: number) => invoke<number | null>('archive_depth', { id })
export const detectRegions = (id: number) => invoke<Detection>('detect_regions', { id })
export const splitScan = (id: number, regions: Region[]) => invoke<Image[]>('split_scan', { id, regions })
export const rejoinScan = (id: number, force: boolean) => invoke<Rejoin>('rejoin_scan', { id, force })

export const setFolder = (ids: number[], folder: string | null) =>
  invoke<number>('set_folder', { ids, folder })

export const undoImage = (id: number) => invoke<Image>('undo_image', { id })
export const goToStep = (id: number, seq: number) => invoke<Image>('go_to_step', { id, seq })
export const clearHistory = (ids: number[]) => invoke<number>('clear_history', { ids })
export const cleanUpGood = () => invoke<Freed>('clean_up_good')
export const redoImage = (id: number) => invoke<Image>('redo_image', { id })
export const setReview = (ids: number[], review: Review | null) => invoke<number>('set_review', { ids, review })
export const resetImages = (ids: number[]) => invoke<number>('reset_images', { ids })

export const updateImage = (
  id: number,
  year: number | null,
  month: number | null,
  precision: Precision,
  title: string | null,
  caption: string | null,
) => invoke<Image>('update_image', { id, year, month, precision, title, caption })

export const setPeople = (id: number, names: string[]) => invoke<Image>('set_people', { id, names })
export const addPeople = (ids: number[], names: string[]) => invoke<number>('add_people', { ids, names })
export const removePeople = (ids: number[], names: string[]) => invoke<number>('remove_people', { ids, names })
export const peopleOn = (ids: number[]) => invoke<FilterCountItem[]>('people_on', { ids })
export const renamePerson = (from: string, to: string, force: boolean) =>
  invoke<Renamed>('rename_person', { from, to, force })

export const setPlace = (id: number, place: PlaceInfo | null) => invoke<Image>('set_place', { id, place })
export const bulkSetPlace = (ids: number[], place: PlaceInfo | null) => invoke<number>('bulk_set_place', { ids, place })
export const placesOn = (ids: number[]) => invoke<FilterCountItem[]>('places_on', { ids })
export const suggestPlaces = (query: string) => invoke<PlaceSuggestion[]>('suggest_places', { query })
export const parsePosition = (text: string) => invoke<[number, number] | null>('parse_position', { text })
export const movePlace = (name: string, position: [number, number] | null) =>
  invoke<number>('move_place', { name, position })
export const renamePlace = (from: string, to: string, force: boolean) =>
  invoke<Renamed>('rename_place', { from, to, force })

export const bulkUpdate = (
  ids: number[],
  year: number | null,
  month: number | null,
  precision: Precision,
  title: string | null,
  caption: string | null,
) => invoke<number>('bulk_update', { ids, year, month, precision, title, caption })

export const bulkDelete = (ids: number[], withBacks = false) => invoke<number>('bulk_delete', { ids, withBacks })

export const linkBack = (front: number, back: number) => invoke<Image>('link_back', { front, back })
export const pairBacks = (ids: number[]) => invoke<number>('pair_backs', { ids })
export const unlinkBack = (front: number) => invoke<Image>('unlink_back', { front })

export async function getVariant(id: number, variant: string): Promise<string> {
  const buf = await invoke<ArrayBuffer>('get_variant', { id, variant })
  const png = new Uint8Array(buf.slice(0, 4))[1] === 0x50
  return URL.createObjectURL(new Blob([buf], { type: png ? 'image/png' : 'image/jpeg' }))
}

export const scanDuplicates = () => invoke<number>('scan_duplicates')
export const findDuplicates = (threshold: number) =>
  invoke<DuplicateGroup[]>('find_duplicates', { threshold })
export const checkArchive = (onEvent: Channel<ProgressEvent>) => invoke<ArchiveCheck>('check_archive', { onEvent })
export const pickOutputFolder = () => invoke<AppSettings | null>('pick_output_folder')
export const updateSettings = (patch: { thumbnailSize?: number; archiveFormat?: ArchiveFormat }) =>
  invoke<AppSettings>('update_settings', patch)
export const agentAccess = () => invoke<AgentAccess>('agent_access')
export const setAgentAccess = (enabled: boolean) => invoke<AgentAccess>('set_agent_access', { enabled })

export const convertiblePhotos = () => invoke<number[]>('convertible_photos')

export const listModels = () => invoke<ModelStatus[]>('list_models')
export const modelsDir = () => invoke<string>('models_dir')
export const logDir = () => invoke<string>('log_dir')
export const openLogDir = () => invoke<void>('open_log_dir')
export const openOutputDir = () => invoke<void>('open_output_dir')
export const revealImage = (id: number) => invoke<void>('reveal_image', { id })
export function downloadModels(keys: string[] | null, onEvent: Channel<ModelEvent>) {
  return invoke<void>('download_models', { keys, onEvent })
}

export const faceOverview = () => invoke<FaceOverview>('face_overview')
export const facesTodo = (ids: number[] | null) => invoke<FaceTodo>('faces_todo', { ids })
export const forgetFaces = () => invoke<number>('forget_faces')
export const suggestNames = (id: number) => invoke<Suggestion[]>('suggest_names', { id })
export const nameFace = (id: number, faceId: number, name: string) =>
  invoke<Image>('name_face', { id, faceId, name })
export const unnameFace = (id: number, faceId: number) => invoke<void>('unname_face', { id, faceId })

export const faceGroups = (ignored: boolean) => invoke<FaceGroup[]>('face_groups', { ignored })
export const ignoreFaces = (faces: number[], ignored: boolean) => invoke<void>('ignore_faces', { faces, ignored })
export function nameFaces(name: string, faces: number[], onEvent: Channel<ProgressEvent>) {
  return invoke<Task>('name_faces', { name, faces, onEvent })
}
export const photoFaces = (id: number) => invoke<PhotoFaces>('photo_faces', { id })
