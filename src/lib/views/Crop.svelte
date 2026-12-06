<script lang="ts">
  import { getVariant } from '../api'
  import { store } from '../store.svelte'
  import {
    FULL,
    MAX_ANGLE,
    dragEdge,
    fitBox,
    isFull,
    levelAngle,
    maxBox,
    moveBox,
    ratioBox,
    scaleBox,
    type Box,
    type Edge,
    type Pt,
  } from '../crop'
  import type { Image } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Spinner from '../ui/Spinner.svelte'

  let { image }: { image: Image } = $props()

  type Handle = 'move' | Edge | 'tl' | 'tr' | 'br' | 'bl'
  type Grab = { handle: Handle; box: Box; at: Pt; off: Pt }

  // Long side over short side; a shape can be turned upright or sideways.
  const SHAPES = [
    { key: 'free', label: 'Free', ratio: 0 },
    { key: 'original', label: 'Original', ratio: 0 },
    { key: '3:2', label: '3:2', ratio: 3 / 2 },
    { key: '4:3', label: '4:3', ratio: 4 / 3 },
    { key: '1:1', label: '1:1', ratio: 1 },
    { key: '5:7', label: '5:7', ratio: 7 / 5 },
  ]
  const PAD = 28
  const MIN_SIDE = 28

  const HANDLES: { key: Handle; style: string; cursor: string; mark: string }[] = [
    { key: 't', style: 'left:0;top:0;width:100%;height:16px;margin-top:-8px', cursor: 'cursor-ns-resize', mark: 'h-1 w-[18px]' },
    { key: 'b', style: 'left:0;top:100%;width:100%;height:16px;margin-top:-8px', cursor: 'cursor-ns-resize', mark: 'h-1 w-[18px]' },
    { key: 'l', style: 'left:0;top:0;width:16px;height:100%;margin-left:-8px', cursor: 'cursor-ew-resize', mark: 'h-[18px] w-1' },
    { key: 'r', style: 'left:100%;top:0;width:16px;height:100%;margin-left:-8px', cursor: 'cursor-ew-resize', mark: 'h-[18px] w-1' },
    { key: 'tl', style: 'left:0;top:0;width:24px;height:24px;margin:-12px 0 0 -12px', cursor: 'cursor-nwse-resize', mark: 'h-2.5 w-2.5' },
    { key: 'tr', style: 'left:100%;top:0;width:24px;height:24px;margin:-12px 0 0 -12px', cursor: 'cursor-nesw-resize', mark: 'h-2.5 w-2.5' },
    { key: 'br', style: 'left:100%;top:100%;width:24px;height:24px;margin:-12px 0 0 -12px', cursor: 'cursor-nwse-resize', mark: 'h-2.5 w-2.5' },
    { key: 'bl', style: 'left:0;top:100%;width:24px;height:24px;margin:-12px 0 0 -12px', cursor: 'cursor-nesw-resize', mark: 'h-2.5 w-2.5' },
  ]

  const id = $derived(image.id)
  const variant = $derived(image.organized_path ? 'organized' : 'source')

  let root = $state<HTMLDivElement>()
  let stageEl = $state<HTMLDivElement>()
  let frameEl = $state<HTMLDivElement>()
  let stageW = $state(0)
  let stageH = $state(0)
  let url = $state<string | null>(null)
  let nat = $state<{ w: number; h: number } | null>(null)

  let angle = $state(0)
  let box = $state<Box>({ ...FULL })
  // Until the box is dragged it stays the biggest one the turned photo allows.
  let auto = $state(true)
  let shape = $state('free')
  let portrait = $state(false)

  let saving = $state(false)
  let grab = $state<Grab | null>(null)
  let turning = $state(false)
  let flash = $state(false)
  let lineMode = $state(false)
  let line = $state<{ a: Pt; b: Pt } | null>(null)
  let flashTimer: ReturnType<typeof setTimeout> | undefined

  const scale = $derived(nat && stageW > 0 ? Math.max(0, Math.min((stageW - 2 * PAD) / nat.w, (stageH - 2 * PAD) / nat.h)) : 0)
  const fw = $derived(nat ? nat.w * scale : 0)
  const fh = $derived(nat ? nat.h * scale : 0)
  const left = $derived((stageW - fw) / 2)
  const top = $derived((stageH - fh) / 2)
  const changed = $derived(angle !== 0 || !isFull(box))
  const locked = $derived(shape !== 'free')
  const showGrid = $derived(turning || flash || lineMode)
  const canTurn = $derived(shape !== 'free' && shape !== 'original' && shape !== '1:1')

  $effect(() => {
    const v = variant
    let made: string | null = null
    let alive = true
    nat = null
    getVariant(id, v)
      .then((u) => {
        if (alive) url = made = u
        else URL.revokeObjectURL(u)
      })
      .catch((e) => {
        store.fail(e)
        store.cropping = false
      })
    return () => {
      alive = false
      if (made) URL.revokeObjectURL(made)
    }
  })

  $effect(() => () => clearTimeout(flashTimer))

  const frac = (e: PointerEvent): Pt => {
    const r = frameEl!.getBoundingClientRect()
    return [(e.clientX - r.left) / r.width, (e.clientY - r.top) / r.height]
  }
  const xOf = (h: Handle): Edge | null => (h.includes('l') ? 'l' : h.includes('r') ? 'r' : null)
  const yOf = (h: Handle): Edge | null => (h.includes('t') ? 't' : h.includes('b') ? 'b' : null)
  const same = (a: Box, b: Box) => a.x0 === b.x0 && a.y0 === b.y0 && a.x1 === b.x1 && a.y1 === b.y1

  // The shape the box is held to: width over height, or null when free.
  function ratio(): number | null {
    if (!nat || shape === 'free') return null
    if (shape === 'original') return nat.w / nat.h
    const long = SHAPES.find((s) => s.key === shape)?.ratio ?? 1
    return portrait ? 1 / long : long
  }

  function refit() {
    if (!nat) return
    box = auto ? maxBox(nat.w, nat.h, angle, ratio()) : fitBox(box, nat.w, nat.h, angle)
  }

  function reshape() {
    const r = ratio()
    if (!nat || r === null) return
    box = auto ? maxBox(nat.w, nat.h, angle, r) : ratioBox(box, r, nat.w, nat.h)
  }

  function pickShape(key: string) {
    if (!nat) return
    shape = key
    portrait = auto ? nat.h > nat.w : (box.y1 - box.y0) * nat.h > (box.x1 - box.x0) * nat.w
    reshape()
  }

  function setAngle(value: number) {
    angle = Math.round(Math.max(-MAX_ANGLE, Math.min(MAX_ANGLE, value)) * 10) / 10
    refit()
    flash = true
    clearTimeout(flashTimer)
    flashTimer = setTimeout(() => (flash = false), 700)
  }

  function holdSlider() {
    turning = true
    const release = () => {
      turning = false
      window.removeEventListener('pointerup', release)
      window.removeEventListener('pointercancel', release)
    }
    window.addEventListener('pointerup', release)
    window.addEventListener('pointercancel', release)
  }

  function reset() {
    if (saving) return
    angle = 0
    shape = 'free'
    auto = true
    lineMode = false
    line = null
    box = { ...FULL }
  }

  function cancel() {
    store.cropping = false
  }

  async function apply() {
    if (!nat || saving) return
    if (!changed) return cancel()
    saving = true
    const clamp = (v: number) => Math.min(1, Math.max(0, v))
    const [x0, y0, x1, y1] = [clamp(box.x0), clamp(box.y0), clamp(box.x1), clamp(box.y1)]
    const ok = await store.cropImage(id, angle, { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
    saving = false
    if (ok) store.cropping = false
  }

  // ── Moving and resizing the box ───────────────────────────────────────────────

  function start(e: PointerEvent, handle: Handle) {
    if (!nat || saving || e.button !== 0) return
    e.preventDefault()
    e.stopPropagation()
    ;(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId)
    const [fx, fy] = frac(e)
    const xe = xOf(handle)
    const ye = yOf(handle)
    grab = {
      handle,
      box: { ...box },
      at: [fx, fy],
      off: [xe ? box[xe === 'l' ? 'x0' : 'x1'] - fx : 0, ye ? box[ye === 't' ? 'y0' : 'y1'] - fy : 0],
    }
  }

  // With the shape held, a corner or edge scales the whole box about the opposite
  // corner or edge middle instead of pulling one side.
  function scaleFrom(g: Grab, fx: number, fy: number, min: Pt): Box {
    if (!nat) return g.box
    const b = g.box
    const xe = xOf(g.handle)
    const ye = yOf(g.handle)
    const px = fx + g.off[0]
    const py = fy + g.off[1]
    const ax = xe === 'l' ? b.x1 : xe === 'r' ? b.x0 : (b.x0 + b.x1) / 2
    const ay = ye === 't' ? b.y1 : ye === 'b' ? b.y0 : (b.y0 + b.y1) / 2
    const cx = xe === 'l' ? b.x0 : b.x1
    const cy = ye === 't' ? b.y0 : b.y1
    let k: number
    if (xe && ye) {
      const [dx, dy] = [(cx - ax) * nat.w, (cy - ay) * nat.h]
      k = ((px - ax) * nat.w * dx + (py - ay) * nat.h * dy) / (dx * dx + dy * dy)
    } else if (xe) k = (px - ax) / (cx - ax)
    else k = (py - ay) / (cy - ay)
    return scaleBox(b, [ax, ay], k, min, nat.w, nat.h, angle)
  }

  function drag(e: PointerEvent) {
    if (!grab || !nat) return
    const g = grab
    const [fx, fy] = frac(e)
    const min: Pt = [MIN_SIDE / fw, MIN_SIDE / fh]
    let next = box
    if (g.handle === 'move') {
      next = moveBox(g.box, fx - g.at[0], fy - g.at[1], nat.w, nat.h, angle)
    } else if (locked) {
      next = scaleFrom(g, fx, fy, min)
    } else {
      const xe = xOf(g.handle)
      const ye = yOf(g.handle)
      if (xe) next = dragEdge(next, xe, fx + g.off[0], min, nat.w, nat.h, angle)
      if (ye) next = dragEdge(next, ye, fy + g.off[1], min, nat.w, nat.h, angle)
    }
    if (!same(next, box)) {
      box = next
      auto = false
    }
  }

  function release() {
    grab = null
  }

  // ── Drawing a line to level ───────────────────────────────────────────────────

  function stagePoint(e: PointerEvent): Pt {
    const r = stageEl!.getBoundingClientRect()
    return [e.clientX - r.left, e.clientY - r.top]
  }

  function lineDown(e: PointerEvent) {
    if (e.button !== 0) return
    e.preventDefault()
    ;(e.currentTarget as HTMLElement).setPointerCapture(e.pointerId)
    const p = stagePoint(e)
    line = { a: p, b: p }
  }

  function lineMove(e: PointerEvent) {
    if (line) line = { a: line.a, b: stagePoint(e) }
  }

  function lineUp() {
    const l = line
    line = null
    if (!l) return
    const [dx, dy] = [l.b[0] - l.a[0], l.b[1] - l.a[1]]
    if (Math.hypot(dx, dy) < 24) return
    const next = angle + levelAngle(dx, dy)
    if (Math.abs(next) > MAX_ANGLE + 0.05) return store.toast(`That line leans more than ${MAX_ANGLE}°`)
    lineMode = false
    setAngle(next)
  }

  $effect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || store.settingsOpen || store.shortcutsOpen || store.confirmRequest || store.menu) return
      const t = e.target as HTMLElement
      const typing = t && (t.tagName === 'INPUT' || t.tagName === 'SELECT' || t.tagName === 'TEXTAREA' || t.isContentEditable)
      if (typing && !root?.contains(t)) return
      if (e.key === 'Escape') {
        e.preventDefault()
        if (lineMode) {
          lineMode = false
          line = null
        } else cancel()
      } else if (e.key === 'Enter' && t?.tagName !== 'BUTTON') {
        e.preventDefault()
        if (!e.repeat && !grab) apply()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  })
</script>

<div bind:this={root} class="flex min-h-0 flex-1 flex-col">
  <div class="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-line bg-surface px-3 py-2">
    <div class="flex items-center gap-2">
      <span class="eyebrow">Straighten</span>
      <input
        type="range"
        class="w-40 accent-[var(--color-brand)]"
        min={-MAX_ANGLE}
        max={MAX_ANGLE}
        step="0.1"
        value={angle}
        disabled={!nat || saving}
        aria-label="Straighten, in degrees"
        oninput={(e) => setAngle(Number(e.currentTarget.value))}
        onpointerdown={holdSlider}
      />
      <span class="w-11 text-right text-xs tabular-nums {angle === 0 ? 'text-ink-faint' : 'text-ink'}">{angle.toFixed(1)}°</span>
      <button class="icon-btn h-6 w-6" title="Back to 0°" aria-label="Reset the angle" disabled={angle === 0 || saving} onclick={() => setAngle(0)}>
        <Icon name="x" size={13} />
      </button>
    </div>
    <button
      class="btn-sm"
      class:btn-sm-active={lineMode}
      disabled={!nat || saving}
      title="Draw a line along something that should be level or upright"
      onclick={() => {
        lineMode = !lineMode
        line = null
      }}
    >
      <Icon name="scanLine" size={13} />Level a line
    </button>
    <div class="h-4 w-px bg-line"></div>
    <div class="flex items-center gap-1.5">
      <span class="eyebrow">Shape</span>
      <select class="input w-[88px]" value={shape} disabled={!nat || saving} aria-label="Shape of the crop" onchange={(e) => pickShape(e.currentTarget.value)}>
        {#each SHAPES as s (s.key)}<option value={s.key}>{s.label}</option>{/each}
      </select>
      <button
        class="icon-btn h-6 w-6"
        title="Turn the shape upright or sideways"
        aria-label="Turn the shape"
        disabled={!nat || saving || !canTurn}
        onclick={() => {
          portrait = !portrait
          reshape()
        }}
      >
        <Icon name="rotateSquare" size={14} />
      </button>
    </div>
    <div class="ml-auto flex items-center gap-1.5">
      <button class="btn-sm" disabled={!changed || saving} title="Back to the whole photo (double-click)" onclick={reset}>Reset</button>
      <button class="btn-sm" disabled={saving} title="Cancel (Esc)" onclick={cancel}>Cancel</button>
      <button class="btn" disabled={!nat || !changed || saving} title="Apply (Enter)" onclick={apply}>
        {#if saving}<Spinner size={12} color="var(--color-on-brand)" />{/if}Apply
      </button>
    </div>
    {#if image.enhanced_path}
      <p class="basis-full text-[11px] text-ink-faint">This photo has an upscaled copy. Cropping removes it — run Upscale 4× again afterwards.</p>
    {/if}
  </div>

  <div
    bind:this={stageEl}
    bind:clientWidth={stageW}
    bind:clientHeight={stageH}
    class="relative min-h-0 flex-1 touch-none overflow-hidden bg-[#0e0c0a] select-none"
    ondblclick={() => !lineMode && reset()}
    role="presentation"
  >
    {#if url}
      <img
        src={url}
        alt=""
        draggable="false"
        class="pointer-events-none absolute max-w-none origin-center will-change-transform"
        style={nat ? `left:${left}px;top:${top}px;width:${fw}px;height:${fh}px;transform:rotate(${angle}deg)` : 'visibility:hidden'}
        onload={(e) => {
          const img = e.currentTarget as HTMLImageElement
          nat = { w: img.naturalWidth, h: img.naturalHeight }
        }}
        onerror={() => {
          store.fail('The photo could not be shown')
          store.cropping = false
        }}
      />
    {/if}

    {#if nat && fw > 0}
      <div bind:this={frameEl} class="absolute" style="left:{left}px;top:{top}px;width:{fw}px;height:{fh}px">
        <div
          class="absolute cursor-move touch-none"
          style="left:{box.x0 * 100}%;top:{box.y0 * 100}%;width:{(box.x1 - box.x0) * 100}%;height:{(box.y1 - box.y0) * 100}%;box-shadow:0 0 0 100vmax var(--bg-overlay);outline:1px solid rgb(255 255 255 / 0.9)"
          role="presentation"
          onpointerdown={(e) => start(e, 'move')}
          onpointermove={drag}
          onpointerup={release}
          onpointercancel={release}
          onlostpointercapture={release}
        >
          {#if grab}
            {#each [33.333, 66.667] as p (p)}
              <span class="pointer-events-none absolute inset-y-0 w-px bg-white/45" style="left:{p}%"></span>
              <span class="pointer-events-none absolute inset-x-0 h-px bg-white/45" style="top:{p}%"></span>
            {/each}
          {/if}
          {#each HANDLES as hd (hd.key)}
            <div
              class="absolute grid touch-none place-items-center {hd.key.length === 2 ? 'z-20' : 'z-10'} {hd.cursor}"
              style={hd.style}
              role="presentation"
              onpointerdown={(e) => start(e, hd.key)}
            >
              <span class="pointer-events-none rounded-[2px] border border-black/50 bg-white {hd.mark}"></span>
            </div>
          {/each}
        </div>
        {#if showGrid}
          <div
            class="pointer-events-none absolute inset-0"
            style="background-image:linear-gradient(to right, rgb(255 255 255 / 0.32) 1px, transparent 1px),linear-gradient(to bottom, rgb(255 255 255 / 0.32) 1px, transparent 1px);background-size:{fw / 12}px {fh / 12}px"
          ></div>
        {/if}
      </div>
    {/if}

    {#if lineMode && nat}
      <div class="absolute inset-0 z-30 cursor-crosshair touch-none" role="presentation" onpointerdown={lineDown} onpointermove={lineMove} onpointerup={lineUp} onpointercancel={() => (line = null)}></div>
      {#if !line}
        <p class="pointer-events-none absolute inset-x-0 bottom-2 z-30 text-center text-[11px] text-ink-dim">Drag along something that should be level or upright.</p>
      {/if}
    {/if}
    {#if line}
      <svg class="pointer-events-none absolute inset-0 z-30 h-full w-full" aria-hidden="true">
        <line x1={line.a[0]} y1={line.a[1]} x2={line.b[0]} y2={line.b[1]} style="stroke:var(--color-brand);stroke-width:2;stroke-linecap:round" />
      </svg>
    {/if}

    {#if !nat}
      <div class="absolute top-3 left-1/2 -translate-x-1/2"><Spinner size={16} /></div>
    {:else if !changed && !grab && !lineMode}
      <p class="pointer-events-none absolute inset-x-0 bottom-2 text-center text-[11px] text-ink-faint">Drag the corners to crop, slide to straighten. Enter applies, Esc cancels.</p>
    {/if}
  </div>
</div>
