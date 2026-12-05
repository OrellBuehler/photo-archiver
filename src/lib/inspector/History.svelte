<script lang="ts">
  import { imageTimeline } from '../api'
  import { store } from '../store.svelte'
  import { stepLabel, type Image, type ImageTimeline } from '../types'
  import Icon from '../ui/Icon.svelte'

  let { image }: { image: Image } = $props()

  let timeline = $state<ImageTimeline>({ pos: 0, steps: [] })

  $effect(() => {
    void store.thumbVersion
    void image.updated_at
    imageTimeline(image.id).then((t) => (timeline = t)).catch(() => (timeline = { pos: 0, steps: [] }))
  })

  const locked = $derived(store.busy)
  const rows = $derived([
    ...[...timeline.steps].reverse().map((s) => ({ seq: s.seq, label: stepLabel(s.label), when: s.created_at.replace('T', ' ').slice(0, 16) })),
    { seq: 0, label: 'Filed — before any step', when: '' },
  ])
</script>

<div class="mb-2 flex items-center">
  <h3 class="eyebrow">History</h3>
  <div class="ml-auto flex">
    <button class="icon-btn h-6 w-6" title="Undo last step (Ctrl+Z)" aria-label="Undo" disabled={locked || timeline.pos <= 0} onclick={() => store.undoRedo(image.id, false)}>
      <Icon name="undo" size={14} />
    </button>
    <button class="icon-btn h-6 w-6" title="Redo (Ctrl+Shift+Z)" aria-label="Redo" disabled={locked || timeline.pos >= timeline.steps.length} onclick={() => store.undoRedo(image.id, true)}>
      <Icon name="redo" size={14} />
    </button>
  </div>
</div>
<ol class="flex flex-col overflow-hidden rounded-[8px] border border-line bg-base">
  {#if image.enhanced_path}
    <li class="border-b border-line/70 px-2.5 py-1.5 text-xs text-success">Upscaled 4×</li>
  {/if}
  {#each rows as r (r.seq)}
    {@const current = r.seq === timeline.pos}
    {@const undone = r.seq > timeline.pos}
    <li class="border-b border-line/70 last:border-b-0">
      <button
        type="button"
        class="flex w-full items-center gap-2 px-2.5 py-1.5 text-left text-xs transition-colors {current
          ? 'bg-brand-soft text-brand'
          : undone
            ? 'text-ink-faint hover:bg-surface-2'
            : 'text-ink-dim hover:bg-surface-2'}"
        aria-current={current}
        disabled={locked || current}
        title={current ? 'What the photo looks like now' : undone ? 'Undone — click to bring it back' : 'Click to go back to this state'}
        onclick={() => store.goToStep(image.id, r.seq)}
      >
        <span class="min-w-0 flex-1 truncate" class:line-through={undone}>{r.label}</span>
        {#if current}<span class="text-[10px] tracking-wide uppercase">Now</span>{:else if r.when}<span class="text-[10px] text-ink-faint tabular-nums">{r.when.slice(11)}</span>{/if}
      </button>
    </li>
  {/each}
</ol>
{#if timeline.steps.length}
  <p class="mt-1.5 text-[11px] leading-snug text-ink-faint">Click a state to go back to it. Nothing is lost — later steps can be brought back.</p>
{/if}
