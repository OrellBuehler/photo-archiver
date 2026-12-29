<script lang="ts">
  import { store, unchecked } from '../store.svelte'
  import { getVariant, imageTimeline } from '../api'
  import { REVIEW, dateLabel, type Image } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Thumb from '../ui/Thumb.svelte'
  import Spinner from '../ui/Spinner.svelte'
  import Crop from './Crop.svelte'
  import FaceLayer from './FaceLayer.svelte'
  import Review from './Review.svelte'
  import Split from './Split.svelte'

  type Variant = 'source' | 'organized' | 'enhanced'

  const image = $derived(store.focused)
  let variant = $state<Variant>('source')
  let url = $state<string | null>(null)
  /// The photo, or the back, that `url` shows: the last one until the next is loaded.
  let shownId = $state<number | null>(null)
  let beforeUrl = $state<string | null>(null)
  let loadingImg = $state(false)
  let comparing = $state(false)
  let split = $state(50)
  let snap = $state({ pos: 0, max: 0, back: false })
  // Holding O shows the untouched scan for as long as the key is down.
  let peeking = $state(false)

  let scale = $state(1)
  let tx = $state(0)
  let ty = $state(0)
  let panning = $state(false)
  let dragging = false
  let panStart = { x: 0, y: 0 }
  let stageEl = $state<HTMLDivElement>()
  let stripEl = $state<HTMLDivElement>()

  // The back of the print, when the view is flipped to it.
  const backId = $derived(store.showBack ? (image?.back_id ?? null) : null)
  const flipped = $derived(backId != null)

  const bestVariant = (img: Image): Variant => (img.enhanced_path ? 'enhanced' : img.organized_path ? 'organized' : 'source')

  const variants = $derived.by<Variant[]>(() => {
    if (!image) return []
    if (flipped) return ['source']
    const v: Variant[] = ['source']
    if (image.organized_path) v.push('organized')
    if (image.enhanced_path) v.push('enhanced')
    return v
  })
  const idx = $derived(image ? store.images.findIndex((i) => i.id === image.id) : -1)
  const canCompare = $derived(variants.length > 1 && variant !== 'source')
  // Faces are found on the archive copy, so only a photo that has one can show them,
  // and only that copy, not the scan, is drawn on.
  const hasFaces = $derived(!!image?.organized_path && image.parts === 0 && image.back_of == null && !flipped)
  const reviewing = $derived(store.reviewing)
  // Only what is on the screen can be judged, not the photo that is still loading.
  const ready = $derived(!!image && shownId === image.id && !loadingImg)
  const showingFaces = $derived(store.showFaces && hasFaces && variant !== 'source' && !comparing && !peeking)

  // Reload the preview whenever the focused photo or its files change. The back
  // does not change when its print is edited, so typing a date leaves it alone.
  let loadedKey = ''
  let wasFlipped = false
  let lastBest: Variant = 'source'
  $effect(() => {
    const img = image
    void store.thumbVersion
    if (!img) return
    const shown = backId
    const key = `${img.id}:${shown == null ? img.updated_at : `back ${shown}`}:${store.thumbVersion}`
    if (key === loadedKey) return
    const sameImage = loadedKey.startsWith(`${img.id}:`)
    loadedKey = key
    const flips = (shown != null) !== wasFlipped
    wasFlipped = shown != null
    const best = shown != null ? 'source' : bestVariant(img)
    if (!sameImage || flips) {
      variant = best
      comparing = false
      peeking = false
      split = 50
      resetZoom()
      if (beforeUrl) URL.revokeObjectURL(beforeUrl)
      beforeUrl = null
    } else if (variant === lastBest || !variants.includes(variant)) {
      variant = best
    }
    lastBest = best
    void load(img.id, shown ?? img.id)
  })

  // A review goes through photo after photo, and a big TIFF takes a second or two
  // to be read, so the next one is read while this one is looked at.
  let ahead: { key: string; url: Promise<string> } | null = null
  const aheadKey = (img: Image, v: Variant) => `${img.id}:${v}:${img.updated_at}:${store.thumbVersion}`

  function dropAhead() {
    ahead?.url.then((u) => URL.revokeObjectURL(u)).catch(() => {})
    ahead = null
  }

  function readAhead(id: number) {
    const next = reviewing ? store.nextUnchecked(id) : undefined
    if (!next) return dropAhead()
    const v = bestVariant(next)
    const key = aheadKey(next, v)
    if (ahead?.key === key) return
    dropAhead()
    const url = getVariant(next.id, v)
    // Tried again, and reported, once the photo is looked at.
    url.catch(() => {})
    ahead = { key, url }
  }

  function read(id: number, shown: number) {
    if (shown !== id) return getVariant(shown, 'source')
    const img = store.focused
    if (!ahead || !img || img.id !== id || ahead.key !== aheadKey(img, variant)) return getVariant(id, variant)
    const url = ahead.url
    ahead = null
    return url.catch(() => getVariant(id, variant))
  }

  let loading = 0
  async function load(id: number, shown: number) {
    const mine = ++loading
    loadingImg = true
    try {
      const [next, t] = await Promise.all([read(id, shown), imageTimeline(id)])
      if (store.focusedId !== id || mine !== loading) return URL.revokeObjectURL(next)
      if (url) URL.revokeObjectURL(url)
      url = next
      shownId = shown
      snap = {
        pos: t.pos,
        max: t.steps.length,
        back: t.pos === 1 ? t.base_available : !!t.steps.find((s) => s.seq === t.pos - 1)?.available,
      }
      if (comparing) await loadBefore(id)
      readAhead(id)
    } catch (e) {
      store.fail(e)
    } finally {
      if (mine === loading) loadingImg = false
    }
  }

  async function loadBefore(id: number) {
    const next = await getVariant(id, 'source')
    if (store.focusedId !== id) return URL.revokeObjectURL(next)
    if (beforeUrl) URL.revokeObjectURL(beforeUrl)
    beforeUrl = next
  }

  function peek(on: boolean) {
    if (!image || variant === 'source' || comparing) return (peeking = false)
    peeking = on
    if (on && !beforeUrl) loadBefore(image.id).catch((e) => store.fail(e))
  }

  async function pick(v: Variant) {
    if (!image || v === variant) return
    variant = v
    if (v === 'source') comparing = false
    await load(image.id, image.id)
  }

  async function toggleCompare() {
    if (!image || !canCompare) return
    comparing = !comparing
    if (comparing) {
      resetZoom()
      split = 50
      await loadBefore(image.id)
    }
  }

  function resetZoom() {
    scale = 1
    tx = 0
    ty = 0
  }

  function zoomBy(factor: number) {
    scale = Math.min(8, Math.max(1, scale * factor))
    if (scale === 1) resetZoom()
  }

  function onWheel(e: WheelEvent) {
    if (comparing || !stageEl) return
    e.preventDefault()
    const next = Math.min(8, Math.max(1, scale * (e.deltaY < 0 ? 1.15 : 1 / 1.15)))
    const r = stageEl.getBoundingClientRect()
    const cx = e.clientX - r.left - r.width / 2
    const cy = e.clientY - r.top - r.height / 2
    tx = cx - (cx - tx) * (next / scale)
    ty = cy - (cy - ty) * (next / scale)
    scale = next
    if (scale === 1) resetZoom()
  }

  function setSplit(clientX: number) {
    if (!stageEl) return
    const r = stageEl.getBoundingClientRect()
    split = Math.max(0, Math.min(100, ((clientX - r.left) / r.width) * 100))
  }

  $effect(() => {
    const move = (e: MouseEvent) => {
      if (dragging) setSplit(e.clientX)
      else if (panning) {
        tx = e.clientX - panStart.x
        ty = e.clientY - panStart.y
      }
    }
    const up = () => {
      dragging = false
      panning = false
    }
    window.addEventListener('mousemove', move)
    window.addEventListener('mouseup', up)
    return () => {
      window.removeEventListener('mousemove', move)
      window.removeEventListener('mouseup', up)
    }
  })

  $effect(() => {
    if (!store.editing) return
    comparing = false
    peeking = false
    resetZoom()
  })

  // Moving on to another photo, say by saving a date, ends a crop or split that was not applied.
  let editedId: number | null = null
  $effect(() => {
    if (!store.editing) return void (editedId = null)
    const id = store.focusedId
    if (editedId == null) editedId = id
    else if (id !== editedId) {
      store.cropping = false
      store.splitting = false
    }
  })

  // Leaving the large view ends a crop or split that was not applied, and shows prints from the front again.
  $effect(() => () => {
    store.cropping = false
    store.splitting = false
    store.showBack = false
    store.showFaces = false
  })

  // Whichever way a review is left, it ends here.
  $effect(() => {
    if (reviewing)
      return () => {
        dropAhead()
        // Not right here: while an effect is torn down, the store still reads as it was before.
        queueMicrotask(() => store.reviewClosed())
      }
  })

  function reviewKey(e: KeyboardEvent) {
    if (!reviewing || e.ctrlKey || e.metaKey || e.altKey) return false
    const key = e.key.toLowerCase()
    if (key === 'enter') {
      if (!e.repeat && !store.images.some(unchecked)) store.view = 'grid'
    } else if (key === 'g' || key === 'w') {
      // A key held down must not mark one photo after the other.
      if (!e.repeat && ready) store.mark(key === 'g' ? 'good' : 'redo')
    } else return false
    return true
  }

  function history(redo: boolean) {
    if (image && !flipped) store.undoRedo(image.id, redo)
  }

  $effect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (store.view !== 'loupe' || e.defaultPrevented || store.editing) return
      const t = e.target as HTMLElement
      if (t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable)) return
      if (store.settingsOpen || store.shortcutsOpen || store.confirmRequest || store.menu) return
      const mod = e.ctrlKey || e.metaKey
      if (reviewKey(e)) e.preventDefault()
      else if (e.key === 'ArrowRight' || e.key === 'ArrowDown') {
        e.preventDefault()
        store.step(1)
      } else if (e.key === 'ArrowLeft' || e.key === 'ArrowUp') {
        e.preventDefault()
        store.step(-1)
      } else if (e.key === 'Escape' || e.key === 'g') {
        e.preventDefault()
        store.view = 'grid'
      } else if (e.key === 'c') toggleCompare()
      else if (e.key === 'f' && !mod) store.toggleFaces()
      else if (e.key === 'o' && !mod) peek(true)
      else if (e.key === '+' || e.key === '=') zoomBy(1.3)
      else if (e.key === '-') zoomBy(1 / 1.3)
      else if (e.key === '0') resetZoom()
      else if (mod && e.key.toLowerCase() === 'z') {
        e.preventDefault()
        history(e.shiftKey)
      } else if (mod && e.key.toLowerCase() === 'y') {
        e.preventDefault()
        history(true)
      }
    }
    const onKeyUp = (e: KeyboardEvent) => {
      if (e.key === 'o') peeking = false
    }
    window.addEventListener('keydown', onKey)
    window.addEventListener('keyup', onKeyUp)
    return () => {
      window.removeEventListener('keydown', onKey)
      window.removeEventListener('keyup', onKeyUp)
    }
  })

  $effect(() => {
    const id = store.focusedId
    stripEl?.querySelector(`[data-id="${id}"]`)?.scrollIntoView({ inline: 'center', block: 'nearest', behavior: 'smooth' })
  })
</script>

<div class="@container flex h-full min-w-0 flex-col">
  <div class="flex h-11 shrink-0 items-center gap-2 border-b border-line px-2">
    <button
      class="btn-sm"
      disabled={store.editing}
      onclick={() => (store.view = 'grid')}
      title={reviewing ? 'Leave the review; the marks stay, and the undo copies of good photos are deleted (Esc)' : 'Back to grid (Esc)'}
    >
      <Icon name="arrowLeft" size={13} />{reviewing ? 'Leave' : 'Grid'}
    </button>
    {#if image}
      <span class="min-w-0 truncate px-1 text-[13px] font-medium text-ink" title={image.source_path}>
        {image.title ?? image.scan_id ?? image.filename}
      </span>
      <span class="shrink-0 text-xs tabular-nums @max-xl:hidden {image.year == null ? 'text-warning' : 'text-ink-dim'}">{dateLabel(image) ?? 'no date'}</span>
      <span class="shrink-0 text-xs text-ink-faint tabular-nums @max-xl:hidden">{idx + 1} / {store.total}</span>

      {#if store.cropping}
        <span class="ml-auto shrink-0 text-xs text-ink-dim">Crop and straighten</span>
      {:else if store.splitting}
        <span class="ml-auto shrink-0 text-xs text-ink-dim">Split into photos</span>
      {/if}
      <div class="ml-auto flex shrink-0 items-center gap-1" class:hidden={store.editing}>
        {#if variants.length > 2}
          <div class="seg mr-1">
            <button aria-pressed={variant === 'organized'} onclick={() => pick('organized')} title="The restored copy at its scanned size">1×</button>
            <button aria-pressed={variant === 'enhanced'} onclick={() => pick('enhanced')} title="The 4× upscaled copy">4×</button>
          </div>
        {/if}
        {#if variants.length > 1}
          <button
            class="btn-sm"
            class:btn-sm-active={peeking}
            disabled={!canCompare || comparing}
            title="Hold to see the untouched scan (hold O)"
            onmousedown={() => peek(true)}
            onmouseup={() => peek(false)}
            onmouseleave={() => peek(false)}
          >
            <Icon name="eye" size={13} />Scan
          </button>
          <button class="btn-sm" class:btn-sm-active={comparing} disabled={!canCompare} onclick={toggleCompare} title="Slide between scan and result (C)">
            <Icon name="columns" size={13} />Compare
          </button>
          <div class="mx-1 h-4 w-px bg-line @max-xl:hidden"></div>
        {/if}
        <button
          class="btn-sm w-14 tabular-nums @max-xl:hidden"
          title="Zoom: scroll or double-click · fit with 0"
          disabled={comparing}
          onclick={() => (scale === 1 ? (scale = 2) : resetZoom())}
        >
          {scale === 1 ? 'Fit' : `${Math.round(scale * 100)}%`}
        </button>
        <button
          class="icon-btn"
          class:icon-btn-active={showingFaces}
          aria-pressed={showingFaces}
          aria-label="Show the faces"
          title={hasFaces ? 'Outline the faces, to say who they are (F)' : 'Faces are shown on the filed copy of a photo'}
          disabled={!hasFaces}
          onclick={() => store.toggleFaces()}
        >
          <Icon name="scanFace" size={15} />
        </button>
        <div class="mx-1 h-4 w-px bg-line @max-xl:hidden"></div>
        {#if image.back_id != null || store.showBack}
          <button
            class="btn-sm"
            class:btn-sm-active={flipped}
            aria-pressed={flipped}
            title={flipped ? 'Back to the front (B)' : 'Flip to the back (B, or Alt+B while typing)'}
            onclick={() => store.flip()}
          >
            <Icon name="flip" size={13} />Back
          </button>
          <div class="mx-1 h-4 w-px bg-line @max-xl:hidden"></div>
        {/if}
        <button class="icon-btn @max-xl:hidden" title="Undo last step (Ctrl+Z)" aria-label="Undo" disabled={flipped || snap.pos <= 0 || !snap.back} onclick={() => history(false)}>
          <Icon name="undo" size={15} />
        </button>
        <button class="icon-btn @max-xl:hidden" title="Redo (Ctrl+Shift+Z)" aria-label="Redo" disabled={flipped || snap.pos >= snap.max} onclick={() => history(true)}>
          <Icon name="redo" size={15} />
        </button>
        <button class="icon-btn @max-xl:hidden" title={flipped ? 'Turn the back left ([)' : 'Rotate left ([)'} aria-label="Rotate left" disabled={image.parts > 0} onclick={() => store.rotateTargets(false)}>
          <Icon name="rotateCcw" size={15} />
        </button>
        <button class="icon-btn @max-xl:hidden" title={flipped ? 'Turn the back right (])' : 'Rotate right (])'} aria-label="Rotate right" disabled={image.parts > 0} onclick={() => store.rotateTargets(true)}>
          <Icon name="rotateCw" size={15} />
        </button>
        <button class="icon-btn @max-xl:hidden" title="Mirror a slide scanned back to front (M)" aria-label="Mirror" disabled={image.parts > 0 || flipped} onclick={() => store.mirrorTargets()}>
          <Icon name="mirror" size={15} />
        </button>
        <button class="icon-btn" title="Crop and straighten by hand (X)" aria-label="Crop by hand" disabled={store.busy || image.parts > 0 || flipped} onclick={() => store.startCrop()}>
          <Icon name="crop" size={15} />
        </button>
        <button class="icon-btn" title="Split a scan with several photos (S)" aria-label="Split into photos" disabled={store.busy || image.parts > 0 || flipped} onclick={() => store.startSplit()}>
          <Icon name="split" size={15} />
        </button>
      </div>
    {/if}
  </div>

  {#if image?.caption && !store.editing}
    <button
      class="block max-h-24 w-full shrink-0 overflow-y-auto border-b border-line px-4 py-2 text-left text-[13px] leading-snug whitespace-pre-line text-ink-dim hover:text-ink"
      title="Edit the caption (N)"
      onclick={() => store.editCaption()}
    >
      {image.caption}
    </button>
  {/if}

  {#if image?.people.length && !store.editing}
    <button
      class="flex w-full shrink-0 items-center gap-2 border-b border-line px-4 py-1.5 text-left text-[13px] text-ink-dim hover:text-ink"
      title="Edit the people (P)"
      onclick={() => store.editPeople()}
    >
      <Icon name="user" size={13} class="text-ink-faint" />
      <span class="truncate">{image.people.join(', ')}</span>
    </button>
  {/if}

  {#if image?.place && !store.editing}
    <button
      class="flex w-full shrink-0 items-center gap-2 border-b border-line px-4 py-1.5 text-left text-[13px] text-ink-dim hover:text-ink"
      title="Edit the place (L)"
      onclick={() => store.editPlace()}
    >
      <Icon name="mapPin" size={13} class="text-ink-faint" />
      <span class="truncate">{image.place}</span>
    </button>
  {/if}

  {#if store.cropping && image}
    {#key image.id}<Crop {image} />{/key}
  {:else if store.splitting && image}
    {#key image.id}<Split {image} />{/key}
  {/if}
  <div
    bind:this={stageEl}
    class="relative min-h-0 flex-1 overflow-hidden bg-[#0e0c0a]"
    class:hidden={store.editing}
    class:cursor-ew-resize={comparing}
    class:cursor-grab={!comparing && scale > 1 && !panning}
    class:cursor-grabbing={panning}
    onwheel={onWheel}
    ondblclick={() => {
      if (comparing) return
      if (scale > 1) resetZoom()
      else scale = 2
    }}
    onmousedown={(e) => {
      if (e.button !== 0) return
      if (comparing) {
        dragging = true
        setSplit(e.clientX)
      } else if (scale > 1) {
        panning = true
        panStart = { x: e.clientX - tx, y: e.clientY - ty }
      }
    }}
    role="presentation"
  >
    {#if !image}
      <div class="grid h-full place-items-center text-ink-dim">No photo selected</div>
    {:else if comparing && beforeUrl && url}
      <img src={url} alt="" draggable="false" class="absolute inset-4 h-[calc(100%-2rem)] w-[calc(100%-2rem)] object-contain" />
      <div class="absolute inset-0" style="clip-path: inset(0 {100 - split}% 0 0)">
        <img src={beforeUrl} alt="" draggable="false" class="absolute inset-4 h-[calc(100%-2rem)] w-[calc(100%-2rem)] object-contain" />
      </div>
      <span class="eyebrow pointer-events-none absolute top-3 left-3 rounded-[4px] px-2 py-1 text-ink" style="background: var(--bg-overlay);">Scan</span>
      <span class="eyebrow pointer-events-none absolute top-3 right-3 rounded-[4px] px-2 py-1 text-ink" style="background: var(--bg-overlay);">{variant === 'enhanced' ? 'Upscaled' : 'Restored'}</span>
      <div class="pointer-events-none absolute inset-y-0" style="left: {split}%; width: 2px; background: var(--color-brand); transform: translateX(-1px);">
        <span
          class="absolute top-1/2 left-1/2 grid h-8 w-8 -translate-x-1/2 -translate-y-1/2 place-items-center rounded-full text-on-brand shadow-[var(--shadow-md)]"
          style="background: var(--color-brand);"
        >
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><path d="M9 6 4 12l5 6M15 6l5 6-5 6" /></svg>
        </span>
      </div>
    {:else if url}
      <img
        src={peeking && beforeUrl ? beforeUrl : url}
        alt={flipped ? `Back of ${image.title ?? image.filename}` : (image.title ?? image.filename)}
        draggable="false"
        class="absolute inset-4 h-[calc(100%-2rem)] w-[calc(100%-2rem)] object-contain select-none"
        style="transform: translate({tx}px, {ty}px) scale({scale}); transition: {panning ? 'none' : 'transform 120ms var(--ease-out)'};"
      />
    {/if}

    {#if peeking}
      <span class="eyebrow pointer-events-none absolute top-3 left-3 rounded-[4px] px-2 py-1 text-ink" style="background: var(--bg-overlay);">Scan</span>
    {:else if flipped}
      <span class="eyebrow pointer-events-none absolute top-3 left-3 rounded-[4px] px-2 py-1 text-ink" style="background: var(--bg-overlay);">Back</span>
    {:else if store.showBack && image}
      <span class="eyebrow pointer-events-none absolute top-3 left-3 rounded-[4px] px-2 py-1 text-ink" style="background: var(--bg-overlay);">No back linked</span>
    {/if}

    {#if showingFaces && image && url}
      <FaceLayer {image} {scale} {tx} {ty} {panning} />
    {/if}

    {#if loadingImg}
      <div class="absolute top-3 left-1/2 -translate-x-1/2"><Spinner size={16} /></div>
    {/if}

    {#if image && store.images.length > 1}
      <button
        class="absolute top-1/2 left-3 grid h-10 w-10 -translate-y-1/2 place-items-center rounded-full text-ink opacity-0 transition-opacity hover:opacity-100 focus-visible:opacity-100"
        style="background: var(--bg-overlay);"
        aria-label="Previous"
        onmousedown={(e) => e.stopPropagation()}
        onclick={() => store.step(-1)}
      >
        <Icon name="chevronLeft" size={20} />
      </button>
      <button
        class="absolute top-1/2 right-3 grid h-10 w-10 -translate-y-1/2 place-items-center rounded-full text-ink opacity-0 transition-opacity hover:opacity-100 focus-visible:opacity-100"
        style="background: var(--bg-overlay);"
        aria-label="Next"
        onmousedown={(e) => e.stopPropagation()}
        onclick={() => store.step(1)}
      >
        <Icon name="chevronRight" size={20} />
      </button>
    {/if}
  </div>

  {#if reviewing && !store.editing}<Review {ready} />{/if}

  <div
    bind:this={stripEl}
    data-thumb-root
    inert={store.editing}
    class="flex h-[84px] shrink-0 gap-1.5 overflow-x-auto overflow-y-hidden border-t border-line bg-surface px-2 py-2 transition-opacity {store.editing ? 'opacity-40' : ''}"
  >
    {#each store.images as img (img.id)}
      {@const active = img.id === store.focusedId}
      <button
        data-id={img.id}
        class="relative aspect-square h-full shrink-0 overflow-hidden rounded-[4px] transition-opacity {active ? 'opacity-100' : 'opacity-55 hover:opacity-90'}"
        style={active ? 'box-shadow: 0 0 0 2px var(--color-brand);' : ''}
        onclick={() => store.click(img.id)}
        title={img.title ?? img.filename}
      >
        <Thumb id={img.id} />
        {#if reviewing && img.review}
          <span
            class="absolute right-0.5 bottom-0.5 grid h-[18px] w-[18px] place-items-center rounded-full"
            style="background: var(--color-surface); color: {REVIEW[img.review].color};"
            title={REVIEW[img.review].label}
          >
            <Icon name={REVIEW[img.review].icon} size={12} stroke={2.4} />
          </span>
        {/if}
      </button>
    {/each}
    {#if store.hasMore}
      <button class="btn-sm h-full shrink-0" onclick={() => store.loadMore()}>More</button>
    {/if}
  </div>
</div>
