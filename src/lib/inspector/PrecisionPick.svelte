<script lang="ts">
  import { PRECISIONS, type Precision } from '../dates'

  let { value, onpick }: { value: Precision; onpick: (p: Precision) => void } = $props()
</script>

<div class="seg w-full" role="group" aria-label="How exact the date is">
  {#each PRECISIONS as p (p.key)}
    <!-- Not taking focus keeps a year being typed in place, to be saved along with the choice. -->
    <button
      type="button"
      class="flex-1 justify-center"
      aria-pressed={value === p.key}
      title={p.hint}
      onmousedown={(e) => e.preventDefault()}
      onclick={() => onpick(p.key)}
    >
      {p.label}
    </button>
  {/each}
</div>
