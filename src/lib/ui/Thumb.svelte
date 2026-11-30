<script lang="ts">
  import { thumbUrl } from '../thumbs'
  import { store } from '../store.svelte'
  import Icon from './Icon.svelte'

  let { id, alt = '', fit = 'cover' }: { id: number; alt?: string; fit?: 'cover' | 'contain' } = $props()

  let el = $state<HTMLDivElement>()
  let near = $state(false)
  let src = $state<string | null>(null)
  let failed = $state(false)

  // Only ask for the thumbnail once the tile is close to the viewport, so a
  // long grid doesn't decode hundreds of scans it never shows.
  $effect(() => {
    if (!el || near) return
    // The margin only reaches past the edge of the observer's root, so that
    // has to be the scrolling container, not the window.
    const io = new IntersectionObserver((entries) => entries.some((e) => e.isIntersecting) && (near = true), {
      root: el.closest('[data-thumb-root]'),
      rootMargin: '500px',
    })
    io.observe(el)
    return () => io.disconnect()
  })

  $effect(() => {
    void store.thumbVersion
    if (!near) return
    let alive = true
    failed = false
    thumbUrl(id)
      .then((u) => alive && (src = u))
      .catch(() => alive && ((src = null), (failed = true)))
    return () => {
      alive = false
    }
  })
</script>

<div bind:this={el} class="h-full w-full">
  {#if src}
    <img {src} {alt} draggable="false" decoding="async" class="h-full w-full {fit === 'cover' ? 'object-cover' : 'object-contain'}" />
  {:else if failed}
    <div class="grid h-full w-full place-items-center text-ink-faint"><Icon name="alertTriangle" size={16} /></div>
  {:else}
    <div class="h-full w-full animate-pulse rounded-[4px] bg-surface-2"></div>
  {/if}
</div>
