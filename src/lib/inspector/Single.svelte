<script lang="ts">
  import { untrack } from 'svelte'
  import { store, type Meta, type MetaField } from '../store.svelte'
  import { archiveDepth, getImage, suggestNames } from '../api'
  import { followTyped, pickPrecision, readYear, type Precision } from '../dates'
  import { MONTHS, REVIEW, STATUS, dateLabel, plural, type Image, type Suggestion } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Badge from '../ui/Badge.svelte'
  import Thumb from '../ui/Thumb.svelte'
  import { nameKey, withNames } from '../people'
  import { differs, draftOfPlace, placeKey, placeOf, readDraft, whereIs } from '../places'
  import History from './History.svelte'
  import PeopleField from './PeopleField.svelte'
  import PlaceField from './PlaceField.svelte'
  import PrecisionPick from './PrecisionPick.svelte'

  let { image }: { image: Image } = $props()

  // Bits per channel of the filed copy: said when it has more than a JPEG's 8.
  let depth = $state<number | null>(null)
  $effect(() => {
    const id = image.id
    void image.updated_at
    void store.thumbVersion
    depth = null
    if (!image.organized_path) return
    let live = true
    archiveDepth(id)
      .then((bits) => {
        if (live) depth = bits
      })
      .catch(() => {})
    return () => {
      live = false
    }
  })

  const fromImage = () => ({
    title: image.title ?? '',
    caption: image.caption ?? '',
    year: image.year?.toString() ?? '',
    precision: image.date_precision,
    month: image.month?.toString() ?? '',
    folder: image.folder ?? '',
  })

  let form = $state(fromImage())
  // What the form was last filled from, to tell typed edits from stale values.
  let base = fromImage()
  let saving = false
  const inputs: Partial<Record<MetaField, HTMLInputElement | HTMLTextAreaElement>> = $state({})

  // The people are saved as they are changed, one save after the other.
  const peopleOf = () => [...image.people]
  let people = $state(peopleOf())
  let saves = $state(0)
  let chain: Promise<unknown> = Promise.resolve()
  const before = $derived(store.previousOf(image.id))
  const canLinkBefore = $derived(!!before && store.loose(before) && store.loose(image))
  const beforeNew = $derived(
    !!before && before.people.some((p) => !people.some((q) => nameKey(q) === nameKey(p))),
  )

  // Names the faces of this photo suggest, until accepted or dismissed.
  let suggested = $state<Suggestion[]>([])
  let dismissed = $state<string[]>([])
  let asked = 0
  const offered = $derived(
    suggested.filter((s) => !dismissed.includes(`${image.id}:${s.face_id}`) && !people.some((p) => nameKey(p) === nameKey(s.name))),
  )

  $effect(() => {
    const id = image.id
    void image.updated_at
    if (saves > 0) return
    const n = ++asked
    untrack(() => {
      suggestNames(id)
        .then((s) => n === asked && (suggested = s))
        .catch(() => n === asked && (suggested = []))
    })
  })

  function accept(s: Suggestion) {
    people = withNames(people, [s.name])
    saves++
    chain = chain.then(() => store.acceptSuggestion(image, s)).finally(() => saves--)
  }

  // The place is saved when the field is left or Enter is pressed.
  const placeFromImage = () => draftOfPlace(placeOf(image))
  let place = $state(placeFromImage())
  let placeBase = placeFromImage()
  let placeError = $state<string | null>(null)
  let placeSaving = false
  const savedPlace = $derived(placeOf(image))
  const placeShared = $derived(
    image.place ? (store.counts.places.find((p) => placeKey(p.value) === placeKey(image.place ?? ''))?.count ?? 0) : 0,
  )
  const beforePlace = $derived(before ? placeOf(before) : null)
  const beforeNewPlace = $derived(!!beforePlace && (!image.place || placeKey(image.place) !== placeKey(beforePlace.name)))

  function settlePlace(saved: Image | null) {
    placeBase = draftOfPlace(saved ? placeOf(saved) : null)
    place = draftOfPlace(saved ? placeOf(saved) : null)
  }

  async function commitPlace(advance = false) {
    if (placeSaving) return
    placeSaving = true
    try {
      if (differs(place, placeBase)) {
        const read = await readDraft(place)
        if ('error' in read) {
          placeError = read.error
          return
        }
        placeError = null
        const was = placeOf(image)
        if (read.place && was && read.place.lat == null && was.lat != null && placeKey(read.place.name) === placeKey(was.name)) {
          await store.movePlace(was.name, null)
          settlePlace(await getImage(image.id).catch(() => null))
        } else {
          const saved = await store.setPlace(image, read.place)
          if (!saved) return
          settlePlace(saved)
        }
      } else {
        placeError = null
      }
      if (advance) {
        store.refocus = 'place'
        store.step(1)
      }
    } finally {
      placeSaving = false
    }
  }

  function leavePlace(el: HTMLElement | null) {
    place = placeFromImage()
    placeError = null
    el?.blur()
  }

  function changePeople(next: string[]) {
    people = next
    saves++
    chain = chain.then(() => store.setPeople(image, next)).finally(() => saves--)
  }

  // The typed year and the precision switch, read together.
  const read = $derived(readYear(form.year, form.precision))
  const yearValid = $derived(read !== null)
  const monthLocked = $derived(form.precision !== 'exact')
  const parsed = (): Meta => ({
    title: form.title.trim() || null,
    caption: form.caption.trim() || null,
    year: read?.year ?? null,
    month: form.month && !monthLocked ? Number(form.month) : null,
    date_precision: read?.precision ?? 'exact',
    folder: form.folder.trim() || null,
  })
  const dirty = $derived.by(() => {
    const m = parsed()
    return (
      m.title !== image.title ||
      m.caption !== image.caption ||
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

  // Pick up a place set elsewhere (the batch panel, "same place as before").
  $effect(() => {
    void image.updated_at
    void image.place
    void image.place_lat
    void image.place_lon
    const next = placeFromImage()
    untrack(() => {
      if (!differs(place, placeBase)) place = next
      placeBase = placeFromImage()
    })
  })

  // Show who is on the photo once what was typed has been saved.
  $effect(() => {
    void image.updated_at
    void image.people.length
    if (saves === 0) untrack(() => (people = peopleOf()))
  })

  // Land in the field the previous photo was being typed in.
  $effect(() => {
    const field = store.refocus
    if (!field) return
    untrack(() => {
      store.refocus = null
      const el = inputs[field]
      el?.focus()
      // A caption is edited, not replaced: the cursor goes to its end.
      if (field === 'caption') el?.setSelectionRange(el.value.length, el.value.length)
      else el?.select()
    })
  })

  // The caption field is as tall as its text, up to a limit.
  $effect(() => {
    void form.caption
    const el = inputs.caption
    if (!el) return
    el.style.height = 'auto'
    el.style.height = `${el.scrollHeight + el.offsetHeight - el.clientHeight}px`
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

  // Enter is a line break here; Ctrl or Cmd with it saves and moves on.
  function onCaptionKey(e: KeyboardEvent) {
    if (e.isComposing) return
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
      e.preventDefault()
      commit('caption')
    } else if (e.key === 'Escape') {
      e.preventDefault()
      form = fromImage()
      ;(e.currentTarget as HTMLElement).blur()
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
    {#if image.review}
      <span class="ml-1 flex items-center gap-1 text-[11px] font-medium" style="color: {REVIEW[image.review].color};" title={REVIEW[image.review].hint}>
        <Icon name={REVIEW[image.review].icon} size={12} stroke={2.2} />{REVIEW[image.review].label}
      </span>
    {/if}
    <div class="ml-auto flex">
      {#if image.parts === 0}
        <button class="icon-btn" title="Rotate left ([)" aria-label="Rotate left" onclick={() => store.rotateTargets(false)}>
          <Icon name="rotateCcw" size={15} />
        </button>
        <button class="icon-btn" title="Rotate right (])" aria-label="Rotate right" onclick={() => store.rotateTargets(true)}>
          <Icon name="rotateCw" size={15} />
        </button>
        <button class="icon-btn" title="Mirror a slide scanned back to front (M)" aria-label="Mirror" onclick={() => store.mirrorTargets()}>
          <Icon name="mirror" size={15} />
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
        <span class="eyebrow">Caption</span>
        <textarea
          bind:this={inputs.caption}
          class="input h-auto max-h-48 min-h-[3.25rem] resize-none py-1.5 leading-snug"
          rows="2"
          maxlength="2000"
          bind:value={form.caption}
          placeholder="Who is in it, where, what happened"
          onchange={() => commit()}
          onkeydown={onCaptionKey}
        ></textarea>
      </label>
      <PeopleField
        bind:input={inputs.people}
        names={people}
        onchange={changePeople}
        suggestions={offered}
        onaccept={accept}
        ondismiss={(s) => (dismissed = [...dismissed, `${image.id}:${s.face_id}`])}
        onrename={(from, to) => store.renamePerson(from, to)}
        onadvance={() => {
          store.refocus = 'people'
          store.step(1)
        }}
        placeholder="Who is in it? Enter adds a name"
      />
      {#if before && beforeNew}
        <button
          class="btn-sm h-auto justify-start gap-2 py-1.5 text-left whitespace-normal"
          title="Add the people of the photo before this one (,)"
          onclick={() => store.samePeople()}
        >
          <Icon name="repeat" size={13} />
          <span class="min-w-0 flex-1">
            <span class="block">Same people as the photo before</span>
            <span class="block truncate text-[11px] text-ink-faint">
              {before.title ?? before.scan_id ?? before.filename} · {before.people.join(', ')}
            </span>
          </span>
          <span class="kbd">,</span>
        </button>
      {/if}
      <PlaceField
        bind:input={inputs.place}
        bind:draft={place}
        saved={savedPlace}
        shared={placeShared}
        error={placeError}
        oncommit={(enter) => commitPlace(enter)}
        onescape={() => leavePlace(document.activeElement as HTMLElement | null)}
        onrename={(from, to) => store.renamePlace(from, to)}
      />
      {#if before && beforePlace && beforeNewPlace}
        <button
          class="btn-sm h-auto justify-start gap-2 py-1.5 text-left whitespace-normal"
          title="Give this photo the place of the photo before this one (Shift+L)"
          onclick={() => store.samePlace()}
        >
          <Icon name="repeat" size={13} />
          <span class="min-w-0 flex-1">
            <span class="block">Same place as the photo before</span>
            <span class="block truncate text-[11px] text-ink-faint">
              {before.title ?? before.scan_id ?? before.filename} · {[beforePlace.name, whereIs(beforePlace)].filter(Boolean).join(', ')}
            </span>
          </span>
          <span class="kbd">Shift</span><span class="kbd">L</span>
        </button>
      {/if}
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
      <p class="-mt-1 text-[11px] leading-snug text-ink-faint">
        The caption goes into the archive copy, where photo libraries show it.
        <span class="kbd">Ctrl</span> <span class="kbd">Enter</span> saves it and moves on.
      </p>
      <p class="-mt-1 text-[11px] leading-snug text-ink-faint">
        The place goes into the copy as its name and, with coordinates, as GPS. Type or paste them: 46.6242, 8.0414.
        <span class="kbd">L</span> jumps to the field.
      </p>
      <p class="-mt-1 text-[11px] leading-snug text-ink-faint">
        Names go into the copy too, as tags. A comma or <span class="kbd">Enter</span> adds one; click a name to
        spell it differently on every photo.
      </p>
    </section>

    <section class="flex flex-col gap-2 border-b border-line px-3 py-3">
      <h3 class="eyebrow">Back of the print</h3>
      {#if image.back_id != null}
        <div class="flex items-start gap-3">
          <button
            class="relative h-16 w-20 shrink-0 overflow-hidden rounded-[6px] bg-[#0e0c0a]"
            title="See the back (B, or Alt+B while typing)"
            aria-label="See the back"
            onclick={() => store.flip(image.id)}
          >
            <Thumb id={image.back_id} fit="contain" />
          </button>
          <div class="flex min-w-0 flex-col gap-1.5">
            <p class="text-xs leading-snug text-ink-dim">
              {image.organized_path ? 'Filed next to this photo, with _back after its name.' : 'It is filed next to this photo, with _back after its name, once the photo is filed.'}
            </p>
            <div class="flex items-center gap-1">
              <button class="icon-btn" title="Turn the back left" aria-label="Turn the back left" onclick={() => store.rotateBack(image, false)}>
                <Icon name="rotateCcw" size={15} />
              </button>
              <button class="icon-btn" title="Turn the back right" aria-label="Turn the back right" onclick={() => store.rotateBack(image, true)}>
                <Icon name="rotateCw" size={15} />
              </button>
              <button class="btn-sm" title="Make the back a photo of its own again" onclick={() => store.unlinkBack(image.id)}>Unlink</button>
            </div>
          </div>
        </div>
      {:else}
        <p class="text-xs leading-snug text-ink-faint">
          Scanned the back as well? Select both scans and make the second the back of the first.
        </p>
        {#if canLinkBefore}
          <button class="btn-sm h-auto justify-start py-1.5 text-left whitespace-normal" onclick={() => store.linkToPrevious(image)}>
            <Icon name="flip" size={13} />This is the back of the previous photo
          </button>
        {/if}
      {/if}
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
        {#if depth != null && depth > 8}
          <dt class="text-ink-faint">Depth</dt>
          <dd class="text-ink" title="Bits per colour channel of the copy in the archive. A JPEG has 8; the models work on 8, and a step that uses one writes an 8-bit copy.">{depth} bits per channel</dd>
        {/if}
      {/if}
    </dl>
  </section>
</div>
