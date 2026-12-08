<script lang="ts">
  import { faceUrl } from '../thumbs'
  import Icon from './Icon.svelte'

  let { id, size = 56, alt = 'A face' }: { id: number; size?: number; alt?: string } = $props()

  let el = $state<HTMLDivElement>()
  let near = $state(false)
  let src = $state<string | null>(null)
  let failed = $state(false)

  // Like the thumbnails: only ask for the picture once it is close to the screen.
  $effect(() => {
    if (!el || near) return
    const io = new IntersectionObserver((entries) => entries.some((e) => e.isIntersecting) && (near = true), {
      root: el.closest('[data-thumb-root]'),
      rootMargin: '300px',
    })
    io.observe(el)
    return () => io.disconnect()
  })

  $effect(() => {
    if (!near) return
    let alive = true
    failed = false
    faceUrl(id)
      .then((u) => alive && (src = u))
      .catch(() => alive && ((src = null), (failed = true)))
    return () => {
      alive = false
    }
  })
</script>

<div bind:this={el} class="shrink-0 overflow-hidden rounded-[6px] bg-surface-2" style="width: {size}px; height: {size}px;">
  {#if src}
    <img {src} {alt} draggable="false" decoding="async" class="h-full w-full object-cover" />
  {:else if failed}
    <div class="grid h-full w-full place-items-center text-ink-faint"><Icon name="scanFace" size={Math.round(size / 3)} /></div>
  {:else}
    <div class="h-full w-full animate-pulse bg-surface-2"></div>
  {/if}
</div>
