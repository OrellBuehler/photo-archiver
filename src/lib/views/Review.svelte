<script lang="ts">
  import { store, unchecked } from '../store.svelte'
  import { REVIEW, plural, type Review } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Progress from '../ui/Progress.svelte'

  /// `ready` says the photo is on the screen: what is still loading cannot be judged.
  let { ready }: { ready: boolean } = $props()

  const image = $derived(store.focused)
  const total = $derived(store.images.length)
  const left = $derived(store.images.filter(unchecked).length)
  const good = $derived(store.images.filter((i) => i.review === 'good').length)
  const redo = $derived(store.images.filter((i) => i.review === 'redo').length)
  const filed = $derived(image?.organized_path != null)
</script>

{#snippet choice(review: Review, key: string)}
  {@const on = image?.review === review}
  <button
    type="button"
    class="inline-flex h-9 items-center gap-2 rounded-[6px] border px-4 text-[13px] font-medium whitespace-nowrap transition-colors disabled:pointer-events-none disabled:opacity-40 {on
      ? ''
      : 'border-line bg-surface-2 text-ink hover:border-[var(--border-strong)]'}"
    style={on ? `color: ${REVIEW[review].color}; border-color: ${REVIEW[review].color}; background: var(--color-${review === 'good' ? 'success' : 'warning'}-soft);` : ''}
    aria-pressed={on}
    title="{REVIEW[review].hint} ({key})"
    disabled={!ready || !filed}
    onclick={() => store.mark(review)}
  >
    <span style="color: {REVIEW[review].color};"><Icon name={REVIEW[review].icon} size={15} stroke={2} /></span>
    {REVIEW[review].label}<span class="kbd">{key}</span>
  </button>
{/snippet}

<div class="relative flex h-14 shrink-0 items-center gap-4 bg-surface px-4">
  <div class="absolute inset-x-0 top-0"><Progress value={total ? ((total - left) / total) * 100 : 0} height={2} /></div>
  <div class="min-w-0 flex-1 text-xs leading-snug tabular-nums">
    <p class="truncate font-medium text-ink">{left ? `${left} of ${total} left to check` : `${plural(total, 'photo')} checked`}</p>
    {#if good || redo}<p class="truncate text-ink-dim">{good} good · {redo} to redo</p>{/if}
  </div>
  <div class="flex shrink-0 items-center gap-2">
    {#if filed}
      {@render choice('redo', 'W')}
      {@render choice('good', 'G')}
    {:else}
      <span class="text-xs text-ink-dim">This is an untouched scan again. Restore it to check it.</span>
    {/if}
  </div>
  <div class="flex flex-1 justify-end">
    {#if left === 0}
      <button class="btn" title="Back to where you started the review; the undo copies of good photos are deleted (Enter)" onclick={() => (store.view = 'grid')}>
        <Icon name="check" size={14} />Finish
      </button>
    {/if}
  </div>
</div>
