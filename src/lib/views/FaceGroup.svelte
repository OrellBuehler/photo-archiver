<script lang="ts">
  import { store } from '../store.svelte'
  import { MAX_NAME, cleanName, nameKey, suggest } from '../people'
  import { plural, type FaceGroup } from '../types'
  import FaceChip from '../ui/FaceChip.svelte'
  import Icon from '../ui/Icon.svelte'

  let { group, aside = false }: { group: FaceGroup; aside?: boolean } = $props()

  const PREVIEW = 7

  let name = $state('')
  let focused = $state(false)
  let active = $state(-1)
  let closed = $state(false)
  let open = $state(false)
  // Faces taken out of the group before it is named.
  let out = $state<Set<number>>(new Set())

  const kept = $derived(group.faces.filter((f) => !out.has(f)))
  const shown = $derived(open ? group.faces : group.faces.slice(0, PREVIEW))
  const clean = $derived(cleanName(name))
  const options = $derived(focused && !closed && clean ? suggest(name, store.counts.people, []) : [])
  const same = $derived(clean ? store.counts.people.find((p) => nameKey(p.value) === nameKey(clean)) : undefined)
  const guess = $derived(group.guess && nameKey(group.guess.name) !== nameKey(clean) ? group.guess.name : null)

  function toggle(id: number) {
    const next = new Set(out)
    if (next.has(id)) next.delete(id)
    else next.add(id)
    out = next
  }

  async function apply(as = clean) {
    if (!as || kept.length === 0 || store.busy) return
    await store.nameFaceGroup(as, kept)
  }

  function onKey(e: KeyboardEvent) {
    if (e.isComposing) return
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      if (!options.length) return
      e.preventDefault()
      if (e.key === 'ArrowDown') active = (active + 1) % options.length
      else active = active <= 0 ? options.length - 1 : active - 1
    } else if (e.key === 'Enter') {
      e.preventDefault()
      if (active >= 0 && options[active]) {
        name = options[active]
        active = -1
      } else apply()
    } else if (e.key === 'Escape') {
      e.preventDefault()
      if (options.length) closed = true
      else if (name) name = ''
      else (e.target as HTMLElement).blur()
      active = -1
    }
  }
</script>

<section class="flex flex-wrap items-start gap-x-6 gap-y-3 rounded-[8px] border border-line bg-surface p-3">
  <div class="min-w-[16rem] flex-1">
    <div class="flex flex-wrap gap-1.5">
      {#each shown as id (id)}
        {@const gone = out.has(id)}
        <button
          type="button"
          class="relative rounded-[6px] outline-offset-1 focus-visible:outline-2 focus-visible:outline-focus"
          style="box-shadow: {gone ? 'inset 0 0 0 2px var(--color-danger)' : 'none'};"
          aria-pressed={gone}
          aria-label={gone ? 'Put this face back' : 'This is not them'}
          title={gone ? 'Put this face back' : 'This is not them: leave it out'}
          onclick={() => toggle(id)}
        >
          <span class="block transition-opacity {gone ? 'opacity-30' : 'hover:opacity-80'}"><FaceChip {id} size={60} /></span>
          {#if gone}
            <span class="absolute inset-0 grid place-items-center text-danger"><Icon name="x" size={20} stroke={2.4} /></span>
          {/if}
        </button>
      {/each}
      {#if !open && group.faces.length > PREVIEW}
        <button
          type="button"
          class="grid h-[60px] min-w-[60px] place-items-center rounded-[6px] border border-dashed border-line px-2 text-xs text-ink-dim transition-colors hover:border-[var(--border-strong)] hover:text-ink"
          onclick={() => (open = true)}
        >
          +{group.faces.length - PREVIEW}
        </button>
      {/if}
    </div>
    <p class="mt-2 text-[11px] text-ink-faint">
      {#if open && group.faces.length > PREVIEW}
        <button type="button" class="hover:text-ink" onclick={() => (open = false)}>Show fewer</button> ·
      {/if}
      {#if aside}
        Faces that were set aside as not being a person.
      {:else if group.faces.length > 1}
        Click a face that is not them to leave it out.
      {:else}
        A face that looks like nobody else.
      {/if}
    </p>
  </div>

  <div class="flex w-72 shrink-0 flex-col gap-2">
    {#if aside}
      <p class="text-[13px] font-medium text-ink">Not a person <span class="font-normal text-ink-faint tabular-nums">· {plural(kept.length, 'photo')}</span></p>
      <div>
        <button type="button" class="btn-sm" disabled={kept.length === 0 || store.busy} onclick={() => store.setFacesAside(kept, false)}>
          <Icon name="undo" size={13} />Bring {kept.length === 1 ? 'it' : 'them'} back
        </button>
      </div>
    {:else}
      <p class="text-[13px] font-medium text-ink">
        Who is this? <span class="font-normal text-ink-faint tabular-nums">· {plural(kept.length, 'photo')}</span>
      </p>
      <div class="relative">
        <input
          class="input"
          placeholder="Type a name"
          aria-label="Who is this?"
          maxlength={MAX_NAME}
          autocomplete="off"
          role="combobox"
          aria-expanded={options.length > 0}
          aria-controls="face-group-options-{group.id}"
          aria-autocomplete="list"
          bind:value={name}
          onfocus={() => (focused = true)}
          onblur={() => (focused = false)}
          oninput={() => {
            active = -1
            closed = false
          }}
          onkeydown={onKey}
        />
        {#if options.length}
          <ul
            id="face-group-options-{group.id}"
            role="listbox"
            class="absolute top-full right-0 left-0 z-20 mt-1 max-h-48 overflow-y-auto rounded-[6px] border border-line bg-surface-2 p-1 shadow-[var(--shadow-lg)]"
            onmousedown={(e) => e.preventDefault()}
          >
            {#each options as option, i (option)}
              <!-- svelte-ignore a11y_click_events_have_key_events -->
              <li
                role="option"
                aria-selected={i === active}
                class="flex h-7 cursor-pointer items-center gap-2 rounded-[4px] px-2 text-[13px] {i === active ? 'bg-brand-soft text-brand' : 'text-ink-dim hover:bg-surface hover:text-ink'}"
                onmouseenter={() => (active = i)}
                onclick={() => {
                  name = option
                  active = -1
                }}
              >
                <Icon name="user" size={13} class="shrink-0" />
                <span class="min-w-0 flex-1 truncate">{option}</span>
                <span class="text-[11px] text-ink-faint tabular-nums">{store.counts.people.find((p) => p.value === option)?.count ?? ''}</span>
              </li>
            {/each}
          </ul>
        {/if}
      </div>
      {#if guess}
        <div>
          <button
            type="button"
            class="inline-flex h-6 max-w-full items-center gap-1 rounded-full border border-dashed border-brand/60 bg-brand-soft/40 px-2 text-xs text-brand hover:text-ink"
            title="These faces look like faces already named {guess}. Click to use the name."
            onclick={() => (name = guess)}
          >
            <Icon name="scanFace" size={12} />
            <span class="min-w-0 truncate">{guess}</span>
            <span class="opacity-70">?</span>
          </button>
        </div>
      {/if}
      {#if same}
        <p class="text-[11px] text-ink-faint">{same.value} is on {plural(same.count, 'photo')} already; these are put with them.</p>
      {/if}
      <div class="flex items-center gap-2">
        <button type="button" class="btn" disabled={!clean || kept.length === 0 || store.busy} onclick={() => apply()}>
          <Icon name="check" size={14} />Name {plural(kept.length, 'photo')}
        </button>
        <button
          type="button"
          class="btn-sm"
          title="These are not people (a statue, a pattern): leave them out of the groups"
          disabled={kept.length === 0 || store.busy}
          onclick={() => store.setFacesAside(kept, true)}
        >
          Not a person
        </button>
      </div>
    {/if}
  </div>
</section>
