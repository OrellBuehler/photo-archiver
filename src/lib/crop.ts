/// The geometry of cropping by hand. A box is in fractions of the turned frame:
/// a canvas as large as the photo, with the photo turned clockwise about its
/// middle, origin top left. The backend cuts the same box (`crop_by_hand`).
/// A box must lie inside both the frame and the turned photo, so the result has
/// no empty corners; every function here keeps that true.

export interface Box {
  x0: number
  y0: number
  x1: number
  y1: number
}

export type Edge = 'l' | 'r' | 't' | 'b'
export type Pt = [number, number]

/// How far the slider turns a photo, in degrees either way.
export const MAX_ANGLE = 15

export const FULL: Box = { x0: 0, y0: 0, x1: 1, y1: 1 }

type Plane = [number, number, number]

const rad = (deg: number) => (deg * Math.PI) / 180

/// The frame and the turned photo as half-planes `nx·x + ny·y ≤ c`, in pixels
/// around the middle of a `w`×`h` frame.
function planes(w: number, h: number, deg: number): Plane[] {
  const c = Math.cos(rad(deg))
  const s = Math.sin(rad(deg))
  return [
    [c, s, w / 2],
    [-c, -s, w / 2],
    [-s, c, h / 2],
    [s, -c, h / 2],
    [1, 0, w / 2],
    [-1, 0, w / 2],
    [0, 1, h / 2],
    [0, -1, h / 2],
  ]
}

const corners = (b: Box, w: number, h: number): Pt[] => [
  [(b.x0 - 0.5) * w, (b.y0 - 0.5) * h],
  [(b.x1 - 0.5) * w, (b.y0 - 0.5) * h],
  [(b.x1 - 0.5) * w, (b.y1 - 0.5) * h],
  [(b.x0 - 0.5) * w, (b.y1 - 0.5) * h],
]

const within = (p: Pt, pl: Plane[]) => pl.every(([nx, ny, c]) => nx * p[0] + ny * p[1] <= c + 1e-6)

/// The furthest `t` up to `want` that every point can travel by `t · dir` and
/// still be inside. The planes are convex, so what is reachable is an interval.
function reach(pts: Pt[], dirs: Pt[], pl: Plane[], want: number): number {
  let t = want
  for (const [nx, ny, c] of pl) {
    for (let i = 0; i < pts.length; i++) {
      const slope = nx * dirs[i][0] + ny * dirs[i][1]
      if (slope > 1e-12) t = Math.min(t, (c - (nx * pts[i][0] + ny * pts[i][1])) / slope)
    }
  }
  return Math.max(0, t)
}

/// `b` scaled by `k` about `anchor` (in fractions).
function scaled(b: Box, anchor: Pt, k: number): Box {
  return {
    x0: anchor[0] + k * (b.x0 - anchor[0]),
    y0: anchor[1] + k * (b.y0 - anchor[1]),
    x1: anchor[0] + k * (b.x1 - anchor[0]),
    y1: anchor[1] + k * (b.y1 - anchor[1]),
  }
}

/// The biggest box of a given shape (width over height, in pixels; the photo's
/// own shape if `ratio` is null) that fits the turned photo, in the middle.
export function maxBox(w: number, h: number, deg: number, ratio: number | null): Box {
  const r = ratio ?? w / h
  let k = Infinity
  for (const [nx, ny, c] of planes(w, h, deg)) k = Math.min(k, c / (Math.abs(nx) * r + Math.abs(ny)))
  const [hx, hy] = [(r * k) / w, k / h]
  return { x0: 0.5 - hx, y0: 0.5 - hy, x1: 0.5 + hx, y1: 0.5 + hy }
}

/// The biggest box of shape `ratio` inside `b`, around its middle.
export function ratioBox(b: Box, ratio: number, w: number, h: number): Box {
  const bw = (b.x1 - b.x0) * w
  const bh = (b.y1 - b.y0) * h
  const nw = Math.min(bw, bh * ratio)
  const [hx, hy] = [nw / 2 / w, nw / ratio / 2 / h]
  const [mx, my] = [(b.x0 + b.x1) / 2, (b.y0 + b.y1) / 2]
  return { x0: mx - hx, y0: my - hy, x1: mx + hx, y1: my + hy }
}

/// `b`, shrunk about its middle if it sticks out of the turned photo.
export function fitBox(b: Box, w: number, h: number, deg: number): Box {
  const pl = planes(w, h, deg)
  const cs = corners(b, w, h)
  if (cs.every((p) => within(p, pl))) return b
  const mid: Pt = [(cs[0][0] + cs[2][0]) / 2, (cs[0][1] + cs[2][1]) / 2]
  // A box whose middle is out of the photo cannot be shrunk into it; start again.
  if (!within(mid, pl)) return maxBox(w, h, deg, ((b.x1 - b.x0) * w) / ((b.y1 - b.y0) * h))
  const k = reach([mid, mid, mid, mid], cs.map((p): Pt => [p[0] - mid[0], p[1] - mid[1]]), pl, 1)
  return scaled(b, [(b.x0 + b.x1) / 2, (b.y0 + b.y1) / 2], k)
}

/// `b` moved by `(dx, dy)`, as far as the photo allows. Sideways first, then up
/// or down, so a box pushed into a wall slides along it.
export function moveBox(b: Box, dx: number, dy: number, w: number, h: number, deg: number): Box {
  const pl = planes(w, h, deg)
  let cur = b
  for (const [sx, sy] of [[dx, 0], [0, dy]]) {
    const step: Pt = [sx * w, sy * h]
    const t = reach(corners(cur, w, h), [step, step, step, step], pl, 1)
    cur = { x0: cur.x0 + t * sx, y0: cur.y0 + t * sy, x1: cur.x1 + t * sx, y1: cur.y1 + t * sy }
  }
  return cur
}

/// `b` with one edge pulled to `to` (a fraction), as far as the photo allows and
/// leaving at least `min` (fractions of the width and height) of box.
export function dragEdge(b: Box, edge: Edge, to: number, min: Pt, w: number, h: number, deg: number): Box {
  const sideways = edge === 'l' || edge === 'r'
  const key = { l: 'x0', r: 'x1', t: 'y0', b: 'y1' }[edge] as keyof Box
  const opposite = { l: b.x1 - min[0], r: b.x0 + min[0], t: b.y1 - min[1], b: b.y0 + min[1] }[edge]
  const target = edge === 'l' || edge === 't' ? Math.min(to, opposite) : Math.max(to, opposite)
  const span = sideways ? w : h
  const move = (target - b[key]) * span
  const step: Pt = sideways ? [move, 0] : [0, move]
  const cs = corners(b, w, h)
  const ends = { l: [0, 3], r: [1, 2], t: [0, 1], b: [2, 3] }[edge]
  const t = reach(ends.map((i) => cs[i]), [step, step], planes(w, h, deg), 1)
  return { ...b, [key]: b[key] + (t * move) / span }
}

/// `b` scaled by `k` about `anchor`, keeping its shape: no smaller than `min`
/// and no bigger than the photo allows.
export function scaleBox(b: Box, anchor: Pt, k: number, min: Pt, w: number, h: number, deg: number): Box {
  const floor = Math.max(min[0] / (b.x1 - b.x0), min[1] / (b.y1 - b.y0))
  const a: Pt = [(anchor[0] - 0.5) * w, (anchor[1] - 0.5) * h]
  const dirs = corners(b, w, h).map((p): Pt => [p[0] - a[0], p[1] - a[1]])
  return scaled(b, anchor, reach([a, a, a, a], dirs, planes(w, h, deg), Math.max(k, floor)))
}

/// The turn, in degrees, that makes a line drawn from `(0, 0)` to `(dx, dy)` on
/// screen level or upright, whichever it is nearer to.
export function levelAngle(dx: number, dy: number): number {
  const deg = (Math.atan2(dy, dx) * 180) / Math.PI
  return -(deg - 90 * Math.round(deg / 90))
}

export const isFull = (b: Box) => b.x0 < 1e-4 && b.y0 < 1e-4 && b.x1 > 1 - 1e-4 && b.y1 > 1 - 1e-4
