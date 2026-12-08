<script lang="ts">
  import { store } from '../store.svelte'
  import { plural } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Spinner from '../ui/Spinner.svelte'
  import FaceGroup from './FaceGroup.svelte'

  const PAGE = 20

  let aside = $state(false)
  let limit = $state(PAGE)

  const overview = $derived(store.faces)
  const groups = $derived(aside ? store.ignoredFaces : store.faceGroups)
  const faces = $derived(groups?.reduce((n, g) => n + g.faces.length, 0) ?? 0)
  const searched = $derived(!!overview && overview.scanned + overview.stale > 0)
  // Photos never looked at, or edited since.
  const todo = $derived(overview ? overview.photos - overview.scanned : 0)
  const firstSingle = $derived(groups ? groups.findIndex((g) => g.faces.length === 1) : -1)
  const small = $derived(overview ? overview.faces - overview.usable : 0)

  function show(next: boolean) {
    aside = next
    limit = PAGE
    if (next && !store.ignoredFaces) store.loadFaceGroups(true)
    else if (!next && !store.faceGroups) store.loadFaceGroups()
  }
</script>

<div class="flex h-full min-w-0 flex-col">
  <div class="flex h-11 shrink-0 items-center gap-3 border-b border-line pr-2 pl-4">
    <h1 class="text-[13px] font-semibold text-ink">{aside ? 'Not a person' : 'Unnamed faces'}</h1>
    {#if searched && groups && groups.length > 0 && !store.groupingFaces}
      <span class="text-xs whitespace-nowrap text-ink-faint tabular-nums">{plural(groups.length, 'group')} · {plural(faces, 'face')}</span>
    {/if}
    <div class="ml-auto flex items-center gap-2">
      {#if aside}
        <button class="btn-sm" onclick={() => show(false)}><Icon name="arrowLeft" size={13} />Back to the groups</button>
      {:else if searched && overview && overview.ignored > 0}
        <button class="btn-sm" onclick={() => show(true)}>Not a person · {overview.ignored}</button>
      {/if}
      {#if searched && !aside}
        <button class="icon-btn" title="Group the faces again" aria-label="Group the faces again" disabled={store.groupingFaces} onclick={() => store.loadFaceGroups()}>
          <Icon name="refresh" size={14} />
        </button>
      {/if}
    </div>
  </div>

  {#if searched && todo > 0 && !aside}
    <div class="flex shrink-0 items-center gap-3 border-b border-line bg-surface px-4 py-2 text-xs text-ink-dim">
      <Icon name="info" size={14} class="shrink-0 text-ink-faint" />
      <span class="min-w-0 flex-1"
        >{plural(todo, 'photo')} {todo === 1 ? 'was' : 'were'} not looked at for faces yet, or edited since.</span
      >
      <button class="btn-sm" disabled={store.busy} onclick={() => store.findFaces()}><Icon name="scanFace" size={13} />Find faces</button>
    </div>
  {/if}

  <div data-thumb-root class="min-h-0 flex-1 overflow-y-auto p-4">
    {#if !overview}
      <div class="grid h-full place-items-center"><Spinner size={20} /></div>
    {:else if !searched}
      <div class="flex h-full flex-col items-center justify-center gap-2 text-center">
        <div class="mb-1 grid h-14 w-14 place-items-center rounded-[12px] bg-brand-soft text-brand">
          <Icon name="scanFace" size={26} stroke={1.5} />
        </div>
        <p class="font-serif text-xl text-ink">Name the people in your photos</p>
        <p class="max-w-md text-ink-dim">
          Finds the faces on your filed photos and puts the ones that look alike together, so that each person is named once for all of
          their photos. Everything is done on this computer; no photo leaves it.
        </p>
        <button class="btn mt-3" disabled={store.busy || overview.photos === 0} onclick={() => store.findFaces()}>
          <Icon name="scanFace" size={15} />Find faces
        </button>
        {#if overview.photos === 0}
          <p class="text-xs text-ink-faint">Only photos that are filed in the archive are looked at.</p>
        {/if}
      </div>
    {:else if groups == null || store.groupingFaces}
      <div class="flex h-full flex-col items-center justify-center gap-3 text-ink-dim">
        <Spinner size={20} />
        <p>Grouping the faces…</p>
      </div>
    {:else if groups.length === 0}
      <div class="flex h-full flex-col items-center justify-center gap-2 text-center">
        <Icon name="checkCircle" size={28} stroke={1.5} class="text-success" />
        <p class="font-serif text-xl text-ink">{aside ? 'Nothing is set aside' : 'No faces left to name'}</p>
        <p class="max-w-md text-ink-dim">
          {#if aside}
            Faces that are not people, set aside with “Not a person”, wait here to be brought back.
          {:else if overview.named > 0}
            {plural(overview.named, 'face')} {overview.named === 1 ? 'has' : 'have'} a name. Every other face is set aside, too small to go by, or on a photo
            that was edited since.
          {:else}
            No face was big and clear enough to go by{small > 0 ? ` (${plural(small, 'face')} found)` : ''}.
          {/if}
        </p>
      </div>
    {:else}
      <div class="flex flex-col gap-3">
        {#each groups.slice(0, limit) as g, i (g.id)}
          {#if !aside && i === firstSingle}
            <h2 class="eyebrow mt-3 px-1">Faces that look like nobody else</h2>
          {/if}
          <FaceGroup group={g} {aside} />
        {/each}
        {#if groups.length > limit}
          <div class="flex justify-center py-2">
            <button class="btn-sm" onclick={() => (limit += PAGE)}>Show {Math.min(PAGE, groups.length - limit)} more of {groups.length - limit}</button>
          </div>
        {/if}
        {#if !aside && small > 0}
          <p class="px-1 pt-2 text-[11px] text-ink-faint">{plural(small, 'face')} {small === 1 ? 'is' : 'are'} too small or unclear to go by.</p>
        {/if}
      </div>
    {/if}
  </div>
</div>
