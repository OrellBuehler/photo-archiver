<div align="center">

<img src="docs/assets/logo.svg" width="88" alt="">

# Photo Archiver

**Restore and organize scanned old photos.**<br>
Crop, straighten, revive colour and clear dust — then file clean copies by year and event.

[![Latest release](https://img.shields.io/github/v/release/OrellBuehler/photo-archiver?color=e08a3c)](https://github.com/OrellBuehler/photo-archiver/releases/latest)
[![CI](https://github.com/OrellBuehler/photo-archiver/actions/workflows/ci.yml/badge.svg)](https://github.com/OrellBuehler/photo-archiver/actions/workflows/ci.yml)
[![License: PolyForm Noncommercial](https://img.shields.io/badge/license-PolyForm%20Noncommercial-4f9be0)](LICENSE.md)

[**Website**](https://orellbuehler.github.io/photo-archiver/) · [**Download**](https://github.com/OrellBuehler/photo-archiver/releases/latest) · [Build from source](#build-from-source)

<img src="docs/assets/grid.webp" alt="Photo Archiver: a sidebar of places, a grid of scans and an inspector for date, title and folder">

</div>

Photo Archiver is a desktop app for the pile of scans that comes out of digitizing family albums,
shoeboxes and slides. It turns a folder of raw flatbed scans into a tidy archive of cleaned-up copies
(JPEG, or lossless TIFF or PNG if you prefer) that any photo library (Immich, Apple Photos, a plain
folder…) can take from there.

- **Runs on your computer.** No account, no telemetry, nothing uploaded.
- **Never touches your scans.** Every step works on a copy in a separate archive folder.
- **Windows, macOS and Linux**, built with Rust, Tauri and Svelte.

## What it does

| Scan | Restored |
| --- | --- |
| <img src="docs/assets/before-1.webp" width="380" alt="Tilted, faded scan with white margins"> | <img src="docs/assets/after-1.webp" width="380" alt="The same photo cropped, straightened and colour-restored"> |

<sub>Real output of the “Restore” recipe. The input is a simulated scan of a public-domain photograph
(tilted, faded and speckled on a white scanner bed).</sub>

### Restore

Pick a recipe — *Just file*, *Tidy*, *Restore* or *Everything* — or tick individual steps:

| Step | What it does |
| --- | --- |
| Auto-rotate | Applies the rotation the scanner recorded in EXIF |
| Invert negative | Turns a scan of a film negative into a positive; optional, never part of a recipe |
| Crop borders | Trims the white or black scanner margin, the dark mount of a slide or the holder around a film frame, and turns a crooked print upright |
| Straighten | Levels photos whose lines clearly lean |
| Restore colour | Lifts fading and removes colour casts (CLAHE + white balance) |
| Remove dust | Paints out specks and small scratches |
| Smart orient · Remove scan lines · Restore faces · Upscale 4× | Optional AI steps (ResNet-50, LaMa, SCRFD + GFPGAN, Real-ESRGAN) |
| Colourize black-and-white | Optional AI step (DeOldify) that adds guessed colours; never part of a recipe |

- Works on one photo, a selection, or everything in the current view — several photos at a time.
- **Resumable:** steps a photo already has are skipped, so re-running a recipe only does what is missing.
- **Crop and straighten by hand** when the automatic result is off: press <kbd>X</kbd> in the large view (or
  use the button in the restore panel or the right-click menu), drag the corners, edges or the whole
  rectangle, turn the photo with the slider or draw a line along something that should be level, and press
  <kbd>Enter</kbd>. The crop never leaves the photo, so there are no empty corners. It counts as *Crop borders*
  and *Straighten* for that photo, so a recipe never redoes them; undo takes it back, and *Start over* discards it.
  If the automatic crop already cut too much, go back one step in the history first.
- **Colourize** is ticked by hand and is not part of *Everything*. The colours are a plausible guess, not the
  real ones. The network sees a smaller copy and only its colour is used, laid over the full-size original, so
  the sharpness and tones stay as they were. Black-and-white and sepia prints are recognised; when you restore
  several photos at once, the ones already in colour are left alone (the history says so, and they are not tried
  again), while a single photo you pick yourself is always colourized. It runs after the scan-line repair and
  before the faces.
- **Undo / redo** per photo, step by step. *Start over* goes back to the scan.
- The AI models are downloaded once on first use (about 1 GB for all six) and run locally through ONNX Runtime.
  They are the experimental part of the app; the classic steps do not need them. The colourize model is
  [DeOldify](https://github.com/jantic/DeOldify) (MIT), converted to ONNX by
  [FaceFusion](https://github.com/facefusion/facefusion-assets).

<img src="docs/assets/crop.webp" width="560" alt="Cropping and straightening by hand in the large view: a crop frame, a straighten slider, a level-a-line button and a shape menu">

### Film negatives and slides

Scan the film as it is, in colour and without the scanner's own inversion, and tick *Invert negative*.

- It finds the colour of the film itself, the orange of a colour negative, from the clear border around the
  picture or, when the scan has none, from the picture. It takes that out of each colour, turns the picture
  over the way film responds to light (not as 255 minus the value), and sets the black and white points of each
  colour, so the orange cast is gone and greys stay grey. Black-and-white film is turned over the same way and
  stays neutral.
- The holder, the border of the film and the light table around the picture come out black, so *Crop borders*
  can cut them away. That is why the step runs before the crop, and right after *Auto-rotate*.
- It is ticked by hand and is not part of any recipe, *Everything* included: every photo it is ticked for is
  inverted, negative or not. When the one photo you have picked looks like a colour negative, the restore panel
  says so and offers to tick the step. That is a guess from the colours only; black-and-white negatives are not
  recognised, and nothing is skipped for you in a batch, so pick the negatives yourself.
- *Crop borders* also trims a slide or a film frame lying in a dark mount: the black surround, the corners the
  opening rounds off and a soft edge. Prints on a white scanner bed are cropped as before.
- Slides lying apart in a holder are found by *Split* like prints on a bed. A strip of negatives is seen as one
  piece, not as its frames: mark each frame by hand (<kbd>S</kbd>), then invert the photos.
- A scan with 16 bits per channel, filed as TIFF or PNG, is inverted in 16 bits (see *Archive format*). From an
  8-bit scan, or with JPEG as the file type, the very dense parts of a thin or underexposed negative come out
  noisy and a little cyan, because they hold only a few levels.
- Not done: film-stock profiles and dust removal by infrared. A scan with no film picture in it fails with a
  message instead of coming out wrong.

### Several photos on one scan

Put two or more prints on the flatbed and scan them together; the app cuts them apart.

<img src="docs/assets/split.webp" width="560" alt="Splitting a scan: four prints on a flatbed scan, each with a numbered frame">

- Press <kbd>S</kbd> on a scan (or use *Split into photos* in the large view, the restore panel or the
  right-click menu). Every print it finds gets a numbered frame: drag it to move, its handles to resize, the
  round knob to turn it; drag on the scan to add a photo, <kbd>Del</kbd> removes the selected frame.
  <kbd>Enter</kbd> splits, <kbd>Esc</kbd> cancels. Dashed frames are ones it was not sure of.
- Each photo is a photo of its own: date it, restore it, file it. It starts with the scan's date, title,
  caption and folder and wears a small badge in the grid. *Show the whole scan* goes back to the original.
- *Split scans with several photos* (restore panel, or right-click on a selection) does it in a batch, only for
  scans where it clearly finds two or more whole prints. The rest are left alone, and it can be stopped.
- *Undo the split* removes the photos and puts the scan back in the inbox, asking first if some were already
  worked on. The scan file is never touched. Prints that touch with no gap between them cannot be told apart:
  mark those by hand.

### Organize

- **Inbox → date → restore → archive.** The sidebar shows what is left: *Inbox*, *Needs a date*, *Failed*.
- **Fast dating:** <kbd>D</kbd> jumps to the year, <kbd>Enter</kbd> saves and moves to the next photo,
  <kbd>.</kbd> repeats the last date.
- **Rough dates:** not sure of the year? Type `ca 1975` (or `c1975`, `~1975`, `1975?`) for *around 1975*,
  or `1970s` (or `197x`) for a whole decade. The *Exact / Circa / Decade* switch next to the year field does
  the same without the keyboard, and <kbd>.</kbd> and batch editing keep it. They read `c. 1975` and `1970s`
  everywhere, a decade has its own entry in the sidebar, and neither counts as *Needs a date*.
- **Captions:** <kbd>N</kbd> jumps to the caption under the title: who is in the photo, where, what happened.
  <kbd>Enter</kbd> starts a new line, <kbd>Ctrl</kbd>+<kbd>Enter</kbd> or leaving the field saves (and
  <kbd>Ctrl</kbd>+<kbd>Enter</kbd> moves on to the next photo), <kbd>Esc</kbd> takes back what you typed. Select
  several photos to give them one caption; left empty, their captions stay as they are. Search finds captions,
  tiles with one carry a small mark and the large view shows it above the photo. A photo cut from a scan starts
  with the scan's caption, and <kbd>.</kbd> repeats the date and folder, never a caption. A description that
  is already in a scanned JPEG is offered as its caption, unless it is only what a scanner or camera leaves
  there. The caption is written into the archive copy, where photo libraries show it as the
  description (see [archive format](#archive-format)); changing it later updates the file in place.
- **People:** <kbd>P</kbd> jumps to *People* under the caption. Type a name and press <kbd>Enter</kbd> or a
  comma; <kbd>Backspace</kbd> on an empty line takes the last one off, <kbd>↑</kbd> <kbd>↓</kbd> choose from the
  names you used before (the most photographed first) and <kbd>Esc</kbd> closes them. <kbd>Enter</kbd> on an
  empty line moves to the next photo. Names are free text, with no face recognition. What you type is the same
  person as an earlier entry when it differs only in case, spaces or the way an umlaut is encoded:
  `rosa bühler`, `Rosa  Bühler ` and `ROSA BÜHLER` are one person, shown as first typed; `Rosa Buehler` is
  another (`ß` counts as `ss`). A name cannot contain a comma or semicolon, and a photo holds at most 30. <kbd>,</kbd>
  adds the people of the photo before this one (the button says whose they were), `.` stays date and folder.
  The sidebar lists the people with their photo counts and a click shows their photos; search finds names too.
  Select several photos to add names to all of them or to take one off. Click a name to spell it differently
  on every photo; a spelling someone else already has merges the two, after asking. A name nobody is on any
  more is forgotten, so it is not offered again. Photos cut from a scan start with the scan's people.
- **Places:** <kbd>L</kbd> jumps to *Place* under the people. Type where the photo was taken, as free text
  (`Chalet Meier`, `Bei Oma`, `Interlaken`). The field offers the places you used before, the most
  photographed first, and then towns from a list that comes with the app: about 238,000 towns of 500 people and
  up from all over the world, with their region and country. Typing `zurich`, `Zürich` or `zuerich` finds the
  same town, `Munich` finds `München`, and the town is filled in with its coordinates, region and country. The
  list is part of the app: nothing is looked up online. <kbd>↑</kbd> <kbd>↓</kbd> choose, <kbd>Enter</kbd> takes
  the marked one, and <kbd>Enter</kbd> with nothing marked saves and moves to the next photo. A place does not
  need coordinates; type or paste them in the second field if you know them: `46.6242, 8.0414`,
  `46.6242 N 8.0414 E`, `46°37'27"N 8°02'29"E` or a Google Maps address with `@46.6242,8.0414`. They are
  remembered with the place, so the next photo at `Chalet Meier` has them too. A place is the same as an
  earlier one when it differs only in case or spaces (`oma's haus` and `Oma's  Haus`; `Zürich` and `Zurich`
  are two), and all photos at a place share its position: typing another position for it moves it for all of
  them, and emptying the position field takes it off all of them. <kbd>Shift</kbd>+<kbd>L</kbd> gives the
  photo the place of the photo before this one (the button says whose it was); <kbd>.</kbd> and <kbd>,</kbd>
  do not carry it. The sidebar lists the places with their photo counts, a click shows their photos, search
  finds a place's name and its town, region and country, and tiles with a place carry a small pin. Select
  several photos to put them all at one place (left empty, their places stay as they are) or to take the place
  off. *Rename everywhere* spells a place differently on every photo; a spelling another place already has
  merges the two, after asking. A place no photo is at any more is forgotten. Photos cut from a scan start with the scan's
  place; the back of a print has none. No map and no lookup of coordinates from a name.
- **Backs of prints:** scanned the back of a print too, with a date or a note on it? Link the two scans and the
  back is kept with its print. Select both and choose *Second is the back of the first* (right-click, or
  *Link as the back* in the inspector, where a swap button turns them round if you picked them the wrong way
  round), or on one photo choose *This is the back of the previous photo*. For a stack scanned print, back,
  print, back… select it all and choose *Pair every second scan as a back…*: it follows the order of the grid
  (sort by file name for scans numbered as the scanner made them), names the first pair and asks first. No OCR:
  the two are only linked. A back is not a photo of its own, so it leaves the grid, the inbox, *Needs a date*
  and every count and is never restored; a print has at most one, and a scan that was split cannot have one or
  be one. A small flip mark on the print's tile says it has a back. <kbd>B</kbd> opens the large view on the
  back and flips between the two, <kbd>Alt</kbd>+<kbd>B</kbd> does it while you are typing in a field, so you
  can read a date off the back and type it for the print without moving; the inspector keeps showing the print,
  and <kbd>[</kbd> <kbd>]</kbd> turn the back while it is shown. *Unlink* (the message after linking, the
  inspector, the right-click menu) makes it a photo of its own again, in the inbox. Removing a print asks what
  becomes of its back: by default it goes back to the inbox, or it is removed with the print.
- **The back in the archive:** a copy of the back is filed next to the print, in the same folder under the same
  name with `_back` before the extension (`organized/1978/1978-06_SCAN_0412_17_back.jpg`), in the print's
  format. It carries the print's date, so a library puts the two side by side, and where the scan came from;
  the caption and the people stay on the print. It follows the print when its date, folder or format change,
  goes with it when it is removed or started over, and is removed when you unlink. A JPEG scan that needs no
  turning is copied as it is. The print's own file is never touched, and neither are your scans.
- Years and months are read from the scan folders (`1978/06/…`, `1978/Juni/…`; rough ones as `1970s/…`,
  `ca 1975/…`, `c1975/…` or `~1975/…`), titles from file names (`SCAN_0412_Grandma.jpg`).
- Archive copies land in `organized/<folder>/<year>/<year>-<month>_<name>.jpg` (`.tif` or `.png` if you
  chose another [archive format](#archive-format)) with the date, the caption and the source path written
  into the file. A circa date files as `<year>/<year>-ca_<name>.jpg`, a decade as `1970s/1970s_<name>.jpg`.
  EXIF cannot say "around", so it holds 1 January of the year (of a decade's first year) and photo libraries
  still sort the photo; the file's note says `circa 1975` or `1970s`. Change a date or folder later and the
  file moves along.
- **Find duplicates** by how photos look (perceptual hash), so rescans are caught too.
- Large view with a before/after slider, zoom, and hold-<kbd>O</kbd> to peek at the original.

### Archive format

*Settings → Archive copies → File type* chooses what the archive's copies are written as:

| Format | Good for |
| --- | --- |
| **JPEG** (default) | Small files that every photo library reads. Quality 97. A JPEG scan filed with no step is copied without re-encoding; every step saves the photo again, with a little loss. |
| **TIFF** | Lossless (Deflate-compressed). Nothing is lost however many steps a photo goes through. |
| **PNG** | Lossless too, and opens everywhere. |

- **Disk space.** TIFF and PNG files are several times the size of the JPEG (about 1.5× for a grainy print,
  4× or more for a clean one), and the undo history keeps a copy of each step in the photo's own format. A scan
  with 16 bits makes files twice the size of its 8-bit version or more, as the extra bits are mostly the
  scanner's noise, which does not compress.
- **It applies to photos filed from now on.** Photos already in the archive keep their format, also when a
  date change moves them. *Convert N photos to …* in the same place writes them again in the chosen format
  from how they look now, removes the old file and keeps every step: older undo states stay as they were
  saved and are converted when you go back to them. It can be stopped, and converting to JPEG is the one way
  that loses quality. Your scans are never touched.
- **8 or 16 bits per channel.** A scan that has 16 (a scanner's TIFF or PNG, in colour or grey) keeps them in
  the archive when the file type is TIFF or PNG. Filing, turning, *Crop borders*, *Straighten*, crop by hand,
  *Remove dust*, *Restore colour* and *Invert negative* work on the 16-bit pixels, and so do undo, redo, *Start
  over*, *Convert N photos to …* from TIFF to PNG and back, and refiling under another date. That is what a
  faded print or a dense negative needs: it uses a small part of the levels, and *Restore colour* stretches that
  part over the whole range, from thousands of levels where an 8-bit copy has a few dozen, so a sky stays smooth
  instead of showing bands. Where a step has to decide something (where the print ends, how it is tilted, which
  specks are dust) it looks at an 8-bit view of the photo, so it decides what it decides on an 8-bit copy. The
  inspector adds a *Depth* line, *16 bits per channel*, to the *File* section of such a photo; an 8-bit one has
  none. *Smart orient* only chooses the turn and keeps the depth.
- **Where a photo goes back to 8 bits.** With JPEG as the file type, a 16-bit scan is reduced to 8 bits when it
  is filed, and *Convert N photos to …* JPEG does the same to those already filed. With TIFF or PNG it is
  reduced by *Remove scan lines*, *Restore faces* and *Colourize black-and-white* whenever they change the photo,
  as the models see 8 bits; by *Upscale 4×*, which writes a separate 8-bit copy; and when it is cut out of a scan
  with several photos, the cut-outs being 8-bit JPEGs. The thumbnails and the search for duplicates are made
  from an 8-bit version, and the screen shows 8 bits. An 8-bit scan stays 8-bit and is handled as it always
  was.
- **Colour profiles.** The app works in sRGB. A scan that says it is in another profile (Adobe RGB, ProPhoto,
  Display P3, a scanner's own, a grey profile on a greyscale scan; in a JPEG, TIFF, PNG or WebP) is converted
  to sRGB when it is opened, so its colours come out as they were meant to; so does a PNG that only gives a
  gamma and primaries. A scan with no profile, or with an sRGB one, is read exactly as it is. A profile that is
  damaged, or does not fit the picture, is ignored and the scan taken as sRGB. Every copy the app writes
  (archive copies in all three formats, the cut-outs of a split scan, the upscale) carries an sRGB profile of
  about 600 bytes, which stays in the file when the metadata is written again. A JPEG scan filed with no step
  is copied as it is and so keeps its own profile; the first step that saves it again converts it. Thumbnails
  carry none.
- **The date, the source path and the caption** are written into all three (PNG EXIF in its standard `eXIf`
  chunk) and written again after every step, edit and undo. Other tags from the scan, such as the scanner
  model, stay only in a JPEG that was filed and left as it is.
- **Where the caption goes.** It is the image description, which is what Immich shows as the photo's
  description: EXIF `ImageDescription` (UTF-8, so umlauts and line breaks survive), plus XMP `dc:description` in
  all three formats and the UTF-16 tags `XPComment` and `XPSubject`, which Windows Explorer shows as
  *Comments* and *Subject*. Libraries differ in which of these they read.
- **Where the names go.** Into the same copy, in all three formats and without touching the pixels: XMP
  `dc:subject` (the keywords most programs read), `Iptc4xmpExt:PersonInImage` (the property for the people in a
  photo), `digiKam:TagsList` (what Immich imports as tags; it reads neither of the others) and the UTF-16 tag
  `XPKeywords`, which Windows Explorer shows as *Tags*. A name with a `/` is written with `∕` in the tag list,
  where a slash would make a sub-tag. Taking a name off, or renaming it, rewrites the file the same way; with
  nobody left, the app's own entries are removed. No face regions are written.
- **Where the place goes.** A place with coordinates is written as EXIF GPS (`GPSLatitude` and `GPSLongitude`
  with their N/S and E/W references, exact to a millionth of a degree, `GPSMapDatum` WGS-84), which is where
  Immich and other libraries read a photo's position; with a town, region or country it also writes XMP
  `photoshop:City`, `photoshop:State` and `photoshop:Country`, and the name as `Iptc4xmpCore:Location`. A place
  without coordinates writes only the XMP. It works in all three formats and is rewritten after every step,
  edit and undo. Clearing the place, or its coordinates, removes what the app wrote. XMP that another program
  put in a file is left alone, so the place is then only in the EXIF GPS (a place without coordinates is not in
  that file at all).
- **A scan's own GPS.** A JPEG scan that carries a position (a photo from a phone, say) keeps it in the
  archive copy only while that copy is the file as it was scanned (no step yet), as every other tag of the
  scan does. A place with coordinates replaces it; a place without coordinates leaves it alone. Clearing the
  place removes only what the app wrote, so a replaced position does not come back. The scan itself is never
  changed, and the app does not read a scan's GPS into a named place.
- **Where the source path goes.** The source path, and `circa 1975` or `1970s` for a rough date, are in EXIF
  `DocumentName`, so they never mix into the caption. A photo with no caption keeps them in
  `ImageDescription`, as before. Files filed by an earlier version keep that older layout until their next
  edit rewrites the tags.
- **Changing or clearing a caption** rewrites only the metadata of the file, in place: the pixels are not
  encoded again and the history gets no new step. XMP that another program put in a file is left alone, so
  the caption is then in EXIF only.
- The **4× upscale** is always a JPEG in `enhanced/`, and the cut-outs of a split scan are JPEGs in the
  hidden `.splits` folder. The archive format does not change either.

<img src="docs/assets/compare.webp" alt="Comparing a scan with its restored copy in the large view">

## Install

Grab the installer for your system from the [latest release](https://github.com/OrellBuehler/photo-archiver/releases/latest):

| System | File |
| --- | --- |
| Windows 10 / 11 (x64) | `…_x64-setup.exe` or `…_x64_en-US.msi` |
| macOS (Apple Silicon) | `…_aarch64.dmg` |
| Linux (x86-64) | `…_amd64.AppImage`, `…_amd64.deb` or `….x86_64.rpm` |

The installers are not code-signed, so Windows SmartScreen and macOS Gatekeeper ask for confirmation on
first start.

Supported input formats: JPEG, PNG, TIFF, WebP, BMP, GIF and HEIC / HEIF (the format phones write).
HEIC is read by a decoder built into the app, so there is nothing more to install on any system. It reads
8-bit photos, which is what iPhones write by default; a 10-bit HEIC is reported as unreadable for that one
photo, and a damaged file fails alone without stopping a folder scan. Photos in Display P3 are
converted to sRGB, and rotation, mirroring and cropping stored in the file are applied. HEIC uses the HEVC
video codec, which is covered by patents; the decoder does not come with a patent licence.

## Keyboard

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> / <kbd>Esc</kbd> | Open a photo large / back to the grid |
| <kbd>D</kbd> | Type the date of the focused photo |
| <kbd>N</kbd> | Write the caption of the focused photo; <kbd>Ctrl</kbd>+<kbd>Enter</kbd> saves and moves on, <kbd>Esc</kbd> takes it back |
| <kbd>P</kbd> | Type who is in the focused photo; <kbd>Enter</kbd> or <kbd>,</kbd> adds a name, <kbd>Backspace</kbd> takes the last one off |
| <kbd>,</kbd> | The same people as the photo before this one (not in a text field, where it adds a name) |
| <kbd>L</kbd> | Type where the focused photo was taken; <kbd>↑</kbd> <kbd>↓</kbd> choose a place or town, <kbd>Tab</kbd> goes on to the coordinates, <kbd>Enter</kbd> saves and moves on |
| <kbd>Shift</kbd>+<kbd>L</kbd> | The same place as the photo before this one |
| <kbd>.</kbd> | Same date (and folder) as the last photo, rough or exact |
| <kbd>R</kbd> / <kbd>I</kbd> | Restore panel / info panel |
| <kbd>B</kbd> | Open the back of a print and flip between the print and its back; <kbd>Alt</kbd>+<kbd>B</kbd> does it in a text field too |
| <kbd>[</kbd> <kbd>]</kbd> | Rotate left / right (the back, while it is shown) |
| <kbd>X</kbd> | Crop and straighten by hand; then <kbd>Enter</kbd> applies, <kbd>Esc</kbd> cancels, double-click starts over |
| <kbd>S</kbd> | Split a scan with several photos; then <kbd>Enter</kbd> splits, <kbd>Esc</kbd> cancels, <kbd>Del</kbd> removes the selected frame |
| <kbd>C</kbd> / hold <kbd>O</kbd> | Compare with the scan / peek at the scan |
| <kbd>Ctrl</kbd>+<kbd>Z</kbd>, <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>Z</kbd> | Undo / redo the last step |
| <kbd>Ctrl</kbd>+<kbd>A</kbd>, <kbd>Space</kbd>, <kbd>Shift</kbd>+arrows | Select |
| <kbd>/</kbd> | Search |
| <kbd>?</kbd> | All shortcuts |

## Build from source

Requirements: [Rust](https://rustup.rs) (stable), [Bun](https://bun.sh) and the
[Tauri prerequisites](https://tauri.app/start/prerequisites/) for your platform.

```sh
git clone https://github.com/OrellBuehler/photo-archiver
cd photo-archiver
bun install

bun run tauri dev      # run with hot reload
bun run tauri build    # build installers into src-tauri/target/release/bundle
```

```sh
bun run check                      # type-check the frontend
cd src-tauri && cargo test         # backend tests
```

GPU inference is opt-in and falls back to the CPU: `bun run tauri build --features cuda` (NVIDIA) or
`--features directml` (Windows).

## How it is built

```
src/                 Svelte 5 + Tailwind 4 frontend
  lib/store.svelte.ts  one reactive store: places, selection, tasks
  lib/views/           grid, large view (crop and split by hand), duplicates
  lib/inspector/       info, batch edit and restore panels
src-tauri/src/       Rust backend
  scan.rs              walks the scans folder, reads dates and titles
  pipeline.rs          runs restore steps, several photos at a time
  imaging.rs           crop, straighten, colour, dust, JPEG/TIFF/PNG writing (pure Rust)
  imaging/deep.rs      photos with 16 bits per channel: reading, writing, what is kept and what is reduced
  icc.rs               colour profiles: scans converted to sRGB, the sRGB profile every copy carries
  heic.rs              reads HEIC and HEIF photos (pure Rust)
  regions.rs           finds and cuts out the prints on a scan with several
  split.rs             splits a scan into photos and rejoins them
  ml.rs                ONNX models: orient, scan lines, faces, colours, upscale
  colorize.rs          tells black-and-white from colour, puts guessed colours on the original lightness
  negative.rs          turns film negatives into positives, tells colour negatives from other scans
  snapshots.rs         per-photo undo/redo stack
  organize.rs          archive layout and moves
  places.rs            where photos were taken: places, coordinates, suggestions
  gazetteer.rs         the offline town list behind the suggestions (data/gazetteer.z)
  db.rs                SQLite library (sqlx)
src-tauri/data/      gazetteer.z (the town list) and build-gazetteer.py, which makes it
docs/                the project website (GitHub Pages)
```

The library database, thumbnails and models live in the app data directory; the archive folder holds only
your photos (plus a hidden `.snapshots` folder for undo).

## License

[PolyForm Noncommercial 1.0.0](LICENSE.md) — free for personal and other noncommercial use.

The town list behind the place suggestions (`src-tauri/data/gazetteer.z`) is made from
[GeoNames](https://www.geonames.org) data (towns of 500 people and up, with their names in other languages),
licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). It was reduced for this app;
`src-tauri/data/build-gazetteer.py` shows how.

Sample photographs on this page and the website are in the public domain (Library of Congress, NASA,
National Archives and others, via Wikimedia Commons). Titles and dates in the screenshots are made up.
