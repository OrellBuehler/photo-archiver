<script lang="ts">
  import { store } from '../store.svelte'
  import { MAX_NAME, cleanName, suggest } from '../people'
  import Icon from './Icon.svelte'

  let {
    value = $bindable(''),
    onsubmit,
    onescape,
    placeholder = 'Type a name',
    label = 'Name',
    id,
    autofocus = false,
  }: {
    value?: string
    /// Enter, with nothing chosen from the list.
    onsubmit?: () => void
    /// Esc, with nothing left to close or clear.
    onescape?: () => void
    placeholder?: string
    label?: string
    /// Tells this input's list from another's on the same screen.
    id: string
    autofocus?: boolean
  } = $props()

  let focused = $state(false)
  let active = $state(-1)
  let closed = $state(false)
  let input = $state<HTMLInputElement>()

  const options = $derived(focused && !closed && cleanName(value) ? suggest(value, store.counts.people, []) : [])

  $effect(() => {
    if (autofocus) input?.focus()
  })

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
        value = options[active]
        active = -1
      } else onsubmit?.()
    } else if (e.key === 'Escape') {
      e.preventDefault()
      if (options.length) closed = true
      else if (value) value = ''
      else if (onescape) onescape()
      else input?.blur()
      active = -1
    }
  }
</script>

<div class="relative">
  <input
    bind:this={input}
    class="input"
    {placeholder}
    aria-label={label}
    maxlength={MAX_NAME}
    autocomplete="off"
    role="combobox"
    aria-expanded={options.length > 0}
    aria-controls="{id}-options"
    aria-autocomplete="list"
    bind:value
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
      id="{id}-options"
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
            value = option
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
