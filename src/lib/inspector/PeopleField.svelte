<script lang="ts">
  import { store } from '../store.svelte'
  import { MAX_NAME, MAX_PEOPLE, nameKey, splitNames, suggest, withNames } from '../people'
  import type { Suggestion } from '../types'
  import Icon from '../ui/Icon.svelte'

  let {
    names,
    onchange,
    onrename,
    onadvance,
    suggestions = [],
    onaccept,
    ondismiss,
    input = $bindable(),
    placeholder = 'Add a name',
    label = 'People',
  }: {
    names: string[]
    onchange: (names: string[]) => void
    onrename?: (from: string, to: string) => void
    onadvance?: () => void
    /// Names the faces of the photo suggest; never applied until accepted.
    suggestions?: Suggestion[]
    onaccept?: (s: Suggestion) => void
    ondismiss?: (s: Suggestion) => void
    input?: HTMLInputElement | HTMLTextAreaElement
    placeholder?: string
    label?: string
  } = $props()

  let text = $state('')
  let focused = $state(false)
  // Names are offered once something is typed, or when asked for with the arrow keys.
  let wanted = $state(false)
  let active = $state(-1)
  let renaming = $state<string | null>(null)
  let renamed = $state('')

  const options = $derived(focused && wanted ? suggest(text, store.counts.people, names) : [])
  const full = $derived(names.length >= MAX_PEOPLE)

  function add(typed: string[]) {
    const next = withNames(names, typed)
    if (next.length !== names.length) onchange(next)
    text = ''
    active = -1
    wanted = false
  }

  function remove(name: string) {
    onchange(names.filter((n) => n !== name))
    input?.focus()
  }

  function onKey(e: KeyboardEvent) {
    if (e.isComposing) return
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      if (!options.length) {
        e.preventDefault()
        wanted = true
        return
      }
      e.preventDefault()
      if (e.key === 'ArrowDown') active = (active + 1) % options.length
      else active = active <= 0 ? options.length - 1 : active - 1
    } else if (e.key === 'Enter') {
      e.preventDefault()
      if (active >= 0 && options[active]) add([options[active]])
      else if (splitNames(text).length) add(splitNames(text))
      else onadvance?.()
    } else if (e.key === ',' || e.key === ';') {
      e.preventDefault()
      add(splitNames(text))
    } else if (e.key === 'Tab') {
      if (splitNames(text).length) add(splitNames(text))
      else if (!e.shiftKey && suggestions.length) {
        // Tab takes the suggestion; once none is left it moves on as usual.
        e.preventDefault()
        onaccept?.(suggestions[0])
      }
    } else if (e.key === 'Backspace' && text === '' && names.length) {
      e.preventDefault()
      onchange(names.slice(0, -1))
    } else if (e.key === 'Escape') {
      e.preventDefault()
      if (options.length) {
        wanted = false
        active = -1
      } else if (text === '' && suggestions.length) {
        for (const s of suggestions) ondismiss?.(s)
      } else {
        text = ''
        input?.blur()
      }
    }
  }

  // Pasted lists arrive whole.
  function onInput() {
    wanted = text.trim() !== ''
    active = -1
    if (/[,;\n\r]/.test(text)) add(splitNames(text))
  }

  function onBlur() {
    focused = false
    if (splitNames(text).length) add(splitNames(text))
    else text = ''
  }

  function startRename(name: string) {
    if (!onrename) return
    renaming = name
    renamed = name
  }

  function finishRename(name: string) {
    const to = renamed
    renaming = null
    if (to.trim() && to.trim() !== name) onrename?.(name, to)
  }
</script>

<div class="flex flex-col gap-1">
  <span class="eyebrow">{label}</span>
  <div class="relative">
    <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
    <div
      class="flex min-h-7 w-full flex-wrap items-center gap-1 rounded-[5px] border border-line bg-base p-[3px] transition-colors hover:border-[var(--border-strong)] focus-within:!border-focus"
      onclick={() => input?.focus()}
    >
      {#each names as name (nameKey(name))}
        {#if renaming === name}
          <!-- svelte-ignore a11y_autofocus -->
          <input
            class="input h-6 w-36 !px-2 text-xs"
            bind:value={renamed}
            maxlength={MAX_NAME}
            aria-label="New spelling of {name}"
            autofocus
            onclick={(e) => e.stopPropagation()}
            onblur={() => (renaming = null)}
            onkeydown={(e) => {
              e.stopPropagation()
              if (e.isComposing) return
              if (e.key === 'Enter') {
                e.preventDefault()
                finishRename(name)
              } else if (e.key === 'Escape') {
                e.preventDefault()
                renaming = null
              }
            }}
          />
        {:else}
          <span class="inline-flex h-6 max-w-full items-center gap-0.5 rounded-full border border-line bg-surface-2 pr-0.5 pl-2.5 text-xs text-ink">
            <button
              type="button"
              class="min-w-0 truncate text-left {onrename ? 'hover:text-brand' : 'cursor-default'}"
              title={onrename ? 'Rename everywhere' : undefined}
              onclick={(e) => {
                e.stopPropagation()
                startRename(name)
              }}>{name}</button
            >
            <button
              type="button"
              class="grid h-[18px] w-[18px] shrink-0 place-items-center rounded-full text-ink-faint hover:bg-surface hover:text-danger"
              aria-label="Remove {name}"
              onclick={(e) => {
                e.stopPropagation()
                remove(name)
              }}
            >
              <Icon name="x" size={10} stroke={2.2} />
            </button>
          </span>
        {/if}
      {/each}
      {#each suggestions as s (s.face_id)}
        <span
          class="inline-flex h-6 max-w-full items-center rounded-full border border-dashed border-brand/60 bg-brand-soft/40 pr-0.5 pl-2 text-xs text-brand"
          title="A face on this photo looks like {s.name}. Click or press Tab to add the name; Esc dismisses."
        >
          <button
            type="button"
            class="inline-flex min-w-0 items-center gap-1 hover:text-ink"
            onclick={(e) => {
              e.stopPropagation()
              onaccept?.(s)
            }}
          >
            <Icon name="scanFace" size={12} />
            <span class="min-w-0 truncate">{s.name}</span>
            <span class="opacity-70">?</span>
          </button>
          <button
            type="button"
            class="ml-0.5 grid h-[18px] w-[18px] shrink-0 place-items-center rounded-full text-brand/70 hover:bg-surface hover:text-danger"
            aria-label="Dismiss the suggestion {s.name}"
            onclick={(e) => {
              e.stopPropagation()
              ondismiss?.(s)
            }}
          >
            <Icon name="x" size={10} stroke={2.2} />
          </button>
        </span>
      {/each}
      <input
        bind:this={input}
        bind:value={text}
        class="h-6 min-w-[7rem] flex-1 bg-transparent px-1.5 text-[13px] text-ink outline-none placeholder:text-ink-faint disabled:opacity-40"
        placeholder={names.length ? '' : placeholder}
        maxlength={MAX_NAME}
        disabled={full}
        autocomplete="off"
        role="combobox"
        aria-label={label}
        aria-expanded={options.length > 0}
        aria-controls="people-options"
        aria-autocomplete="list"
        aria-activedescendant={active >= 0 ? `people-option-${active}` : undefined}
        onfocus={() => (focused = true)}
        onblur={onBlur}
        oninput={onInput}
        onkeydown={onKey}
      />
    </div>
    {#if options.length}
      <ul
        id="people-options"
        role="listbox"
        class="absolute top-full right-0 left-0 z-20 mt-1 max-h-48 overflow-y-auto rounded-[6px] border border-line bg-surface-2 p-1 shadow-[var(--shadow-lg)]"
        onmousedown={(e) => e.preventDefault()}
      >
        {#each options as option, i (option)}
          <!-- svelte-ignore a11y_click_events_have_key_events -->
          <li
            id="people-option-{i}"
            role="option"
            aria-selected={i === active}
            class="flex h-7 cursor-pointer items-center gap-2 rounded-[4px] px-2 text-[13px] {i === active ? 'bg-brand-soft text-brand' : 'text-ink-dim hover:bg-surface hover:text-ink'}"
            onmouseenter={() => (active = i)}
            onclick={() => add([option])}
          >
            <Icon name="user" size={13} class="shrink-0" />
            <span class="min-w-0 flex-1 truncate">{option}</span>
            <span class="text-[11px] text-ink-faint tabular-nums"
              >{store.counts.people.find((p) => p.value === option)?.count ?? ''}</span
            >
          </li>
        {/each}
      </ul>
    {/if}
  </div>
  {#if suggestions.length}
    <p class="text-[11px] text-ink-faint">A face looks like {suggestions.length === 1 ? 'this person' : 'these people'}. Tab adds {suggestions.length === 1 ? 'it' : 'the first'}, Esc dismisses.</p>
  {/if}
  {#if full}
    <p class="text-[11px] text-ink-faint">A photo can have at most {MAX_PEOPLE} people.</p>
  {/if}
</div>
