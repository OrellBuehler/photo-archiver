<script lang="ts">
  import { store } from '../store.svelte'
  import Modal from './Modal.svelte'

  const GROUPS = [
    {
      title: 'Browse',
      items: [
        [['←', '→', '↑', '↓'], 'Move between photos'],
        [['Enter'], 'Open large view'],
        [['Esc'], 'Back to grid / clear selection'],
        [['Right-click'], 'Everything you can do with a photo'],
        [['/'], 'Search'],
        [['Ctrl', 'scroll'], 'Thumbnail size'],
      ],
    },
    {
      title: 'Select',
      items: [
        [['Space'], 'Toggle photo'],
        [['Shift', '←→↑↓'], 'Extend selection'],
        [['Ctrl', 'A'], 'Select everything in view'],
      ],
    },
    {
      title: 'Date and caption',
      items: [
        [['D'], 'Type the date'],
        [['N'], 'Write the caption'],
        [['Enter'], 'Save and go to the next photo'],
        [['Ctrl', 'Enter'], 'In a caption: save and go to the next photo'],
        [['.'], 'Same date as the last photo'],
        [['ca 1975'], 'Around a year: also c1975, ~1975, 1975?'],
        [['1970s'], 'A whole decade: also 197x'],
      ],
    },
    {
      title: 'People',
      items: [
        [['P'], 'Type who is in the photo'],
        [['Enter'], 'Add the name; on an empty line, go to the next photo'],
        [[','], 'In the field: add the name · otherwise the same people as the photo before'],
        [['↑', '↓'], 'Choose a known name'],
        [['Backspace'], 'On an empty line: take off the last name'],
        [['Tab'], 'Add the suggested name (a dashed pill) · otherwise next field'],
        [['Esc'], 'Close the names / dismiss suggestions / leave the field'],
        [['Enter'], 'In Unnamed faces: name the whole group of faces'],
      ],
    },
    {
      title: 'Place',
      items: [
        [['L'], 'Type where the photo was taken'],
        [['Shift', 'L'], 'Same place as the photo before'],
        [['↑', '↓'], 'Choose a known place or town'],
        [['Enter'], 'Take the marked place · otherwise save and go to the next photo'],
        [['Tab'], 'On to the coordinates: 46.6242, 8.0414'],
        [['Esc'], 'Close the list / leave the field'],
      ],
    },
    {
      title: 'Back of a print',
      items: [
        [['B'], 'See the back of the photo; again to go back to the front'],
        [['Alt', 'B'], 'The same while typing in a field'],
        [['[', ']'], 'In the back: turn it'],
      ],
    },
    {
      title: 'Edit',
      items: [
        [['['], 'Rotate left'],
        [[']'], 'Rotate right'],
        [['M'], 'Mirror a slide scanned back to front'],
        [['X'], 'Crop and straighten by hand'],
        [['S'], 'Split a scan with several photos'],
        [['Del'], 'Remove from library'],
        [['R'], 'Restore panel'],
        [['I'], 'Info panel'],
      ],
    },
    {
      title: 'Large view',
      items: [
        [['O'], 'Hold to see the untouched scan'],
        [['C'], 'Slide between scan and result'],
        [['F'], 'Outline the faces: click one to say who it is'],
        [['+', '−', '0'], 'Zoom in / out / fit'],
        [['Ctrl', 'Z'], 'Undo last step'],
        [['Ctrl', 'Shift', 'Z'], 'Redo'],
      ],
    },
    {
      title: 'Review',
      items: [
        [['V'], 'Check the results nobody has looked at yet'],
        [['G'], 'Good: mark it and go to the next one'],
        [['W'], 'To redo: mark it and go to the next one'],
        [['←', '→'], 'Go back to a photo to mark it differently, or skip one'],
        [['Enter'], 'Finish, once every photo has a mark'],
        [['Esc'], 'Leave; the marks stay, the undo copies of good photos go'],
      ],
    },
    {
      title: 'Crop by hand',
      items: [
        [['Enter'], 'Apply the crop'],
        [['Esc'], 'Cancel'],
        [['Double-click'], 'Back to the whole photo'],
      ],
    },
    {
      title: 'Split a scan',
      items: [
        [['Enter'], 'Split into the photos marked'],
        [['Esc'], 'Cancel'],
        [['Del'], 'Remove the selected frame'],
        [['Drag'], 'Mark one more photo'],
      ],
    },
    {
      title: 'Window',
      items: [
        [['Ctrl', 'B'], 'Toggle sidebar'],
        [['Ctrl', 'I'], 'Toggle inspector'],
        [['Ctrl', ','], 'Settings'],
        [['?'], 'This list'],
      ],
    },
  ] as const
</script>

<Modal title="Keyboard shortcuts" width={620} onclose={() => (store.shortcutsOpen = false)}>
  <div class="grid grid-cols-2 gap-x-8 gap-y-5 p-5">
    {#each GROUPS as g (g.title)}
      <section>
        <h3 class="eyebrow mb-2">{g.title}</h3>
        <dl class="flex flex-col gap-1.5">
          {#each g.items as [keys, label] (label)}
            <div class="flex items-center justify-between gap-3 text-xs">
              <dt class="text-ink-dim">{label}</dt>
              <dd class="flex gap-1">
                {#each keys as k (k)}<span class="kbd">{k}</span>{/each}
              </dd>
            </div>
          {/each}
        </dl>
      </section>
    {/each}
  </div>
</Modal>
