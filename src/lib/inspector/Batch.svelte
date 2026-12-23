<script lang="ts">
  import { peopleOn, placesOn } from '../api'
  import { store } from '../store.svelte'
  import { followTyped, pickPrecision, readYear, type Precision } from '../dates'
  import { emptyDraft, readDraft } from '../places'
  import { MONTHS, dateLabel, plural } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Thumb from '../ui/Thumb.svelte'
  import PeopleField from './PeopleField.svelte'
  import PlaceField from './PlaceField.svelte'
  import PrecisionPick from './PrecisionPick.svelte'

  const blank = () => ({ title: '', caption: '', year: '', precision: 'exact' as Precision, month: '', folder: '' })
  let form = $state(blank())
  let captionEl = $state<HTMLTextAreaElement>()
  let adding = $state<string[]>([])
  let onThem = $state<{ value: string; count: number }[]>([])
  let putting = $state(emptyDraft())
  let puttingError = $state<string | null>(null)
  let placedOn = $state<{ value: string; count: number }[]>([])
  const placed = $derived(placedOn.reduce((n, p) => n + p.count, 0))

  const ids = $derived([...store.selected])
  // Two photos: the second, in the grid's order, is the back of the first, unless swapped.
  let swapped = $state(false)
  const pair = $derived.by(() => {
    const [a, b] = store.selectedInOrder
    return ids.length === 2 && a && b ? (swapped ? [b, a] : [a, b]) : null
  })
  const linkable = $derived(!!pair && store.loose(pair[0]) && store.loose(pair[1]))
  $effect(() => {
    void ids.join()
    swapped = false
  })
  const read = $derived(readYear(form.year, form.precision))
  const yearValid = $derived(read !== null)
  const monthLocked = $derived(form.precision !== 'exact')
  const hasMeta = $derived(
    form.title.trim() !== '' || form.caption.trim() !== '' || form.year.trim() !== '' || form.month !== '',
  )
  const canApply = $derived(yearValid && (hasMeta || form.folder.trim() !== ''))
  const last = $derived(store.lastMeta)
  const lastLabel = $derived(
    last ? [last.year != null ? dateLabel(last) : null, last.folder].filter(Boolean).join(' · ') : '',
  )

  async function apply() {
    if (!canApply) return
    const folder = form.folder.trim()
    if (hasMeta) {
      await store.editTargets(
        read?.year ?? null,
        form.month && !monthLocked ? Number(form.month) : null,
        read?.precision ?? 'exact',
        form.title.trim() || null,
        form.caption.trim() || null,
      )
    }
    if (folder) await store.setFolderTargets(folder)
    form = blank()
  }

  async function addPeople() {
    if (!adding.length) return
    if (await store.addPeopleTargets(adding)) adding = []
  }

  async function putHere() {
    if (!putting.name.trim()) return
    const read = await readDraft(putting)
    if ('error' in read) {
      puttingError = read.error
      return
    }
    puttingError = null
    if (read.place && (await store.setPlaceTargets(read.place))) putting = emptyDraft()
  }

  async function takePlaceOff() {
    if (await store.setPlaceTargets(null)) putting = emptyDraft()
  }

  // Where the selected photos were taken.
  let askedPlaces = 0
  $effect(() => {
    void store.images
    const mine = ++askedPlaces
    placesOn(ids)
      .then((found) => {
        if (mine === askedPlaces) placedOn = found
      })
      .catch(() => {})
  })

  // Who is on the selected photos, to take them off again.
  let asked = 0
  $effect(() => {
    void store.images
    const mine = ++asked
    peopleOn(ids)
      .then((found) => {
        if (mine === asked) onThem = found
      })
      .catch(() => {})
  })

  // The caption field is as tall as its text, up to a limit.
  $effect(() => {
    void form.caption
    const el = captionEl
    if (!el) return
    el.style.height = 'auto'
    el.style.height = `${el.scrollHeight + el.offsetHeight - el.clientHeight}px`
  })
</script>

<div class="flex h-full flex-col overflow-y-auto">
  <div class="flex items-center gap-3 px-3 pt-4 pb-3">
    <div class="relative h-14 w-16 shrink-0">
      {#each ids.slice(0, 3) as id, i (id)}
        <div
          class="absolute h-12 w-12 overflow-hidden rounded-[5px] border-2 border-surface bg-surface-2 shadow-[var(--shadow-sm)]"
          style="left: {i * 7}px; top: {i * 3}px; transform: rotate({(i - 1) * 5}deg); z-index: {3 - i};"
        >
          <Thumb {id} />
        </div>
      {/each}
    </div>
    <div class="min-w-0">
      <p class="text-[15px] font-semibold text-ink">{ids.length} photos</p>
      <button class="text-xs text-ink-dim hover:text-ink" onclick={() => store.clearSelection()}>Clear selection</button>
    </div>
  </div>

  <div class="flex gap-1 border-b border-line px-3 pb-3">
    <button class="btn-sm flex-1" onclick={() => store.rotateTargets(false)}><Icon name="rotateCcw" size={13} />Left</button>
    <button class="btn-sm flex-1" onclick={() => store.rotateTargets(true)}><Icon name="rotateCw" size={13} />Right</button>
    <button class="btn-sm flex-1" title="Mirror slides scanned back to front (M)" onclick={() => store.mirrorTargets()}><Icon name="mirror" size={13} />Mirror</button>
    <button class="btn-sm flex-1" onclick={() => store.openInspector('restore')}><Icon name="wand" size={13} />Restore</button>
  </div>

  {#if pair}
    <section class="flex flex-col gap-2.5 border-b border-line px-3 py-4">
      <div>
        <h3 class="eyebrow">Print and back</h3>
        <p class="mt-0.5 text-[11px] text-ink-faint">Is one of these the back of the other? Swap them if the first is the back.</p>
      </div>
      <div class="grid grid-cols-[1fr_auto_1fr] items-center gap-2">
        {#each [pair[0], pair[1]] as photo, i (photo.id)}
          <div class="flex min-w-0 flex-col gap-1 {i === 1 ? 'order-3' : ''}">
            <span class="eyebrow">{i === 0 ? 'Print' : 'Back'}</span>
            <div class="aspect-[4/3] overflow-hidden rounded-[5px] bg-[#0e0c0a]"><Thumb id={photo.id} fit="contain" /></div>
            <span class="truncate text-[11px] text-ink-dim" title={photo.filename}>{photo.title ?? photo.scan_id ?? photo.filename}</span>
          </div>
        {/each}
        <button class="icon-btn order-2" title="Swap print and back" aria-label="Swap print and back" onclick={() => (swapped = !swapped)}>
          <Icon name="repeat" size={15} />
        </button>
      </div>
      <button class="btn-sm justify-center" disabled={!linkable} onclick={() => store.linkBack(pair[0], pair[1])}>
        <Icon name="flip" size={13} />Link as the back
      </button>
      {#if !linkable}
        <p class="-mt-1 text-[11px] text-ink-faint">A scan that was split, or that already has a back or is one, cannot be linked.</p>
      {/if}
    </section>
  {:else if ids.length > 2}
    <section class="flex flex-col gap-2.5 border-b border-line px-3 py-4">
      <div>
        <h3 class="eyebrow">Prints and their backs</h3>
        <p class="mt-0.5 text-[11px] text-ink-faint">
          Scanned print, back, print, back…? Every second scan becomes the back of the one before it, in the order of the grid.
        </p>
      </div>
      <button class="btn-sm justify-center" disabled={ids.length % 2 === 1} onclick={() => store.pairSelected()}>
        <Icon name="flip" size={13} />Pair every second scan as a back…
      </button>
      {#if ids.length % 2 === 1}
        <p class="-mt-1 text-[11px] text-ink-faint">Select an even number of scans. {ids.length} is odd.</p>
      {/if}
    </section>
  {/if}

  <section class="flex flex-col gap-2.5 border-b border-line px-3 py-4">
    <div>
      <h3 class="eyebrow">Date, title, caption and folder</h3>
      <p class="mt-0.5 text-[11px] text-ink-faint">Only what you fill in changes. Filed copies move along.</p>
    </div>
    <div class="grid grid-cols-[96px_1fr] gap-2">
      <input
        class="input tabular-nums"
        class:!border-danger={!yearValid}
        bind:value={form.year}
        placeholder="Year"
        maxlength="12"
        oninput={() => followTyped(form)}
        onkeydown={(e) => e.key === 'Enter' && apply()}
      />
      <select
        class="input disabled:opacity-40"
        bind:value={form.month}
        disabled={monthLocked}
        title={monthLocked ? 'Only an exact date has a month' : undefined}
      >
        <option value="">Month —</option>
        {#each MONTHS.slice(1) as name, i (i)}
          <option value={String(i + 1)}>{name}</option>
        {/each}
      </select>
    </div>
    <PrecisionPick value={form.precision} onpick={(p) => pickPrecision(form, p)} />
    {#if !yearValid}
      <p class="-mt-1 text-[11px] text-danger">A year looks like 1978, ca 1975 or 1970s.</p>
    {/if}
    <input class="input" bind:value={form.title} placeholder="Title" onkeydown={(e) => e.key === 'Enter' && apply()} />
    <textarea
      bind:this={captionEl}
      class="input h-auto max-h-48 min-h-[3.25rem] resize-none py-1.5 leading-snug"
      rows="2"
      maxlength="2000"
      bind:value={form.caption}
      placeholder="Caption — the same for all {ids.length}"
      onkeydown={(e) => {
        if (e.key === 'Enter' && (e.ctrlKey || e.metaKey) && !e.isComposing) {
          e.preventDefault()
          apply()
        }
      }}
    ></textarea>
    {#if form.caption.trim() !== ''}
      <p class="-mt-1 text-[11px] leading-snug text-ink-faint">Replaces the caption each of these photos has now.</p>
    {/if}
    <input
      class="input"
      bind:value={form.folder}
      placeholder="Folder — e.g. Hochzeit 1978"
      list="batch-folder-suggestions"
      onkeydown={(e) => e.key === 'Enter' && apply()}
    />
    <datalist id="batch-folder-suggestions">
      {#each store.counts.folders as fl (fl.value)}<option value={fl.value}></option>{/each}
    </datalist>
    <button class="btn" disabled={!canApply} onclick={apply}>
      <Icon name="check" size={14} />Apply to {ids.length}
    </button>
    {#if lastLabel}
      <button class="btn-sm justify-start" onclick={() => store.applyLast()}>
        <Icon name="repeat" size={13} />
        <span class="truncate">Same as last: {lastLabel}</span>
        <span class="kbd ml-auto">.</span>
      </button>
    {/if}
  </section>

  <section class="flex flex-col gap-2.5 border-b border-line px-3 py-4">
    <div>
      <h3 class="eyebrow">People</h3>
      <p class="mt-0.5 text-[11px] text-ink-faint">Names are added to the ones each photo has already.</p>
    </div>
    <PeopleField
      label="Add to all {ids.length}"
      names={adding}
      onchange={(next) => (adding = next)}
      onadvance={addPeople}
      placeholder="Who is in them?"
    />
    <button class="btn-sm justify-center" disabled={!adding.length} onclick={addPeople}>
      <Icon name="user" size={13} />Add to {ids.length}
    </button>
    {#if onThem.length}
      <div class="flex flex-col gap-1">
        <span class="eyebrow">On these photos</span>
        <div class="flex flex-wrap gap-1">
          {#each onThem as p (p.value)}
            <span class="inline-flex h-6 max-w-full items-center gap-1 rounded-full border border-line bg-surface-2 pr-0.5 pl-2.5 text-xs text-ink">
              <span class="min-w-0 truncate">{p.value}</span>
              <span class="text-ink-faint tabular-nums">{p.count}</span>
              <button
                class="grid h-[18px] w-[18px] shrink-0 place-items-center rounded-full text-ink-faint hover:bg-surface hover:text-danger"
                title="Take {p.value} off these photos"
                aria-label="Take {p.value} off these photos"
                onclick={() => store.removePeopleTargets([p.value])}
              >
                <Icon name="x" size={10} stroke={2.2} />
              </button>
            </span>
          {/each}
        </div>
      </div>
    {/if}
  </section>

  <section class="flex flex-col gap-2.5 border-b border-line px-3 py-4">
    <div>
      <h3 class="eyebrow">Place</h3>
      <p class="mt-0.5 text-[11px] text-ink-faint">One place for all {ids.length}. Left empty, nothing changes.</p>
    </div>
    <PlaceField
      label="Where they were taken"
      bind:draft={putting}
      error={puttingError}
      oncommit={(enter) => enter && putHere()}
      onescape={() => {
        putting = emptyDraft()
        puttingError = null
        ;(document.activeElement as HTMLElement | null)?.blur()
      }}
      placeholder="Where were they taken?"
    />
    <button class="btn-sm justify-center" disabled={!putting.name.trim()} onclick={putHere}>
      <Icon name="mapPin" size={13} />Put {ids.length} photos here
    </button>
    {#if placedOn.length}
      <div class="flex flex-col gap-1">
        <span class="eyebrow">Now</span>
        <div class="flex flex-wrap gap-1">
          {#each placedOn as p (p.value)}
            <span class="inline-flex h-6 max-w-full items-center gap-1 rounded-full border border-line bg-surface-2 px-2.5 text-xs text-ink">
              <span class="min-w-0 truncate">{p.value}</span>
              <span class="text-ink-faint tabular-nums">{p.count}</span>
            </span>
          {/each}
          {#if placed < ids.length}
            <span class="inline-flex h-6 items-center gap-1 rounded-full border border-dashed border-line px-2.5 text-xs text-ink-faint">
              no place <span class="tabular-nums">{ids.length - placed}</span>
            </span>
          {/if}
        </div>
      </div>
      <button class="btn-sm justify-start" title="Take the place off {plural(placed, 'selected photo')}" onclick={takePlaceOff}>
        <Icon name="x" size={13} />Take the place off
      </button>
    {/if}
  </section>

  <section class="flex flex-col gap-1.5 px-3 py-4">
    <button class="btn-sm justify-start" onclick={() => store.setFolderTargets(null)}>
      <Icon name="folder" size={13} />Take out of their folder
    </button>
    <button class="btn-sm justify-start" onclick={() => store.resetTargets()}>
      <Icon name="history" size={13} />Start over from the scans
    </button>
    <button class="btn-danger justify-start" onclick={() => store.deleteTargets()}>
      <Icon name="trash" size={13} />Remove from library
    </button>
  </section>
</div>
