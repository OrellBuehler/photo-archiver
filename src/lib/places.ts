import { parsePosition } from './api'
import type { Image, PlaceInfo } from './types'

export const MAX_NAME = 100

/// The same rules as the app's own: Unicode NFC, any run of white space one
/// space, no control characters, no blank ends. Commas stay: `Bern, Schweiz`.
export function cleanPlace(raw: string): string {
  return raw
    .normalize('NFC')
    .split(/[\s\u0000-\u001f\u007f-\u009f\u200b\u2060\ufeff]+/)
    .filter(Boolean)
    .join(' ')
    .slice(0, MAX_NAME)
    .trimEnd()
}

/// What makes two places the same: the clean name with its case folded.
/// `Zürich` and `ZÜRICH` match; `Zurich` does not.
export function placeKey(raw: string): string {
  return cleanPlace(raw).toUpperCase().toLowerCase().normalize('NFC')
}

/// Where a photo was taken, or null.
export function placeOf(image: Image): PlaceInfo | null {
  if (image.place == null) return null
  return {
    name: image.place,
    lat: image.place_lat,
    lon: image.place_lon,
    city: image.place_city,
    state: image.place_state,
    country: image.place_country,
  }
}

const round = (x: number) => Number(x.toFixed(6)).toString()

export const formatPosition = (lat: number, lon: number) => `${round(lat)}, ${round(lon)}`

/// The town, region and country of a place in words, leaving out what its name
/// says already.
export function whereIs(place: PlaceInfo): string {
  const seen = new Set([placeKey(place.name)])
  const parts: string[] = []
  for (const part of [place.city, place.state, place.country]) {
    if (!part || seen.has(placeKey(part))) continue
    seen.add(placeKey(part))
    parts.push(part)
  }
  return parts.join(', ')
}

/// What is typed into the place field: the name, the position as text, and the
/// place it was picked from, whose town, region and country go with the name.
export interface PlaceDraft {
  name: string
  coords: string
  picked: PlaceInfo | null
}

export const draftOfPlace = (place: PlaceInfo | null): PlaceDraft => ({
  name: place?.name ?? '',
  coords: place && place.lat != null && place.lon != null ? formatPosition(place.lat, place.lon) : '',
  picked: place,
})

export const emptyDraft = () => draftOfPlace(null)

/// Whether the draft says something other than `base` does.
export const differs = (draft: PlaceDraft, base: PlaceDraft) =>
  placeKey(draft.name) !== placeKey(base.name) || draft.coords.trim() !== base.coords.trim()

export const POSITION_HELP = 'That is not a position. Try 46.6242, 8.0414.'

/// The place a draft stands for: none when its name is empty, and an error
/// when the position typed is not one.
export async function readDraft(draft: PlaceDraft): Promise<{ place: PlaceInfo | null } | { error: string }> {
  const name = cleanPlace(draft.name)
  if (!name) return { place: null }
  let lat: number | null = null
  let lon: number | null = null
  if (draft.coords.trim()) {
    const at = await parsePosition(draft.coords)
    if (!at) return { error: POSITION_HELP }
    ;[lat, lon] = at
  }
  const town = draft.picked && placeKey(draft.picked.name) === placeKey(name) ? draft.picked : null
  return {
    place: {
      name,
      lat,
      lon,
      city: town?.city ?? null,
      state: town?.state ?? null,
      country: town?.country ?? null,
    },
  }
}
