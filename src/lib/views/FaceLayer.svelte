<script lang="ts">
  import { untrack } from 'svelte'
  import { photoFaces, suggestNames } from '../api'
  import { store } from '../store.svelte'
  import { cleanName, nameKey } from '../people'
  import type { Image, PhotoFace, PhotoFaces, Suggestion } from '../types'
  import FaceChip from '../ui/FaceChip.svelte'
  import Icon from '../ui/Icon.svelte'
  import NameInput from '../ui/NameInput.svelte'

  // Drawn over the archive copy in the large view, with the zoom and pan the photo has.
  let { image, scale, tx, ty, panning }: { image: Image; scale: number; tx: number; ty: number; panning: boolean } = $props()

  let data = $state<PhotoFaces | null>(null)
  let suggested = $state<Suggestion[]>([])
  let selectedId = $state<number | null>(null)
  let name = $state('')
  let w = $state(0)
  let h = $state(0)

  // The faces follow the photo, and are asked for again when it was edited or searched.
  let asked = 0
  $effect(() => {
    const id = image.id
    void image.updated_at
    void store.thumbVersion
    void store.faces
    untrack(() => load(id))
  })

  async function load(id: number) {
    const n = ++asked
    try {
      const [faces, names] = await Promise.all([photoFaces(id), suggestNames(id).catch(() => [])])
      if (n !== asked) return
      data = faces
      suggested = names
    } catch (e) {
      if (n === asked) store.fail(e)
    }
  }

  $effect(() => {
    void image.id
    untrack(() => {
      selectedId = null
      name = ''
      data = null
    })
  })

  const selected = $derived(data?.faces.find((f) => f.id === selectedId) ?? null)
  const clean = $derived(cleanName(name))
  // The box stays clear of the face it is about.
  const low = $derived(!!selected && selected.y + selected.h / 2 > 0.55)
  const hint = $derived(selected ? suggested.find((s) => s.face_id === selected.id) : undefined)
  // People already on the photo who are not linked to a face yet, one click away.
  const onPhoto = $derived(
    image.people.filter((p) => !data?.faces.some((f) => f.person && nameKey(f.person) === nameKey(p))),
  )

  // The picture is shown to fit the stage, so the boxes sit on the part of the stage it covers.
  const fit = $derived.by(() => {
    if (!data || !data.width || !data.height || !w || !h) return null
    const aspect = data.width / data.height
    const width = Math.min(w, h * aspect)
    const height = width / aspect
    return { left: (w - width) / 2, top: (h - height) / 2, width, height }
  })

  function pick(f: PhotoFace) {
    selectedId = selectedId === f.id ? null : f.id
    name = ''
  }

  function close() {
    selectedId = null
    name = ''
  }

  // After a name, on to the next face with none.
  function advance(from: PhotoFace) {
    const rest = data?.faces.filter((f) => f.id !== from.id && !f.person && !f.ignored && f.x >= from.x) ?? []
    selectedId = rest[0]?.id ?? null
    name = ''
  }

  async function give(as: string, f: PhotoFace) {
    const to = cleanName(as)
    if (!to || store.busy) return
    if (await store.nameOneFace(image, f.id, to)) {
      await load(image.id)
      advance(f)
    }
  }

  async function remove(f: PhotoFace) {
    if (await store.unnameOneFace(image, f.id)) await load(image.id)
  }

  async function aside(f: PhotoFace, set: boolean) {
    await store.setFacesAside([f.id], set)
    await load(image.id)
    if (set) advance(f)
  }

  // Esc closes the open box first; only then does it leave the large view.
  $effect(() => {
    if (!selected) return
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      e.preventDefault()
      e.stopPropagation()
      close()
    }
    window.addEventListener('keydown', onKey, true)
    return () => window.removeEventListener('keydown', onKey, true)
  })

  const outline = (f: PhotoFace) =>
    f.id === selectedId
      ? 'var(--color-focus)'
      : f.person
        ? 'var(--color-success)'
        : f.ignored
          ? 'rgba(255,255,255,0.25)'
          : 'var(--color-brand)'
</script>

<div class="pointer-events-none absolute inset-0 z-10">
  <div
    bind:clientWidth={w}
    bind:clientHeight={h}
    class="absolute inset-4"
    style="transform: translate({tx}px, {ty}px) scale({scale}); transition: {panning ? 'none' : 'transform 120ms var(--ease-out)'};"
  >
    {#if fit && data?.fresh}
      <div class="absolute" style="left: {fit.left}px; top: {fit.top}px; width: {fit.width}px; height: {fit.height}px;">
        {#each data.faces as f (f.id)}
          <button
            type="button"
            class="pointer-events-auto absolute rounded-[3px] outline-offset-2 focus-visible:outline-2 focus-visible:outline-focus"
            style="left: {f.x * 100}%; top: {f.y * 100}%; width: {f.w * 100}%; height: {f.h * 100}%; border: calc(2px / {scale}) {f.usable ? 'solid' : 'dashed'} {outline(f)}; background: {f.id ===
            selectedId
              ? 'rgba(255,255,255,0.12)'
              : 'transparent'};"
            aria-label={f.person ? `Face of ${f.person}` : 'A face nobody is named for'}
            aria-pressed={f.id === selectedId}
            title={f.person ?? (f.ignored ? 'Set aside as not a person' : 'Who is this?')}
            onmousedown={(e) => e.stopPropagation()}
            ondblclick={(e) => e.stopPropagation()}
            onclick={() => pick(f)}
          >
            {#if f.person}
              <span
                class="absolute top-full left-0 mt-px rounded-[3px] px-1.5 py-px text-xs whitespace-nowrap text-ink"
                style="background: var(--bg-overlay); transform: scale({1 / scale}); transform-origin: top left;">{f.person}</span
              >
            {/if}
          </button>
        {/each}
      </div>
    {/if}
  </div>

  {#if data && (!data.looked || !data.fresh)}
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <div
      class="pointer-events-auto absolute top-3 left-1/2 flex w-[30rem] max-w-[calc(100%-2rem)] -translate-x-1/2 items-center gap-3 rounded-[8px] border border-line bg-surface-2 px-3 py-2 text-xs text-ink-dim shadow-[var(--shadow-md)]"
      role="status"
      onmousedown={(e) => e.stopPropagation()}
    >
      <Icon name="info" size={14} class="shrink-0 text-ink-faint" />
      <span>
        {#if data.looked}
          This photo was edited since its faces were found, so they would be in the wrong place and are not shown.
        {:else}
          Faces were not looked for on this photo yet.
        {/if}
      </span>
      <button class="btn-sm shrink-0" disabled={store.busy} onclick={() => store.findFaces([image.id])}>
        <Icon name="scanFace" size={13} />{data.looked ? 'Look again' : 'Find faces'}
      </button>
    </div>
  {:else if data && data.faces.length === 0}
    <span
      class="eyebrow pointer-events-none absolute top-3 left-1/2 -translate-x-1/2 rounded-[4px] px-2 py-1 text-ink"
      style="background: var(--bg-overlay);">No faces found on this photo</span
    >
  {/if}

  {#if selected}
    <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
    <div
      class="pointer-events-auto absolute {low ? 'top-4' : 'bottom-4'} left-1/2 flex w-[22rem] max-w-[calc(100%-2rem)] -translate-x-1/2 flex-col gap-2 rounded-[8px] border border-line bg-surface-2 p-3 shadow-[var(--shadow-lg)]"
      role="dialog"
      aria-label="Who is this?"
      tabindex="-1"
      onmousedown={(e) => e.stopPropagation()}
      ondblclick={(e) => e.stopPropagation()}
      onwheel={(e) => e.stopPropagation()}
    >
      <div class="flex items-center gap-3">
        <FaceChip id={selected.id} size={48} />
        <div class="min-w-0 flex-1">
          <p class="truncate text-[13px] font-medium text-ink">{selected.person ?? 'Who is this?'}</p>
          <p class="text-[11px] text-ink-faint">
            {#if selected.person}
              Type another name to change it.
            {:else if selected.ignored}
              Set aside as not being a person.
            {:else if !selected.usable}
              Small or unclear; a name here is not used to recognise anyone.
            {:else}
              The name is put on the photo too.
            {/if}
          </p>
        </div>
        <button class="icon-btn self-start" aria-label="Close" title="Close (Esc)" onclick={close}><Icon name="x" size={14} /></button>
      </div>

      {#if hint && nameKey(hint.name) !== nameKey(clean)}
        <div>
          <button
            type="button"
            class="inline-flex h-6 max-w-full items-center gap-1 rounded-full border border-dashed border-brand/60 bg-brand-soft/40 px-2 text-xs text-brand hover:text-ink"
            title="This face looks like faces already named {hint.name}. Click to name it."
            onclick={() => give(hint.name, selected)}
          >
            <Icon name="scanFace" size={12} />
            <span class="min-w-0 truncate">{hint.name}</span>
            <span class="opacity-70">?</span>
          </button>
        </div>
      {/if}
      {#if onPhoto.length && !selected.person}
        <div class="flex flex-wrap gap-1">
          {#each onPhoto as p (p)}
            <button
              type="button"
              class="inline-flex h-6 max-w-full items-center rounded-full border border-line bg-surface px-2.5 text-xs text-ink hover:border-[var(--border-strong)]"
              title="On this photo already: this face is {p}"
              onclick={() => give(p, selected)}><span class="truncate">{p}</span></button
            >
          {/each}
        </div>
      {/if}

      <NameInput bind:value={name} id="face-layer" label="Who is this?" autofocus onsubmit={() => give(name, selected)} onescape={close} />
      <div class="flex flex-wrap items-center gap-2">
        <button type="button" class="btn" disabled={!clean || store.busy} onclick={() => give(name, selected)}>
          <Icon name="check" size={14} />Name
        </button>
        {#if selected.person}
          <button type="button" class="btn-sm" disabled={store.busy} onclick={() => remove(selected)}>Remove the name</button>
        {:else if selected.ignored}
          <button type="button" class="btn-sm" onclick={() => aside(selected, false)}><Icon name="undo" size={13} />Bring it back</button>
        {:else}
          <button
            type="button"
            class="btn-sm"
            title="Not a person (a statue, a pattern): leave it out of the groups"
            onclick={() => aside(selected, true)}>Not a person</button
          >
        {/if}
      </div>
    </div>
  {/if}
</div>
