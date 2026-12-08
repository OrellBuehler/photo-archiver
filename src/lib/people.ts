import type { FilterCountItem } from './types'

export const MAX_NAME = 80
export const MAX_PEOPLE = 30

/// The same rules as the app's own: Unicode NFC, any run of white space one
/// space, no control characters, no commas or semicolons, no blank ends.
export function cleanName(raw: string): string {
  return raw
    .normalize('NFC')
    .split(/[\s\u0000-\u001f\u007f-\u009f,;\u200b\u2060\ufeff]+/)
    .filter(Boolean)
    .join(' ')
    .slice(0, MAX_NAME)
    .trimEnd()
}

/// What makes two names the same person: the clean name with its case folded.
/// `Rosa Bühler` and `ROSA BÜHLER` match; `Rosa Buehler` does not.
export function nameKey(raw: string): string {
  return cleanName(raw).toUpperCase().toLowerCase().normalize('NFC')
}

/// The names in typed or pasted text, separated by commas, semicolons or line breaks.
export function splitNames(text: string): string[] {
  return text.split(/[,;\n\r]/).map(cleanName).filter(Boolean)
}

/// `list` with `names` after it, leaving out the ones it has already.
export function withNames(list: string[], names: string[]): string[] {
  const next = [...list]
  const seen = new Set(next.map(nameKey))
  for (const name of names) {
    const key = nameKey(name)
    if (!seen.has(key)) {
      seen.add(key)
      next.push(name)
    }
  }
  return next.slice(0, MAX_PEOPLE)
}

/// Known people to offer for what is typed so far: names that start with it
/// first, then names that contain it, each group the most photographed first.
export function suggest(typed: string, known: FilterCountItem[], have: string[], max = 6): string[] {
  const taken = new Set(have.map(nameKey))
  const key = nameKey(typed)
  const starts: string[] = []
  const contains: string[] = []
  for (const { value } of known) {
    const k = nameKey(value)
    if (taken.has(k)) continue
    if (!key || k.startsWith(key)) starts.push(value)
    else if (k.includes(key)) contains.push(value)
  }
  return [...starts, ...contains].slice(0, max)
}
