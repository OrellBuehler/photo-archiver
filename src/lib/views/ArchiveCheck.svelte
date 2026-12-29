<script lang="ts">
  import { store } from '../store.svelte'
  import { plural } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Progress from '../ui/Progress.svelte'
  import Spinner from '../ui/Spinner.svelte'
  import Thumb from '../ui/Thumb.svelte'

  interface Row {
    id: number
    name: string
    path: string
    note: string | null
    bad?: boolean
  }

  const PAGE = 30
  const PARTS = { photo: null, upscale: '4× upscale', back: 'Back of the print' }

  let shown = $state<Record<string, number>>({})

  const report = $derived(store.archiveCheck)
  const task = $derived(store.activeTask)
  const done = $derived(task ? task.completed + task.failed : 0)

  const missing = $derived<Row[]>(
    (report?.problems ?? []).filter((p) => p.damage == null).map((p) => ({ id: p.id, name: p.name, path: p.path, note: PARTS[p.part] })),
  )
  const damaged = $derived<Row[]>(
    (report?.problems ?? [])
      .filter((p) => p.damage != null)
      .map((p) => ({ id: p.id, name: p.name, path: p.path, note: [PARTS[p.part], p.damage].filter(Boolean).join(' · '), bad: true })),
  )
  const unfiled = $derived<Row[]>(
    (report?.unfiled ?? []).map((u) => ({
      id: u.id,
      name: u.name,
      path: u.path,
      note: u.scan_missing ? 'The scan is not in the scans folder any more' : u.error,
      bad: u.scan_missing || !!u.error,
    })),
  )
  const stopped = $derived(!!report && report.checked < report.filed)
</script>

{#snippet section(key: string, title: string, hint: string, rows: Row[])}
  {#if rows.length > 0}
    {@const limit = shown[key] ?? PAGE}
    <section class="rounded-[8px] border border-line bg-surface">
      <div class="border-b border-line px-4 py-3">
        <h2 class="text-[13px] font-medium text-ink">{title} <span class="font-normal text-ink-faint tabular-nums">· {rows.length}</span></h2>
        <p class="mt-0.5 text-xs text-ink-dim">{hint}</p>
      </div>
      <ul class="divide-y divide-line/60">
        {#each rows.slice(0, limit) as r (r.path)}
          <li>
            <button
              type="button"
              class="flex w-full items-center gap-3 px-4 py-2 text-left transition-colors hover:bg-surface-2"
              title="Open {r.name}"
              onclick={() => store.openPhoto(r.id)}
            >
              <span class="block h-10 w-10 shrink-0 overflow-hidden rounded-[4px] bg-base"><Thumb id={r.id} /></span>
              <span class="min-w-0 flex-1">
                <span class="block truncate text-[13px] text-ink">{r.name}</span>
                <span class="block truncate font-mono text-[11px] text-ink-faint" title={r.path}>{r.path}</span>
              </span>
              {#if r.note}
                <span class="max-w-[45%] shrink-0 truncate text-xs {r.bad ? 'text-danger' : 'text-ink-dim'}" title={r.note}>{r.note}</span>
              {/if}
              <Icon name="chevronRight" size={14} class="text-ink-faint" />
            </button>
          </li>
        {/each}
      </ul>
      {#if rows.length > limit}
        <div class="flex justify-center border-t border-line py-2">
          <button class="btn-sm" onclick={() => (shown[key] = limit + PAGE * 4)}>Show {Math.min(PAGE * 4, rows.length - limit)} more of {rows.length - limit}</button>
        </div>
      {/if}
    </section>
  {/if}
{/snippet}

<div class="flex h-full min-w-0 flex-col">
  <div class="flex h-11 shrink-0 items-center gap-3 border-b border-line pr-2 pl-4">
    <h1 class="text-[13px] font-semibold text-ink">Check the archive</h1>
    {#if report && !store.checking}
      <span class="text-xs whitespace-nowrap text-ink-faint tabular-nums">
        {stopped ? `${report.checked} of ${plural(report.filed, 'filed photo')} read` : `${plural(report.filed, 'filed photo')} read`}
      </span>
      <button class="btn-sm ml-auto" onclick={() => store.checkArchive()} disabled={store.busy}><Icon name="refresh" size={13} />Check again</button>
    {/if}
  </div>

  <div data-thumb-root class="min-h-0 flex-1 overflow-y-auto p-4">
    {#if store.checking}
      <div class="flex h-full flex-col items-center justify-center gap-3 text-ink-dim">
        <Spinner size={20} />
        {#if task}
          <p class="tabular-nums">Reading the files of the archive · {done} of {task.total}</p>
          <span class="w-56"><Progress value={(done / Math.max(1, task.total)) * 100} height={3} /></span>
          <button class="btn-danger" onclick={() => store.cancelActive()}><Icon name="stop" size={11} />Stop</button>
        {:else}
          <p>Looking for new scans…</p>
        {/if}
      </div>
    {:else if !report}
      <div class="flex h-full flex-col items-center justify-center gap-2 text-center">
        <div class="mb-1 grid h-14 w-14 place-items-center rounded-[12px] bg-brand-soft text-brand">
          <Icon name="listChecks" size={26} stroke={1.5} />
        </div>
        <p class="font-serif text-xl text-ink">Is every photo safe in the archive?</p>
        <p class="max-w-md text-ink-dim">
          Lists the scans that were never filed, and reads every file of the archive to find the ones that are missing or damaged. It only
          looks: nothing is changed.
        </p>
        <button class="btn mt-3" onclick={() => store.checkArchive()} disabled={store.busy}><Icon name="listChecks" size={15} />Check the archive</button>
      </div>
    {:else}
      <div class="flex flex-col gap-3">
        {#if stopped}
          <p class="flex items-center gap-2 text-xs text-ink-dim">
            <Icon name="info" size={14} class="shrink-0 text-ink-faint" />Stopped early: damage was looked for on {report.checked} of {plural(report.filed, 'filed photo')}.
          </p>
        {/if}
        {#if !report.scans_found}
          <p class="flex items-center gap-2 text-xs text-ink-dim">
            <Icon name="info" size={14} class="shrink-0 text-ink-faint" />The scans folder is not there, so new scans were not looked for.
          </p>
        {/if}
        {#if missing.length + damaged.length === 0 && report.filed > 0}
          <p class="flex items-center gap-2 text-[13px] text-ink">
            <Icon name="checkCircle" size={16} class="shrink-0 text-success" />{stopped ? 'No file is missing, and none that was read is damaged.' : 'No file of the archive is missing or damaged.'}
          </p>
        {/if}
        {#if unfiled.length === 0 && report.scans_found}
          <p class="flex items-center gap-2 text-[13px] text-ink">
            <Icon name="checkCircle" size={16} class="shrink-0 text-success" />Every scan is filed.
          </p>
        {/if}
        {@render section(
          'missing',
          'Missing from the archive',
          'These were filed, but their files are gone. Put them back from a backup, or start the photo over from its scan.',
          missing,
        )}
        {@render section(
          'damaged',
          'Damaged',
          'These files cannot be read in full. Go back a step in the photo’s history, or start it over from its scan.',
          damaged,
        )}
        {@render section('unfiled', 'Never filed', 'These scans have no copy in the archive yet.', unfiled)}
      </div>
    {/if}
  </div>
</div>
