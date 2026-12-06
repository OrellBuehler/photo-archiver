/// How sure a photo's date is. A decade is stored as its first year.
export type Precision = 'exact' | 'circa' | 'decade'

export const PRECISIONS: { key: Precision; label: string; hint: string }[] = [
  { key: 'exact', label: 'Exact', hint: 'This year, and the month if you know it' },
  { key: 'circa', label: 'Circa', hint: 'Around this year — shown as c. 1975' },
  { key: 'decade', label: 'Decade', hint: 'Somewhere in this decade — shown as 1970s' },
]

// The same forms the backend reads from scan folder names (dates.rs).
const FORMS: [RegExp, Precision | null, number][] = [
  [/^(\d{4})$/, null, 1],
  [/^(?:~|c\.?|ca\.?|circa)\s*(\d{4})$/, 'circa', 1],
  [/^(\d{4})\s*\?$/, 'circa', 1],
  [/^(\d{3})x$/, 'decade', 10],
  [/^(\d{3})0'?s$/, 'decade', 10],
]

/// A typed year: 1975, around it as ~1975, c1975, ca 1975, circa 1975 or 1975?,
/// a decade as 1970s or 197x. The precision is null when no marker was typed.
export function parseYear(text: string): { year: number; precision: Precision | null } | null {
  const t = text.trim().toLowerCase()
  for (const [re, precision, scale] of FORMS) {
    const m = t.match(re)
    if (!m) continue
    const year = Number(m[1]) * scale
    return year >= 1800 && year <= 2099 ? { year, precision } : null
  }
  return null
}

/// What a year field and its precision switch say together; null when the
/// field holds something that is not a year.
export function readYear(text: string, chosen: Precision): { year: number | null; precision: Precision } | null {
  if (!text.trim()) return { year: null, precision: 'exact' }
  const typed = parseYear(text)
  if (!typed) return null
  const precision = typed.precision ?? chosen
  return { year: precision === 'decade' ? typed.year - (typed.year % 10) : typed.year, precision }
}

interface DateForm {
  year: string
  precision: Precision
  month: string
}

/// The switch was used: it wins over a marker typed into the year, and a rough
/// date has no month.
export function pickPrecision(form: DateForm, precision: Precision) {
  const read = readYear(form.year, form.precision)
  if (read?.year != null) form.year = String(read.year)
  form.precision = precision
  if (precision !== 'exact') form.month = ''
}

/// A marker typed into the year moves the switch along with it.
export function followTyped(form: DateForm) {
  const typed = parseYear(form.year)?.precision
  if (!typed) return
  form.precision = typed
  form.month = ''
}
