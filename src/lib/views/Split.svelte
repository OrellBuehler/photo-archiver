<script lang="ts">
  import { detectRegions, getVariant } from '../api'
  import { store } from '../store.svelte'
  import { KNOB, anchor, at, corners, cursor, draw, fresh, grab, move, resize, topAt, turn, type Handle, type Pt } from '../regions'
  import { plural, type Image, type Region } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Spinner from '../ui/Spinner.svelte'

  let { image }: { image: Image } = $props()

  // `sure` is false for a region the detection was not certain about, until it is edited.
  type Item = { r: Region; sure: boolean }
  type Drag = { kind: 'move' | 'resize' | 'turn' | 'draw'; handle: Handle; start: Pt; from: Item; off: Pt }

  const PAD = 28
  const MIN_SIDE = 24
  const REACH = 9
  const MAX_PARTS = 24

  const id = $derived(image.id)

  let root = $state<HTMLDivElement>()
  let stageEl = $state<HTMLDivElement>()
  let frameEl = $state<HTMLDivElement>()
  let stageW = $state(0)
  let stageH = $state(0)
  let url = $state<string | null>(null)
  let nat = $state<{ w: number; h: number } | null>(null)
  let det = $state<{ w: number; h: number } | null>(null)

  let items = $state<Item[]>([])
  let sel = $state<number | null>(null)
  let finding = $state(true)
  let saving = $state(false)
  let drag = $state<Drag | null>(null)
  let rubber = $state<Region | null>(null)
  let hover = $state<string>('crosshair')

  const scale = $derived(nat && stageW > 0 ? Math.max(0, Math.min((stageW - 2 * PAD) / nat.w, (stageH - 2 * PAD) / nat.h)) : 0)
  const fw = $derived(nat ? nat.w * scale : 0)
  const fh = $derived(nat ? nat.h * scale : 0)
  const left = $derived((stageW - fw) / 2)
  const top = $derived((stageH - fh) / 2)
  // The scan is 1 wide and this tall, in the units of the regions.
  const height = $derived(nat ? nat.h / nat.w : 0)
  const regions = $derived(items.map((i) => i.r))
  const unsure = $derived(items.some((i) => !i.sure))
  const ready = $derived(!!nat && !!det && !finding)
  const canSplit = $derived(ready && !saving && items.length >= 2)

  const points = (r: Region) => corners(r).map(([x, y]) => `${x},${y}`).join(' ')

  // The scan as it is shown and the scan as it is cut must be the same picture.
  function check() {
    if (!nat || !det) return
    if (Math.abs(nat.w / nat.h - det.w / det.h) > 0.01) {
      store.fail('This scan is stored turned, so it cannot be split here')
      store.splitting = false
    }
  }

  async function find(announce: boolean) {
    finding = true
    try {
      const d = await detectRegions(id)
      det = { w: d.width, h: d.height }
      items = d.regions.map((f) => ({ r: f.region, sure: f.confident }))
      sel = null
      check()
      if (announce) store.toast(items.length ? `Found ${plural(items.length, 'photo')}` : 'No separate photos found')
    } catch (e) {
      store.fail(e)
      store.splitting = false
    } finally {
      finding = false
    }
  }

  $effect(() => {
    let made: string | null = null
    let alive = true
    nat = null
    getVariant(id, 'source')
      .then((u) => {
        if (alive) url = made = u
        else URL.revokeObjectURL(u)
      })
      .catch((e) => {
        store.fail(e)
        store.splitting = false
      })
    find(false)
    return () => {
      alive = false
      if (made) URL.revokeObjectURL(made)
    }
  })

  const cancel = () => (store.splitting = false)

  async function apply() {
    if (!canSplit) return
    saving = true
    const ok = await store.splitImage(id, regions)
    saving = false
    if (ok) store.splitting = false
  }

  function add() {
    if (!ready || items.length >= MAX_PARTS) return
    items = [...items, { r: fresh(height, regions), sure: true }]
    sel = items.length - 1
  }

  function remove() {
    if (sel == null) return
    items = items.filter((_, i) => i !== sel)
    sel = null
  }

  function edit(i: number, r: Region) {
    items[i] = { r, sure: true }
  }

  // ── Pointer ───────────────────────────────────────────────────────────────────

  // A point of the scan, in units of its width.
  function pt(e: PointerEvent): Pt {
    const r = frameEl!.getBoundingClientRect()
    return [(e.clientX - r.left) / fw, (e.clientY - r.top) / fw]
  }

  function down(e: PointerEvent) {
    if (!ready || saving || e.button !== 0 || !frameEl) return
    e.preventDefault()
    stageEl!.setPointerCapture(e.pointerId)
    const p = pt(e)
    if (sel != null) {
      const handle = grab(items[sel].r, p, REACH / fw, KNOB / fw)
      if (handle) {
        const from = { ...items[sel] }
        const at = handle === 'turn' ? p : anchor(from.r, handle)
        drag = { kind: handle === 'turn' ? 'turn' : 'resize', handle, start: p, from, off: [at[0] - p[0], at[1] - p[1]] }
        return
      }
    }
    const hit = topAt(regions, p, sel)
    if (hit != null) {
      sel = hit
      drag = { kind: 'move', handle: 'move', start: p, from: { ...items[hit] }, off: [0, 0] }
      return
    }
    sel = null
    drag = { kind: 'draw', handle: 'move', start: p, from: { r: { x: 0, y: 0, w: 0, h: 0, angle: 0 }, sure: true }, off: [0, 0] }
  }

  function track(e: PointerEvent) {
    if (!ready || !frameEl) return
    const p = pt(e)
    const d = drag
    if (!d) {
      const handle = sel != null ? grab(items[sel].r, p, REACH / fw, KNOB / fw) : null
      const over = handle ?? (topAt(regions, p, sel) != null ? 'move' : null)
      hover = cursor(over as Handle | null, sel != null ? items[sel].r.angle : 0)
      return
    }
    const min = MIN_SIDE / fw
    if (d.kind === 'draw') return void (rubber = draw(d.start, p, height))
    if (sel == null) return
    if (d.kind === 'move') edit(sel, move(d.from.r, p[0] - d.start[0], p[1] - d.start[1], height))
    else if (d.kind === 'turn') edit(sel, turn(d.from.r, p, height, e.shiftKey ? 5 : 0))
    else edit(sel, resize(d.from.r, d.handle, [p[0] + d.off[0], p[1] + d.off[1]], min, height))
  }

  function release() {
    const r = rubber
    const wasDrawing = drag?.kind === 'draw'
    drag = null
    rubber = null
    if (wasDrawing && r && r.w * fw >= MIN_SIDE && r.h * fw >= MIN_SIDE && items.length < MAX_PARTS) {
      items = [...items, { r, sure: true }]
      sel = items.length - 1
    }
  }

  $effect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.defaultPrevented || store.settingsOpen || store.shortcutsOpen || store.confirmRequest || store.menu) return
      const t = e.target as HTMLElement
      const typing = t && (t.tagName === 'INPUT' || t.tagName === 'SELECT' || t.tagName === 'TEXTAREA' || t.isContentEditable)
      if (typing && !root?.contains(t)) return
      if (e.key === 'Escape') {
        e.preventDefault()
        if (drag) {
          if (sel != null && drag.kind !== 'draw') items[sel] = drag.from
          drag = null
          rubber = null
        } else if (sel != null) sel = null
        else cancel()
      } else if (e.key === 'Enter' && t?.tagName !== 'BUTTON') {
        e.preventDefault()
        if (!e.repeat && !drag) apply()
      } else if ((e.key === 'Delete' || e.key === 'Backspace') && sel != null && !drag) {
        e.preventDefault()
        remove()
      } else if (e.key.startsWith('Arrow') && sel != null && !drag && fw > 0) {
        e.preventDefault()
        const step = (e.shiftKey ? 10 : 1) / fw
        const dx = e.key === 'ArrowLeft' ? -step : e.key === 'ArrowRight' ? step : 0
        const dy = e.key === 'ArrowUp' ? -step : e.key === 'ArrowDown' ? step : 0
        edit(sel, move(items[sel].r, dx, dy, height))
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  })

  // The handles of the selected region, in px on the frame.
  const handles = $derived.by(() => {
    if (sel == null || !items[sel] || fw <= 0) return null
    const r = items[sel].r
    const px = (p: Pt): Pt => [p[0] * fw, p[1] * fw]
    const keys: Handle[] = ['tl', 't', 'tr', 'r', 'br', 'b', 'bl', 'l']
    return {
      angle: r.angle,
      marks: keys.map((k) => ({ key: k, p: px(anchor(r, k)), side: k.length === 1 })),
      knob: px(at(r, [0, -r.h / 2 - KNOB / fw])),
      edge: px(anchor(r, 't')),
    }
  })
</script>

<div bind:this={root} class="flex min-h-0 flex-1 flex-col">
  <div class="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-1.5 border-b border-line bg-surface px-3 py-2">
    <div class="flex items-center gap-2">
      <span class="eyebrow">Photos on this scan</span>
      <span class="w-5 text-xs tabular-nums {items.length ? 'text-ink' : 'text-ink-faint'}">{items.length}</span>
    </div>
    <button class="btn-sm" disabled={!ready || saving || items.length >= MAX_PARTS} title="Add a frame for one more photo" onclick={add}>
      <Icon name="plus" size={13} />Add a photo
    </button>
    <button class="btn-sm" disabled={sel == null || saving} title="Take the selected frame away (Del)" onclick={remove}>
      <Icon name="trash" size={13} />Remove{sel != null ? ` ${sel + 1}` : ''}
    </button>
    <button class="btn-sm" disabled={!ready || saving} title="Look for the photos again, and start over from what is found" onclick={() => find(true)}>
      <Icon name="refresh" size={13} />Find them again
    </button>
    <div class="ml-auto flex items-center gap-1.5">
      <button class="btn-sm" disabled={saving} title="Cancel (Esc)" onclick={cancel}>Cancel</button>
      <button class="btn" disabled={!canSplit} title="Split the scan into these photos (Enter)" onclick={apply}>
        {#if saving}<Spinner size={12} color="var(--color-on-brand)" />{/if}{items.length >= 2 ? `Split into ${items.length} photos` : 'Split into photos'}
      </button>
    </div>
    {#if image.organized_path}
      <p class="basis-full text-[11px] text-ink-faint">This scan is already in the archive. Splitting replaces that copy with the photos cut from it.</p>
    {/if}
  </div>

  <div
    bind:this={stageEl}
    bind:clientWidth={stageW}
    bind:clientHeight={stageH}
    class="relative min-h-0 flex-1 touch-none overflow-hidden bg-[#0e0c0a] select-none"
    style:cursor={drag?.kind === 'draw' ? 'crosshair' : hover}
    role="presentation"
    onpointerdown={down}
    onpointermove={track}
    onpointerup={release}
    onpointercancel={release}
    onlostpointercapture={release}
  >
    {#if url}
      <img
        src={url}
        alt=""
        draggable="false"
        class="pointer-events-none absolute max-w-none"
        style={nat ? `left:${left}px;top:${top}px;width:${fw}px;height:${fh}px` : 'visibility:hidden'}
        onload={(e) => {
          const img = e.currentTarget as HTMLImageElement
          nat = { w: img.naturalWidth, h: img.naturalHeight }
          check()
        }}
        onerror={() => {
          store.fail('The scan could not be shown')
          store.splitting = false
        }}
      />
    {/if}

    {#if nat && fw > 0}
      <div bind:this={frameEl} class="pointer-events-none absolute" style="left:{left}px;top:{top}px;width:{fw}px;height:{fh}px">
        <svg class="absolute inset-0 h-full w-full overflow-visible" viewBox="0 0 1 {height}" preserveAspectRatio="none" aria-hidden="true">
          <path
            fill-rule="evenodd"
            d="M0 0H1V{height}H0Z {items.map((i) => `M${corners(i.r).map((c) => c.join(' ')).join('L')}Z`).join(' ')}"
            style="fill: var(--bg-overlay)"
          />
          {#each items as it, i (i)}
            <polygon
              points={points(it.r)}
              fill="none"
              vector-effect="non-scaling-stroke"
              stroke-linejoin="round"
              stroke-dasharray={it.sure ? undefined : '7 5'}
              style="stroke: {i === sel ? 'var(--color-brand)' : 'rgb(255 255 255 / 0.9)'}; stroke-width: {i === sel ? 2 : 1.25}"
            />
          {/each}
          {#if handles && sel != null}
            <line
              x1={handles.edge[0] / fw}
              y1={handles.edge[1] / fw}
              x2={handles.knob[0] / fw}
              y2={handles.knob[1] / fw}
              vector-effect="non-scaling-stroke"
              style="stroke: var(--color-brand); stroke-width: 1.5"
            />
          {/if}
          {#if rubber}
            <polygon
              points={points(rubber)}
              fill="rgb(255 255 255 / 0.08)"
              vector-effect="non-scaling-stroke"
              stroke-dasharray="6 4"
              style="stroke: var(--color-brand); stroke-width: 1.5"
            />
          {/if}
        </svg>

        {#each items as it, i (i)}
          <span
            class="absolute grid h-[22px] min-w-[22px] -translate-x-1/2 -translate-y-1/2 place-items-center rounded-full px-1 text-[12px] leading-none font-semibold tabular-nums {i === sel
              ? 'bg-brand text-on-brand'
              : 'text-ink'}"
            style="left:{it.r.x * fw}px;top:{it.r.y * fw}px;{i === sel ? '' : 'background: var(--bg-overlay);'}"
          >
            {i + 1}{#if !it.sure}?{/if}
          </span>
        {/each}

        {#if handles}
          {#each handles.marks as m (m.key)}
            <span
              class="absolute rounded-[2px] border border-black/50 bg-white"
              style="left:{m.p[0]}px;top:{m.p[1]}px;width:{m.side ? (m.key === 't' || m.key === 'b' ? 18 : 6) : 10}px;height:{m.side
                ? m.key === 't' || m.key === 'b'
                  ? 6
                  : 18
                : 10}px;margin:-{m.side ? (m.key === 't' || m.key === 'b' ? 3 : 9) : 5}px 0 0 -{m.side ? (m.key === 't' || m.key === 'b' ? 9 : 3) : 5}px;transform:rotate({handles.angle}deg)"
            ></span>
          {/each}
          <span
            class="absolute h-3 w-3 rounded-full border border-black/50 bg-brand"
            style="left:{handles.knob[0]}px;top:{handles.knob[1]}px;margin:-6px 0 0 -6px"
          ></span>
        {/if}
      </div>
    {/if}

    {#if !ready}
      <div class="absolute top-3 left-1/2 -translate-x-1/2"><Spinner size={16} /></div>
    {/if}
  </div>

  <p class="flex h-11 shrink-0 items-center justify-center border-t border-line px-4 text-center text-[11px] leading-snug text-ink-faint">
    <span class="line-clamp-2">
      {#if !ready}
        Looking for the photos on this scan…
      {:else if items.length === 0}
        No separate photos were found. Drag on the scan to mark each one.
      {:else if items.length === 1}
        Only one photo was found. Drag on the scan to mark the others.
      {:else}
        Drag a frame to move it, its handles to resize, the round knob to turn it. Drag on the scan to add a photo. Enter splits, Esc cancels.
      {/if}
      {#if ready && unsure}<span class="text-warning"> Dashed frames are not certain — check them.</span>{/if}
    </span>
  </p>
</div>
