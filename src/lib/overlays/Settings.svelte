<script lang="ts">
  import { agentAccess, listModels, logDir, modelsDir, openLogDir, setAgentAccess } from '../api'
  import { store } from '../store.svelte'
  import {
    ARCHIVE_FORMATS,
    plural,
    type AgentAccess,
    type ArchiveFormat,
    type ModelDownload,
    type ModelStatus,
  } from '../types'
  import Icon from '../ui/Icon.svelte'
  import Spinner from '../ui/Spinner.svelte'
  import Progress from '../ui/Progress.svelte'
  import Modal from './Modal.svelte'
  import { RELEASES_URL, updater } from '../updater.svelte'

  let thumbSize = $state(store.settings?.thumbnail_size ?? 400)
  let models = $state<ModelStatus[]>([])
  let dir = $state('')
  let logs = $state('')
  let agent = $state<AgentAccess | null>(null)
  let switching = $state(false)

  load()
  store.refreshConvertible()
  store.refreshFaces()

  async function load() {
    try {
      ;[models, dir, logs, agent] = await Promise.all([listModels(), modelsDir(), logDir(), agentAccess()])
    } catch (e) {
      store.fail(e)
    }
  }

  const missing = $derived(models.filter((m) => !m.downloaded))
  const format = $derived(ARCHIVE_FORMATS.find((f) => f.key === store.settings?.archive_format) ?? ARCHIVE_FORMATS[0])
  const thumbDirty = $derived(Number(thumbSize) !== store.settings?.thumbnail_size)

  async function saveThumb() {
    try {
      await store.setThumbnailSize(Number(thumbSize))
      store.toast('Thumbnail size saved — thumbnails will regenerate', 'success')
    } catch (e) {
      store.fail(e)
    }
  }

  async function download() {
    if (store.downloadingModels || missing.length === 0) return
    await store.downloadModelFiles(null)
    await load()
  }

  async function switchAgent() {
    if (!agent || switching) return
    switching = true
    try {
      agent = await setAgentAccess(!agent.enabled)
    } catch (e) {
      store.fail(e)
    } finally {
      switching = false
    }
  }

  async function copyAddress() {
    try {
      await navigator.clipboard.writeText(agent?.address ?? '')
      store.toast('Address copied', 'success')
    } catch (e) {
      store.fail(e)
    }
  }

  function size(m: ModelStatus) {
    if (m.downloaded && m.size_bytes != null) return `${Math.round(m.size_bytes / 1e6)} MB`
    return `~${m.approx_mb} MB`
  }

  function pct(p: ModelDownload) {
    return p.total ? Math.min(100, Math.round((p.downloaded / p.total) * 100)) : null
  }
</script>

{#snippet row(label: string, hint: string, control: import('svelte').Snippet)}
  <div class="grid grid-cols-[180px_1fr] items-start gap-4 py-3">
    <div>
      <div class="text-[13px] text-ink">{label}</div>
      <div class="mt-0.5 text-[11px] leading-snug text-ink-faint">{hint}</div>
    </div>
    <div class="min-w-0">{@render control()}</div>
  </div>
{/snippet}

{#snippet sourceCtl()}
  <div class="flex items-center gap-2">
    <code class="input flex min-w-0 flex-1 items-center truncate font-mono text-xs text-ink-dim" title={store.settings?.source_dir ?? ''}>
      {store.settings?.source_dir ?? 'Not set'}
    </code>
    <button class="btn-sm" onclick={() => store.pickFolder()}>Change…</button>
  </div>
{/snippet}

{#snippet outputCtl()}
  <div class="flex items-center gap-2">
    <code class="input flex min-w-0 flex-1 items-center truncate font-mono text-xs text-ink-dim" title={store.settings?.output_dir ?? ''}>
      {store.settings?.output_dir ?? 'Default (app data folder)'}
    </code>
    <button class="btn-sm" onclick={() => store.openOutput()}>Open</button>
    <button class="btn-sm" onclick={() => store.pickOutput()}>Change…</button>
  </div>
{/snippet}

{#snippet formatCtl()}
  <select
    class="input w-32"
    value={format.key}
    disabled={store.busy}
    title={store.busy ? 'Wait for the running restore to finish' : undefined}
    onchange={(e) => store.setArchiveFormat(e.currentTarget.value as ArchiveFormat)}
  >
    {#each ARCHIVE_FORMATS as f (f.key)}<option value={f.key}>{f.label}</option>{/each}
  </select>
  <p class="mt-1.5 text-[11px] leading-snug text-ink-dim">{format.hint}</p>
  {#if store.convertible.length > 0}
    <div class="mt-2 flex items-center gap-3 rounded-[8px] border border-line bg-base px-3 py-2">
      <p class="min-w-0 flex-1 text-[11px] leading-snug text-ink-dim">
        {plural(store.convertible.length, 'filed photo')}
        {store.convertible.length === 1 ? 'is' : 'are'} in another format.
      </p>
      <button class="btn-sm shrink-0" disabled={store.busy} onclick={() => store.convertArchive()}>
        Convert to {format.label}…
      </button>
    </div>
  {/if}
{/snippet}

{#snippet thumbCtl()}
  <div class="flex items-center gap-2">
    <input type="number" min="100" max="1000" step="50" bind:value={thumbSize} class="input w-24 tabular-nums" />
    <span class="text-xs text-ink-faint">px</span>
    {#if thumbDirty}<button class="btn-sm" onclick={saveThumb}>Save</button>{/if}
  </div>
{/snippet}

<Modal title="Settings" width={640} onclose={() => (store.settingsOpen = false)}>
  <div class="px-5 py-2">
    <h3 class="eyebrow mt-3">Folders</h3>
    <div class="divide-y divide-line">
      {@render row('Scans', 'Where your scanned photos live. Never modified.', sourceCtl)}
      {@render row('Archive', 'Filed and restored copies are written here, by folder and year.', outputCtl)}
    </div>

    <h3 class="eyebrow mt-5">Archive copies</h3>
    <div class="divide-y divide-line">
      {@render row(
        'File type',
        'Used for photos filed from now on. Photos already filed keep theirs until you convert them. The 4× upscale is always a JPEG.',
        formatCtl,
      )}
    </div>

    <h3 class="eyebrow mt-5">Library</h3>
    <div class="divide-y divide-line">
      {@render row('Thumbnail quality', 'Larger looks sharper in big grids but takes more disk.', thumbCtl)}
    </div>

    <div class="mt-5 flex items-center justify-between">
      <h3 class="eyebrow">AI models</h3>
      <button class="btn-sm" onclick={download} disabled={store.downloadingModels || missing.length === 0}>
        {#if store.downloadingModels}
          <Spinner size={11} />Downloading…
        {:else if missing.length === 0}
          <Icon name="check" size={13} />All downloaded
        {:else}
          <Icon name="download" size={13} />Download {missing.length} missing
        {/if}
      </button>
    </div>
    <div class="mt-2 divide-y divide-line overflow-hidden rounded-[8px] border border-line bg-base">
      {#each models as m (m.key)}
        {@const p = store.modelProgress[m.key]}
        <div class="px-3 py-2.5">
          <div class="flex items-center justify-between gap-2 text-xs">
            <span class="text-ink">{m.label}</span>
            {#if p?.error}
              <span class="flex items-center gap-1 text-danger" title={p.error}><Icon name="alertTriangle" size={12} />Failed</span>
            {:else if m.downloaded || p?.done}
              <span class="flex items-center gap-1 text-success"><Icon name="checkCircle" size={12} />{size(m)}</span>
            {:else if p}
              <span class="text-ink-dim tabular-nums">{pct(p) != null ? `${pct(p)}%` : `${Math.round(p.downloaded / 1e6)} MB`}</span>
            {:else}
              <span class="text-ink-faint">{size(m)}</span>
            {/if}
          </div>
          {#if p && !p.done && !p.error && store.downloadingModels}
            <div class="mt-1.5"><Progress value={pct(p)} height={3} /></div>
          {:else if p?.error}
            <p class="mt-1 truncate text-[11px] text-danger" title={p.error}>{p.error}</p>
          {/if}
        </div>
      {/each}
    </div>
    <p class="mt-2 text-[11px] leading-relaxed text-ink-faint">
      Models run on this computer and download the first time a step needs them.
      {#if dir}Stored in <code class="font-mono select-text">{dir}</code>.{/if}
      Face recognition uses InsightFace’s ArcFace network (the buffalo_s pack). InsightFace says its pretrained models are for non-commercial research purposes only, which is narrower than this app’s own licence; the README has the details.
    </p>

    <h3 class="eyebrow mt-5">People and faces</h3>
    <div class="mt-2 rounded-[8px] border border-line bg-base px-3 py-2.5">
      <div class="flex items-center gap-3">
        <div class="min-w-0 flex-1">
          <p class="text-xs text-ink">
            {#if !store.faces || store.faces.scanned + store.faces.stale === 0}
              No faces looked for yet
            {:else}
              {plural(store.faces.faces, 'face')} on {plural(store.faces.scanned + store.faces.stale, 'photo')}
            {/if}
          </p>
          <p class="text-[11px] text-ink-faint">
            {#if store.faces && store.faces.photos > 0}
              {store.faces.scanned} of {plural(store.faces.photos, 'filed photo')} looked at{#if store.faces.stale}, {store.faces.stale} edited since{/if}
              {#if store.faces.named} · {store.faces.named} named{/if}
            {:else}
              Faces are looked for on filed photos.
            {/if}
          </p>
        </div>
        <button
          class="btn-sm shrink-0"
          disabled={store.busy || !store.faces || store.faces.scanned >= store.faces.photos}
          onclick={() => store.findFaces()}
        >
          <Icon name="scanFace" size={13} />Find faces
        </button>
      </div>
      <div class="mt-2.5 flex items-center gap-3 border-t border-line/70 pt-2.5">
        <p class="min-w-0 flex-1 text-[11px] leading-snug text-ink-dim">
          Faces are found on this computer. The numbers that tell them apart, and a small picture of each face, are kept in the library only; they are never sent anywhere or written into a photo. Only a named face’s box and its name are written into the archive copy.
        </p>
        <button class="btn-danger shrink-0" disabled={store.busy || !store.faces?.faces} onclick={() => store.forgetAllFaces()}>
          <Icon name="trash" size={12} />Forget all faces
        </button>
      </div>
    </div>

    <h3 class="eyebrow mt-5">AI agent</h3>
    <div class="mt-2 rounded-[8px] border border-line bg-base px-3 py-2.5">
      <div class="flex items-center gap-3">
        <div class="min-w-0 flex-1">
          <p class="text-xs text-ink">
            {agent?.enabled ? 'An agent on this computer can work in the app' : 'No agent can work in the app'}
          </p>
          <p class="text-[11px] leading-snug text-ink-faint">
            It can look at photos, run steps, turn, date and file them. It cannot delete anything or change a scan.
          </p>
        </div>
        <button class="btn-sm shrink-0" disabled={!agent || switching} onclick={switchAgent}>
          {agent?.enabled ? 'Turn off' : 'Turn on'}
        </button>
      </div>
      {#if agent?.enabled && agent.problem}
        <p class="mt-2 text-[11px] leading-snug text-danger select-text">{agent.problem}</p>
      {:else if agent?.enabled}
        <div class="mt-2.5 flex items-center gap-2">
          <code class="input flex min-w-0 flex-1 items-center truncate font-mono text-xs text-ink-dim select-text" title={agent.address}>
            {agent.address}
          </code>
          <button class="btn-sm shrink-0" onclick={copyAddress}>Copy</button>
        </div>
        <p class="mt-1.5 text-[11px] leading-snug text-ink-faint">
          Add it to your agent as an MCP server (HTTP). Whoever has this address can use it, but only from this computer.
        </p>
      {/if}
      <p class="mt-2.5 border-t border-line/70 pt-2.5 text-[11px] leading-snug text-ink-dim">
        This is the one part of the app where photos can leave your computer: the pictures an agent looks at, with their names, dates and places, go to the company that runs its model.
      </p>
    </div>

    <h3 class="eyebrow mt-5">Updates</h3>
    <div class="mt-2 rounded-[8px] border border-line bg-base px-3 py-2.5">
      <div class="flex items-center gap-3">
        <div class="min-w-0 flex-1">
          <p class="text-xs text-ink">
            {#if updater.phase === 'ready'}
              Version {updater.next?.version} is installed
            {:else if updater.next}
              Version {updater.next.version} is available
            {:else if updater.phase === 'current'}
              You're on the latest version
            {:else}
              Photo Archiver
            {/if}
          </p>
          <p class="text-[11px] text-ink-faint">
            Current version {updater.version || '…'}
            {#if updater.phase === 'ready'}· restart to start using the new one{/if}
          </p>
        </div>
        {#if updater.phase === 'ready'}
          <button class="btn-sm" onclick={() => updater.restart()}>Restart now</button>
        {:else if updater.phase === 'downloading'}
          <span class="flex items-center gap-2 text-[11px] text-ink-dim"><Spinner size={12} />Downloading…</span>
        {:else if updater.next}
          <button
            class="btn-sm"
            disabled={store.busy}
            title={store.busy ? 'Wait for the running restore to finish' : 'Download and install'}
            onclick={() => updater.install()}
          >
            <Icon name="download" size={13} />Install update
          </button>
        {:else}
          <button class="btn-sm" disabled={updater.phase === 'checking'} onclick={() => updater.check()}>
            {#if updater.phase === 'checking'}<Spinner size={12} />Checking…{:else}Check for updates{/if}
          </button>
        {/if}
      </div>
      {#if updater.phase === 'downloading'}
        <div class="mt-2"><Progress value={updater.progress} height={3} /></div>
        <p class="mt-1.5 text-[11px] text-ink-faint">The app may close when the download is done, to install it.</p>
      {/if}
      {#if updater.error}
        <p class="mt-2 text-[11px] leading-snug text-danger select-text">{updater.error}</p>
        <p class="mt-1 text-[11px] text-ink-faint">
          You can also download it from <code class="font-mono select-text">{RELEASES_URL}</code>
        </p>
      {/if}
    </div>

    <h3 class="eyebrow mt-5">Diagnostics</h3>
    <div class="mt-2 mb-4 flex items-center gap-3 rounded-[8px] border border-line bg-base px-3 py-2.5">
      <div class="min-w-0 flex-1">
        <p class="text-xs text-ink">Activity log</p>
        <p class="truncate font-mono text-[11px] text-ink-faint select-text" title={logs}>{logs}</p>
      </div>
      <button class="btn-sm" onclick={() => openLogDir()}><Icon name="folderOpen" size={13} />Open</button>
    </div>
  </div>
</Modal>
