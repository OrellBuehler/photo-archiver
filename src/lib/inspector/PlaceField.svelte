<script lang="ts">
  import { untrack } from 'svelte'
  import { suggestPlaces } from '../api'
  import { MAX_NAME, formatPosition, placeKey, whereIs, type PlaceDraft } from '../places'
  import type { PlaceInfo, PlaceSuggestion } from '../types'
  import { plural } from '../types'
  import Icon from '../ui/Icon.svelte'

  let {
    draft = $bindable(),
    saved = null,
    shared = 0,
    error = null,
    oncommit,
    onescape,
    onrename,
    input = $bindable(),
    placeholder = 'Where was it taken?',
    label = 'Place',
  }: {
    draft: PlaceDraft
    saved?: PlaceInfo | null
    shared?: number
    error?: string | null
    oncommit?: (enter: boolean) => void
    onescape?: () => void
    onrename?: (from: string, to: string) => void
    input?: HTMLInputElement | HTMLTextAreaElement
    placeholder?: string
    label?: string
  } = $props()

  let wrap = $state<HTMLDivElement>()
  let box = $state<HTMLDivElement>()
  // Opens upwards when the list would not fit under the field.
  let up = $state(false)
  let focused = $state(false)
  // Places are offered when the field is empty, once something is typed, or
  // when asked for with the arrow keys.
  let wanted = $state(false)
  let active = $state(-1)
  let suggestions = $state<PlaceSuggestion[]>([])
  let asked = $state<string | null>(null)
  // Whether the position was typed here, so a name found later does not overwrite it.
  let touched = $state(false)
  let renaming = $state(false)
  let renamed = $state('')

  let timer: ReturnType<typeof setTimeout> | undefined
  let seq = 0

  function ask(query: string) {
    clearTimeout(timer)
    timer = setTimeout(async () => {
      const mine = ++seq
      try {
        const found = await suggestPlaces(query)
        if (mine !== seq) return
        suggestions = found
        asked = query
        active = -1
      } catch {
        if (mine === seq) suggestions = []
      }
    }, 70)
  }

  const options = $derived(focused && wanted ? suggestions : [])

  $effect(() => {
    if (!options.length) return
    untrack(() => {
      const r = box?.getBoundingClientRect()
      if (!r) return
      const below = window.innerHeight - 40 - r.bottom
      up = below < 200 && r.top > below
    })
  })
  const named = $derived(draft.name.trim() !== '')
  const where = $derived(draft.picked && placeKey(draft.picked.name) === placeKey(draft.name) ? whereIs(draft.picked) : '')
  const here = $derived(!!saved && placeKey(saved.name) === placeKey(draft.name))
  const positionOf = (p: PlaceInfo) => (p.lat != null && p.lon != null ? formatPosition(p.lat, p.lon) : '')

  function pick(s: PlaceSuggestion) {
    draft = { name: s.place.name, coords: positionOf(s.place), picked: s.place }
    touched = false
    wanted = false
    active = -1
    oncommit?.(false)
  }

  // A name that is exactly a place already known brings its position along.
  $effect(() => {
    void suggestions
    const name = draft.name
    untrack(() => {
      const key = placeKey(name)
      if (!focused || !key || draft.picked || touched || draft.coords.trim()) return
      if (asked == null || placeKey(asked) !== key) return
      const hit = suggestions.find((s) => placeKey(s.place.name) === key)
      if (hit) draft = { ...draft, coords: positionOf(hit.place), picked: hit.place }
    })
  })

  function onName() {
    if (draft.picked && placeKey(draft.picked.name) !== placeKey(draft.name)) {
      draft = { ...draft, picked: null, coords: touched ? draft.coords : '' }
    }
    wanted = true
    ask(draft.name)
  }

  function onFocus() {
    focused = true
    touched = false
    if (!named) {
      wanted = true
      ask('')
    }
  }

  function onFocusOut(e: FocusEvent) {
    if (e.relatedTarget instanceof Node && wrap?.contains(e.relatedTarget)) return
    focused = false
    wanted = false
    active = -1
    clearTimeout(timer)
    seq++
    oncommit?.(false)
  }

  function onKey(e: KeyboardEvent) {
    if (e.isComposing) return
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault()
      if (!options.length) {
        wanted = true
        ask(draft.name)
        return
      }
      if (e.key === 'ArrowDown') active = (active + 1) % options.length
      else active = active <= 0 ? options.length - 1 : active - 1
    } else if (e.key === 'Enter') {
      e.preventDefault()
      if (active >= 0 && options[active]) pick(options[active])
      else oncommit?.(true)
    } else if (e.key === 'Escape') {
      e.preventDefault()
      if (options.length) {
        wanted = false
        active = -1
      } else {
        onescape?.()
      }
    }
  }

  function onCoordsKey(e: KeyboardEvent) {
    if (e.isComposing) return
    if (e.key === 'Enter') {
      e.preventDefault()
      oncommit?.(true)
    } else if (e.key === 'Escape') {
      e.preventDefault()
      onescape?.()
    }
  }

  function finishRename() {
    const to = renamed
    renaming = false
    if (saved && to.trim() && to.trim() !== saved.name) onrename?.(saved.name, to)
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="flex flex-col gap-1" bind:this={wrap} onfocusout={onFocusOut}>
  <div class="flex h-4 items-center justify-between">
    <span class="eyebrow">{label}</span>
    {#if saved && onrename && !renaming}
      <button
        type="button"
        class="flex items-center gap-1 text-[11px] text-ink-faint transition-colors hover:text-brand"
        title="Spell {saved.name} differently on every photo there"
        onclick={() => {
          renaming = true
          renamed = saved.name
        }}
      >
        <Icon name="edit" size={11} />Rename everywhere
      </button>
    {/if}
  </div>
  {#if renaming && saved}
    <!-- svelte-ignore a11y_autofocus -->
    <input
      class="input"
      bind:value={renamed}
      maxlength={MAX_NAME}
      aria-label="New spelling of {saved.name}"
      autofocus
      onblur={() => (renaming = false)}
      onkeydown={(e) => {
        if (e.isComposing) return
        if (e.key === 'Enter') {
          e.preventDefault()
          finishRename()
        } else if (e.key === 'Escape') {
          e.preventDefault()
          renaming = false
        }
      }}
    />
    <p class="text-[11px] leading-snug text-ink-faint">
      Enter spells it this way on {plural(Math.max(shared, 1), 'photo')}. Esc leaves it as it is.
    </p>
  {:else}
    <div class="relative" bind:this={box}>
      <input
        bind:this={input}
        bind:value={draft.name}
        class="input"
        {placeholder}
        maxlength={MAX_NAME}
        autocomplete="off"
        role="combobox"
        aria-label={label}
        aria-expanded={options.length > 0}
        aria-controls="place-options"
        aria-autocomplete="list"
        aria-activedescendant={active >= 0 ? `place-option-${active}` : undefined}
        onfocus={onFocus}
        oninput={onName}
        onkeydown={onKey}
      />
      {#if options.length}
        <ul
          id="place-options"
          role="listbox"
          class="absolute right-0 left-0 z-20 max-h-56 overflow-y-auto rounded-[6px] border border-line bg-surface-2 p-1 shadow-[var(--shadow-lg)] {up ? 'bottom-full mb-1' : 'top-full mt-1'}"
          onmousedown={(e) => e.preventDefault()}
        >
          {#each options as s, i (i)}
            {@const sub = whereIs(s.place)}
            <!-- svelte-ignore a11y_click_events_have_key_events -->
            <li
              id="place-option-{i}"
              role="option"
              aria-selected={i === active}
              class="flex min-h-8 cursor-pointer items-center gap-2 rounded-[4px] px-2 py-1 text-[13px] {i === active ? 'bg-brand-soft text-brand' : 'text-ink-dim hover:bg-surface hover:text-ink'}"
              onmouseenter={() => (active = i)}
              onclick={() => pick(s)}
            >
              <Icon name="mapPin" size={13} class="shrink-0" />
              <span class="min-w-0 flex-1">
                <span class="block truncate">{s.place.name}</span>
                {#if sub}<span class="block truncate text-[11px] {i === active ? 'text-brand/70' : 'text-ink-faint'}">{sub}</span>{/if}
              </span>
              {#if s.photos != null}
                <span class="text-[11px] text-ink-faint tabular-nums" title="{plural(s.photos, 'photo')} here">{s.photos}</span>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </div>
    {#if named}
      <input
        class="input tabular-nums"
        class:!border-danger={!!error}
        bind:value={draft.coords}
        placeholder="Coordinates, e.g. 46.6242, 8.0414"
        aria-label="Coordinates"
        autocomplete="off"
        spellcheck="false"
        oninput={() => (touched = true)}
        onkeydown={onCoordsKey}
      />
    {/if}
    {#if error}
      <p class="text-[11px] leading-snug text-danger">{error}</p>
    {:else if where}
      <p class="truncate text-[11px] leading-snug text-ink-faint" title={where}>{where}</p>
    {/if}
    {#if here && shared > 1}
      <p class="text-[11px] leading-snug text-ink-faint">
        {plural(shared, 'photo')} are here. A new position moves all of them.
      </p>
    {/if}
  {/if}
</div>
