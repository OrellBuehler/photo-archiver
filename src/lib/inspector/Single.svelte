<script lang="ts">
  import { untrack } from 'svelte'
  import { store, type Meta, type MetaField } from '../store.svelte'
  import { followTyped, pickPrecision, readYear, type Precision } from '../dates'
  import { MONTHS, STATUS, dateLabel, plural, type Image } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Badge from '../ui/Badge.svelte'
  import Thumb from '../ui/Thumb.svelte'
  import History from './History.svelte'
  import PrecisionPick from './PrecisionPick.svelte'

  let { image }: { image: Image } = $props()

  const fromImage = () => ({
    title: image.title ?? '',
    year: image.year?.toString() ?? '',
    precision: image.date_precision,
    month: image.month?.toString() ?? '',
    folder: image.folder ?? '',
  })

  let form = $state(fromImage())
  // What the form was last filled from, to tell typed edits from stale values.
  let base = fromImage()
  let saving = false
  const inputs: Partial<Record<MetaField, HTMLInputElement>> = $state({})

  // The typed year and the precision switch, read together.
  const read = $derived(readYear(form.year, form.precision))
  const yearValid = $derived(read !== null)
  const monthLocked = $derived(form.precision !== 'exact')
  const parsed = (): Meta => ({
    title: form.title.trim() || null,
    year: read?.year ?? null,
    month: form.month && !monthLocked ? Number(form.month) : null,
    date_precision: read?.precision ?? 'exact',
    folder: form.folder.trim() || null,
  })
  const dirty = $derived.by(() => {
    const m = parsed()
    return (
      m.title !== image.title ||
      m.year !== image.year ||
      m.month !== image.month ||
      m.date_precision !== image.date_precision ||
      m.folder !== image.folder
    )
  })
  const st = $derived(STATUS[image.status])
  const scanFile = $derived(image.source_path.replace(/#\d+$/, ''))
  const last = $derived(store.lastMeta)
  const lastLabel = $derived(
    last ? [last.year != null ? dateLabel(last) : null, last.folder].filter(Boolean).join(' · ') : '',
  )
  const lastDiffers = $derived(
    !!last &&
      ((last.year != null &&
        (last.year !== image.year || last.month !== image.month || last.date_precision !== image.date_precision)) ||
        (!!last.folder && last.folder !== image.folder)),
  )

  // Pick up changes made elsewhere (batch edits, "same as last", a restore).
  $effect(() => {
    void image.updated_at
    const next = fromImage()
    untrack(() => {
      if (JSON.stringify(form) === JSON.stringify(base)) form = next
      base = next
    })
  })

  // Land in the field the previous photo was being typed in.
  $effect(() => {
    const field = store.refocus
    if (!field) return
    untrack(() => {
      store.refocus = null
      inputs[field]?.focus()
      inputs[field]?.select()
    })
  })

  async function commit(advance: MetaField | null = null) {
    if (saving || !yearValid) return
    if (!dirty) {
      if (advance) {
        store.refocus = advance
        store.step(1)
      }
      return
    }
    saving = true
    try {
      const m = parsed()
      await store.saveMeta(image, m, advance)
      // Show the saved date plainly: "~1975" becomes 1975 with Circa lit.
      form.year = m.year?.toString() ?? ''
      form.precision = m.date_precision
    } finally {
      saving = false
    }
  }

  function pick(precision: Precision) {
    pickPrecision(form, precision)
    commit()
  }

  function onKey(e: KeyboardEvent, field: MetaField) {
    if (e.key === 'Enter') {
      e.preventDefault()
      commit(field)
    } else if (e.key === 'Escape') {
      e.preventDefault()
      form = fromImage()
      ;(e.currentTarget as HTMLElement).blur()
    } else if (e.key === '.' && field === 'year' && last && !/^\s*ca?$/i.test(form.year)) {
      e.preventDefault()
      form = fromImage()
      store.refocus = 'year'
      store.applyLast(true)
    }
  }

  function bytes(n: number | null) {
    if (n == null) return '—'
    if (n < 1024 * 1024) return `${Math.round(n / 1024)} KB`
    return `${(n / 1024 / 1024).toFixed(1)} MB`
  }
</script>

<div class="flex h-full flex-col overflow-y-auto">
  {#if store.view !== 'loupe'}
    <button
      class="group relative mx-3 mt-3 aspect-[4/3] shrink-0 overflow-hidden rounded-[8px] bg-[#0e0c0a]"
      onclick={() => store.openLoupe(image.id)}
      title="Open (Enter)"
    >
      <Thumb id={image.id} fit="contain" />
      <span class="absolute inset-0 grid place-items-center bg-black/40 opacity-0 transition-opacity group-hover:opacity-100">
        <span class="flex items-center gap-1.5 rounded-full bg-black/60 px-3 py-1 text-xs text-ink"><Icon name="maximize" size={13} />Open</span>
      </span>
    </button>
  {/if}

  <div class="flex items-center gap-1 px-3 pt-3">
    <span title={st?.hint}><Badge status={image.status} label={st?.label ?? image.status} /></span>
    <div class="ml-auto flex">
      {#if image.parts === 0}
        <button class="icon-btn" title="Rotate left ([)" aria-label="Rotate left" onclick={() => store.rotateTargets(false)}>
          <Icon name="rotateCcw" size={15} />
        </button>
        <button class="icon-btn" title="Rotate right (])" aria-label="Rotate right" onclick={() => store.rotateTargets(true)}>
          <Icon name="rotateCw" size={15} />
        </button>
      {/if}
      <button class="icon-btn" title="Show in folder" aria-label="Show in folder" onclick={() => store.reveal(image.id)}>
        <Icon name="external" size={15} />
      </button>
      {#if image.parts === 0}
        <button class="icon-btn hover:!text-danger" title="Remove from library (Del)" aria-label="Remove" onclick={() => store.deleteTargets()}>
          <Icon name="trash" size={15} />
        </button>
      {/if}
    </div>
  </div>

  {#if image.status === 'failed'}
    <div class="mx-3 mt-2 rounded-[8px] border border-danger/30 bg-danger-soft p-3">
      <p class="text-xs font-medium text-ink">The last restore failed</p>
      {#if image.error}<p class="mt-1 text-[11px] leading-snug break-words text-ink-dim select-text">{image.error}</p>{/if}
      <button class="btn-sm mt-2.5" onclick={() => store.openInspector('restore')}><Icon name="refresh" size={13} />Try again…</button>
    </div>
  {/if}

  {#if image.parts > 0}
    <section class="flex flex-col gap-2 border-b border-line px-3 py-3">
      <h3 class="eyebrow">Several photos on one scan</h3>
      <p class="text-xs leading-snug text-ink-dim">
        This scan was split into {plural(image.parts, 'photo')}. Date and restore those; the scan itself stays as it is.
      </p>
      <div class="flex flex-wrap gap-1.5">
        <button class="btn-sm" onclick={() => store.showParts(image)}><Icon name="grid" size={13} />Show the photos</button>
        <button class="btn-sm" title="Put the scan back in the inbox and remove its photos" onclick={() => store.rejoin(image.id)}>
          <Icon name="history" size={13} />Rejoin…
        </button>
      </div>
    </section>
  {:else}
    <section class="flex flex-col gap-2.5 border-b border-line px-3 pt-3 pb-4">
      <div class="grid grid-cols-[96px_1fr] gap-2">
        <label class="flex flex-col gap-1">
          <span class="eyebrow">Year</span>
          <input
            bind:this={inputs.year}
            class="input tabular-nums"
            class:!border-danger={!yearValid}
            bind:value={form.year}
            placeholder="YYYY"
            maxlength="12"
            oninput={() => followTyped(form)}
            onchange={() => commit()}
            onkeydown={(e) => onKey(e, 'year')}
          />
        </label>
        <label class="flex flex-col gap-1">
          <span class="eyebrow">Month</span>
          <select
            class="input disabled:opacity-40"
            bind:value={form.month}
            disabled={monthLocked}
            title={monthLocked ? 'Only an exact date has a month' : undefined}
            onchange={() => commit()}
          >
            <option value="">Unknown</option>
            {#each MONTHS.slice(1) as name, i (i)}
              <option value={String(i + 1)}>{name}</option>
            {/each}
          </select>
        </label>
      </div>
      <PrecisionPick value={form.precision} onpick={pick} />
      {#if !yearValid}
        <p class="-mt-1 text-[11px] text-danger">A year looks like 1978, ca 1975 or 1970s.</p>
      {/if}
      <label class="flex flex-col gap-1">
        <span class="eyebrow">Title</span>
        <input
          bind:this={inputs.title}
          class="input"
          bind:value={form.title}
          placeholder="Who or what is this?"
          onchange={() => commit()}
          onkeydown={(e) => onKey(e, 'title')}
        />
      </label>
      <label class="flex flex-col gap-1">
        <span class="eyebrow">Folder</span>
        <input
          bind:this={inputs.folder}
          class="input"
          bind:value={form.folder}
          placeholder="None — filed by year"
          list="folder-suggestions"
          onchange={() => commit()}
          onkeydown={(e) => onKey(e, 'folder')}
        />
        <datalist id="folder-suggestions">
          {#each store.counts.folders as fl (fl.value)}<option value={fl.value}></option>{/each}
        </datalist>
      </label>
      {#if lastDiffers}
        <button class="btn-sm justify-start" title="Give this photo the date of the last one you edited (.)" onclick={() => store.applyLast()}>
          <Icon name="repeat" size={13} />
          <span class="truncate">Same as last: {lastLabel}</span>
          <span class="kbd ml-auto">.</span>
        </button>
      {/if}
      <p class="text-[11px] leading-snug text-ink-faint">
        <span class="kbd">Enter</span> saves and moves to the next photo. Not sure of the year? Type
        <span class="kbd">ca 1975</span> or <span class="kbd">1970s</span>.
      </p>
    </section>

    <section class="border-b border-line px-3 py-3">
      {#if !image.organized_path}
        <h3 class="eyebrow mb-2">Restoration</h3>
        <p class="text-xs text-ink-faint">Still an untouched scan.</p>
        <button class="btn-sm mt-2" onclick={() => store.openInspector('restore')}><Icon name="wand" size={13} />Restore…</button>
      {:else}
        <History {image} />
        <div class="mt-2.5 flex gap-1.5">
          <button class="btn-sm" onclick={() => store.openInspector('restore')}><Icon name="wand" size={13} />More steps…</button>
          <button class="btn-sm" title="Discard the archive copy and every step" onclick={() => store.resetTargets()}>Start over</button>
        </div>
      {/if}
    </section>

    {#if image.parent_id != null}
      {@const scan = image.parent_id}
      <section class="flex flex-col gap-2 border-b border-line px-3 py-3">
        <h3 class="eyebrow">Cut from a scan</h3>
        <p class="text-xs text-ink-faint">Photo {image.split_index} of a scan with several photos.</p>
        <div class="flex flex-wrap gap-1.5">
          <button class="btn-sm" onclick={() => store.showScan(image)}><Icon name="image" size={13} />Show the whole scan</button>
          <button class="btn-sm" title="Remove the photos cut from the scan and put the scan back in the inbox" onclick={() => store.rejoin(scan)}>
            <Icon name="history" size={13} />Undo the split…
          </button>
        </div>
      </section>
    {/if}
  {/if}

  <section class="px-3 py-3">
    <h3 class="eyebrow mb-2">File</h3>
    <dl class="grid grid-cols-[64px_1fr] gap-x-3 gap-y-1.5 text-xs">
      <dt class="text-ink-faint">Scan</dt>
      <dd class="truncate text-ink select-text" title={scanFile}>{scanFile}{image.split_index != null ? ` · photo ${image.split_index}` : ''}</dd>
      <dt class="text-ink-faint">Size</dt>
      <dd class="text-ink tabular-nums">{image.width ?? '?'} × {image.height ?? '?'} · {bytes(image.file_size)}</dd>
      {#if image.organized_path}
        <dt class="text-ink-faint">Archive</dt>
        <dd class="truncate text-ink select-text" title={image.organized_path}>{image.organized_path.replace(/^organized\//, '')}</dd>
      {/if}
    </dl>
  </section>
</div>
