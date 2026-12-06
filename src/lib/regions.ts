/// The geometry of splitting a scan by hand. A region is a rectangle turned
/// clockwise about its middle, in units of the scan's width: the scan is 1 wide
/// and `height` tall, and a turn keeps a region's shape. The backend cuts the
/// same rectangles (`regions::cut`). Every function keeps a region on the scan.

import type { Region } from './types'

export type Pt = [number, number]

export type Handle = 'move' | 'turn' | 'tl' | 't' | 'tr' | 'r' | 'br' | 'b' | 'bl' | 'l'

/// A region turns at most this far either way, as the backend allows.
export const MAX_TURN = 45

/// How far the turning knob sits beyond the top edge, in px.
export const KNOB = 26

const EPS = 1e-6
const rad = (deg: number) => (deg * Math.PI) / 180
const sc = (deg: number): Pt => [Math.sin(rad(deg)), Math.cos(rad(deg))]

/// The corners, clockwise from the top left.
export function corners(r: Region): Pt[] {
  const [s, c] = sc(r.angle)
  const at = (a: number, b: number): Pt => [
    r.x + ((a * r.w) / 2) * c - ((b * r.h) / 2) * s,
    r.y + ((a * r.w) / 2) * s + ((b * r.h) / 2) * c,
  ]
  return [at(-1, -1), at(1, -1), at(1, 1), at(-1, 1)]
}

/// Where `p` is in the region's own frame: from its middle, along its sides.
export function local(r: Region, p: Pt): Pt {
  const [s, c] = sc(r.angle)
  const [dx, dy] = [p[0] - r.x, p[1] - r.y]
  return [c * dx + s * dy, -s * dx + c * dy]
}

/// A point of the scan, from a point in the region's own frame.
export function at(r: Region, q: Pt): Pt {
  const [s, c] = sc(r.angle)
  return [r.x + c * q[0] - s * q[1], r.y + s * q[0] + c * q[1]]
}

export function inside(r: Region, p: Pt): boolean {
  const [x, y] = local(r, p)
  return Math.abs(x) <= r.w / 2 && Math.abs(y) <= r.h / 2
}

/// Whether the whole region lies on a scan `height` tall.
export function fits(r: Region, height: number): boolean {
  return corners(r).every(([x, y]) => x >= -EPS && x <= 1 + EPS && y >= -EPS && y <= height + EPS)
}

function mix(a: Region, b: Region, t: number): Region {
  const k = (u: number, v: number) => u + (v - u) * t
  return { x: k(a.x, b.x), y: k(a.y, b.y), w: k(a.w, b.w), h: k(a.h, b.h), angle: k(a.angle, b.angle) }
}

/// `next` if it fits the scan, otherwise the furthest point on the way there
/// from `prev` that does.
function limit(prev: Region, next: Region, height: number): Region {
  if (fits(next, height)) return next
  let [lo, hi] = [0, 1]
  for (let i = 0; i < 16; i++) {
    const mid = (lo + hi) / 2
    if (fits(mix(prev, next, mid), height)) lo = mid
    else hi = mid
  }
  return mix(prev, next, lo)
}

/// `r` moved by `(dx, dy)` as far as the scan allows; sideways and up or down
/// each on their own, so a region pushed into an edge slides along it.
export function move(r: Region, dx: number, dy: number, height: number): Region {
  const [s, c] = sc(r.angle)
  const ex = Math.abs(c) * (r.w / 2) + Math.abs(s) * (r.h / 2)
  const ey = Math.abs(s) * (r.w / 2) + Math.abs(c) * (r.h / 2)
  const clamp = (v: number, lo: number, hi: number) => (lo > hi ? (lo + hi) / 2 : Math.min(hi, Math.max(lo, v)))
  return { ...r, x: clamp(r.x + dx, ex, 1 - ex), y: clamp(r.y + dy, ey, height - ey) }
}

const SIDES: Record<string, [number, number]> = {
  tl: [-1, -1],
  t: [0, -1],
  tr: [1, -1],
  r: [1, 0],
  br: [1, 1],
  b: [0, 1],
  bl: [-1, 1],
  l: [-1, 0],
}

/// `r` with the sides of `handle` pulled to `p` and the opposite sides kept
/// where they are, no smaller than `min` and no further than the scan allows.
export function resize(r: Region, handle: Handle, p: Pt, min: number, height: number): Region {
  const side = SIDES[handle]
  if (!side) return r
  const [sx, sy] = side
  const q = local(r, p)
  let [w, h] = [r.w, r.h]
  let mid: Pt = [0, 0]
  if (sx) {
    const edge = sx > 0 ? Math.max(q[0], -r.w / 2 + min) : Math.min(q[0], r.w / 2 - min)
    w = sx > 0 ? edge + r.w / 2 : r.w / 2 - edge
    mid[0] = (edge + (-sx * r.w) / 2) / 2
  }
  if (sy) {
    const edge = sy > 0 ? Math.max(q[1], -r.h / 2 + min) : Math.min(q[1], r.h / 2 - min)
    h = sy > 0 ? edge + r.h / 2 : r.h / 2 - edge
    mid[1] = (edge + (-sy * r.h) / 2) / 2
  }
  const [x, y] = at(r, mid)
  return limit(r, { ...r, x, y, w, h }, height)
}

/// `r` turned so that its knob points at `p`; `snap` rounds the turn to whole
/// steps of that many degrees, and a turn within a degree of upright is upright.
export function turn(r: Region, p: Pt, height: number, snap = 0): Region {
  let deg = (Math.atan2(p[1] - r.y, p[0] - r.x) * 180) / Math.PI + 90
  if (deg > 180) deg -= 360
  deg = Math.max(-MAX_TURN, Math.min(MAX_TURN, deg))
  if (snap > 0) deg = Math.round(deg / snap) * snap
  else if (Math.abs(deg) < 1) deg = 0
  return limit(r, { ...r, angle: Math.round(deg * 10) / 10 }, height)
}

/// A square-cornered region drawn between two points, kept on the scan.
export function draw(a: Pt, b: Pt, height: number): Region {
  const [x0, x1] = [a[0], b[0]].sort((u, v) => u - v).map((v) => Math.min(1, Math.max(0, v)))
  const [y0, y1] = [a[1], b[1]].sort((u, v) => u - v).map((v) => Math.min(height, Math.max(0, v)))
  return { x: (x0 + x1) / 2, y: (y0 + y1) / 2, w: x1 - x0, h: y1 - y0, angle: 0 }
}

/// A region to start from: the middle of the scan, a little to one side of the
/// others already there.
export function fresh(height: number, others: Region[]): Region {
  const w = 0.4
  const h = Math.min(w * 0.7, height * 0.8)
  let r: Region = { x: 0.5, y: height / 2, w, h, angle: 0 }
  for (let i = 0; i < others.length && others.some((o) => Math.hypot(o.x - r.x, o.y - r.y) < 0.04); i++) {
    r = move(r, 0.05, 0.05, height)
  }
  return r
}

/// What a point on the region's outline is: a corner, a side's middle part,
/// the turning knob, or nothing. `reach` is how close counts, in the same units
/// as the region; `knob` how far the knob sits beyond the top edge.
export function grab(r: Region, p: Pt, reach: number, knob: number): Handle | null {
  const q = local(r, p)
  if (Math.hypot(q[0], q[1] + r.h / 2 + knob) <= reach * 1.2) return 'turn'
  const [ax, ay] = [Math.abs(q[0]), Math.abs(q[1])]
  const [hw, hh] = [r.w / 2, r.h / 2]
  // On a small region the handles leave its middle free to move it by.
  const tol = Math.min(reach, Math.min(hw, hh) / 2.5)
  if (ax > hw + tol || ay > hh + tol) return null
  const nearX = Math.abs(ax - hw) <= tol
  const nearY = Math.abs(ay - hh) <= tol
  const x = nearX ? (q[0] > 0 ? 1 : -1) : 0
  const y = nearY ? (q[1] > 0 ? 1 : -1) : 0
  // A region too small to tell its sides apart from its corners is moved by its middle.
  if (!x && !y) return null
  const key = Object.entries(SIDES).find(([, [sx, sy]]) => sx === x && sy === y)?.[0]
  return (key as Handle | undefined) ?? null
}

/// Where a handle sits on the scan.
export function anchor(r: Region, handle: Handle): Pt {
  const [sx, sy] = SIDES[handle] ?? [0, 0]
  return at(r, [(sx * r.w) / 2, (sy * r.h) / 2])
}

/// The CSS cursor for a handle on a region turned by `angle`.
export function cursor(handle: Handle | null, angle: number): string {
  if (!handle) return 'crosshair'
  if (handle === 'move') return 'move'
  if (handle === 'turn') return 'grab'
  const [sx, sy] = SIDES[handle]
  // The direction the handle points, a clockwise angle from "right" on screen.
  const dir = (Math.atan2(sy, sx) * 180) / Math.PI + angle
  const bucket = ((Math.round(dir / 45) % 8) + 8) % 8
  return ['ew-resize', 'nwse-resize', 'ns-resize', 'nesw-resize', 'ew-resize', 'nwse-resize', 'ns-resize', 'nesw-resize'][bucket]
}

/// The region a click at `p` lands in, the selected one first and then the
/// last drawn on top.
export function topAt(regions: Region[], p: Pt, selected: number | null): number | null {
  if (selected != null && regions[selected] && inside(regions[selected], p)) return selected
  for (let i = regions.length - 1; i >= 0; i--) if (inside(regions[i], p)) return i
  return null
}
