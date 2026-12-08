import { invoke } from '@tauri-apps/api/core'

const cache = new Map<number, string>()
const pending = new Map<number, Promise<string>>()

export async function thumbUrl(id: number): Promise<string> {
  const hit = cache.get(id)
  if (hit) return hit
  const running = pending.get(id)
  if (running) return running
  const p: Promise<string> = invoke<ArrayBuffer>('get_thumbnail', { id })
    .then((buf) => {
      const url = URL.createObjectURL(new Blob([buf], { type: 'image/jpeg' }))
      if (pending.get(id) === p) cache.set(id, url)
      return url
    })
    .finally(() => {
      if (pending.get(id) === p) pending.delete(id)
    })
  pending.set(id, p)
  return p
}

export function invalidateThumb(id: number) {
  pending.delete(id)
  const url = cache.get(id)
  if (url) {
    URL.revokeObjectURL(url)
    cache.delete(id)
  }
}

export function clearThumbCache() {
  for (const url of cache.values()) URL.revokeObjectURL(url)
  cache.clear()
  pending.clear()
}

const faces = new Map<number, Promise<string>>()

/// The small picture of a face. Kept for as long as the app runs: they are a few
/// kilobytes each.
export function faceUrl(id: number): Promise<string> {
  let p = faces.get(id)
  if (!p) {
    p = invoke<ArrayBuffer>('get_face_crop', { id }).then((buf) =>
      URL.createObjectURL(new Blob([buf], { type: 'image/jpeg' })),
    )
    p.catch(() => faces.delete(id))
    faces.set(id, p)
  }
  return p
}

export async function clearFaceCache() {
  const urls = await Promise.allSettled([...faces.values()])
  for (const u of urls) if (u.status === 'fulfilled') URL.revokeObjectURL(u.value)
  faces.clear()
}
