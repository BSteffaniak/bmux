# Images & Compression

bmux supports inline terminal images through three protocols: **Sixel**, **Kitty
Graphics**, and **iTerm2 inline images**. Images are automatically intercepted,
stored in a per-pane registry, and re-emitted to the host terminal. They also
appear in GIF recordings.

## Supported Image Protocols

| Protocol           | Origin         | How It Works                                                                                                                                      |
| ------------------ | -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Sixel**          | DEC, 1980s     | ASCII-encoded raster data in DCS escape sequences. Widely supported by modern terminals (foot, WezTerm, mlterm, contour, xterm with `-ti vt340`). |
| **Kitty Graphics** | kitty terminal | Binary pixel data or PNG in APC escape sequences. Supports transparency, animation, and efficient placement. Used by kitty, WezTerm, Ghostty.     |
| **iTerm2**         | iTerm2         | Base64-encoded image files (PNG, JPEG, GIF) in OSC sequences. Used by iTerm2, WezTerm, mintty.                                                    |

## How It Works

When a program running inside a bmux pane emits image escape sequences, bmux:

1. **Intercepts** the escape sequences in the PTY output stream
2. **Stores** the image data in a per-pane image registry (with position, dimensions, and raw protocol bytes)
3. **Re-emits** the image to the host terminal using the appropriate protocol for display
4. **Tracks changes** -- when images scroll, move, or are removed, the registry updates automatically

Kitty graphics programs are answered as Kitty answers them (`OK` or an error,
unless they ask for quiet), so a program probing for support finds it. Only
while every terminal attached to the session is known to show no images does a
probe (`a=q`) go unanswered, as in a terminal without Kitty graphics, so that
the program can use text instead. With no terminal attached, or one that has not
said yet, the probe is answered. Images
may be sent inline, zlib-compressed, or through a file, a temporary file
(deleted
once read) or, on Linux, a shared memory object; transmit-and-display (`a=T`)
places the image at the cursor. A PNG (`f=100`) has the size it says itself,
whatever `s=` and `v=` say. Unicode placeholders and animation are not
supported.

### Where the cursor is after an image

An image moves the cursor as in the terminal its protocol comes from, so text
after it is not drawn under it. Its rows and columns are the cells it covers,
wholly or in part: one whose height is exactly 4 rows of cells takes 4, one a
pixel higher 5.

- **Sixel** (as xterm and foot): to the image's last row, in the column it began
  in; a newline then begins the first row below it. With mode 8452 set
  (`CSI ? 8452 h`), to the right of the image in its last row, or to the start of
  the next row when the image reaches the screen's edge. With mode 80 set
  (DECSDM, Sixel display mode), images begin at the screen's top left, and the
  cursor does not move. An image that does not declare its height is as high as
  its lowest pixel set.
- **Kitty** (as kitty): to the right of the image in its last row, or to the
  start of the next row when it reaches the edge. The cursor stays with `C=1`,
  for Unicode placeholders (`U=1`) and relative placements (`P=`), and when the
  image cannot be shown.
- **iTerm2** (as iTerm2 and WezTerm): to the right of the image in its last row,
  at most to the last column. The cursor stays with `doNotMoveCursor=1`.

Moving down scrolls at the bottom of the screen or of the scroll region as
newlines do, the image with the text. The pane's grid makes the movement, once,
and it is part of the pane's output as ordinary control sequences, so clients
and everything else that follows the output agree with the grid.

Applications can use the implemented image operations without a bmux-specific
API. Compatibility depends on the host terminal, protocol operations, image
format, and build features; support for a protocol does not imply support for
every animation, transport, or placement extension. Test the applications and
terminals you intend to use.

## Scrollback Image Presentation

Live output scrolling and attachment scrollback are different paths. Inline
images follow live output. In scrollback they are shown only while it is frozen
(`mode = "frozen"` under `[behavior.scrollback]`), beside the text they were
printed with; the default, `live`, shows the text of the history without its
images. [Images over a connection](#images-over-a-connection) says how they
arrive.

### Target ownership and presentation contract

The pane-runtime plugin owns capture selection, history navigation, generated
history-service calls, and assembly of a coherent text/image window. The core
attachment runtime schedules neutral work and consumes retained presentation; it
must not gain additional pane-history service calls or interpret capture policy.

A displayed historical window binds text and images to the same capture, logical
anchor, projection width, and visible height. Navigation resolves this window
once. The existing `attach-history-images-v2` offset is measured in projected
rows, so a text-navigation offset cannot be passed through without proving it
identifies the same projected window. If that conversion cannot be performed
within the request budget, introduce a versioned anchored-window contract rather
than changing v2 semantics or guessing an offset.

Image content must use a bounded, owner-scoped resource mechanism separate from
text/cell paint operations. Retained placements reference immutable resource
identities and revisions; they do not embed raw terminal protocol bytes in
`RenderOp`. This preserves the graphics-payload exclusion guard. Resource
publication validates encoded size, decoded dimensions, and total retained bytes
before admission; missing or evicted resources require explicit repair rather
than silently displaying an incomplete window.

Placements belong to the producer's own retained surface and use its geometry,
clipping, stacking, and occlusion. They cannot target another owner's
allocation.
Runtime content and plugin image placements must converge on the same retained
compositor, not a second overlay ordering model. Reuse the neutral TUI image
primitives and terminal presenter where compatible with these semantics.

### Atomic window and frame transitions

The attachment-side plugin controller publishes complete text/image
replacements,
including empty image lists. It rejects responses for obsolete capture
identities,
request generations, dimensions, or attachment targets. Prefetched rows must be
trimmed with the corresponding image origin adjustment; cached windows include
both components and remain bounded.

While a replacement loads, retain the last coherent displayed window rather than
mixing new text with old images. Output arriving while pinned updates live state
without moving the captured view. Resizing reprojects both components from the
same logical anchor. Leaving scrollback replaces the historical window with
current live text and images. Capture invalidation enters an explicit recovery
state, never a live-image fallback over historical text. Alternate-screen image
state remains isolated from normal-screen history.

Image placement and interaction authority advance only after successful terminal
presentation. Failed writes retain the last committed scene and require repair;
owner removal, empty replacement, and normal shutdown remove owned host image
placements without deleting unrelated terminal images.

### Required behavioral proof

An attachment integration test must drive the production controller and
presenter:
place an image beside identifiable text, scroll it offscreen, enter history,
navigate away and back, append output while pinned, resize narrower and wider,
and return live. Assert image identity, text-relative position, clipping, and
removal at each transition. Include stale/out-of-order responses, unavailable
captures, failed presentation, alternate-screen transitions, and image-disabled
builds. Protocol-level coverage and a real PTY reproduction complement this
test;
passing capture-service tests alone is insufficient.

## Testing Image Support

### Using kitten (Kitty protocol)

If you have kitty or the `kitten` CLI installed:

```bash
kitten icat /path/to/image.png
```

### Using timg (all protocols)

`timg` supports all three protocols with flag switches:

```bash
brew install timg

# Kitty protocol
timg -pk /path/to/image.png

# Sixel protocol
timg -ps /path/to/image.png

# iTerm2 protocol
timg -pi /path/to/image.png
```

### Raw escape sequence test (no dependencies)

You can test each protocol with raw escape sequences. This sends a tiny 1x1 red
pixel:

**Kitty:**

```bash
printf '\e_Gf=32,s=1,v=1,a=T;/w8AAP8=\e\\'
```

**Sixel (small red block):**

```bash
printf '\ePq"1;1;1;1#0;2;100;0;0#0!6~-!6~-!6~-!6~-!6~-!6~\e\\'
```

## GIF Export with Images

Images automatically appear in exported GIF recordings. When you record a
session that displays images, bmux captures structured image data alongside the
terminal text. During GIF export, images are decoded to pixels and composited
onto the rasterized text frame.

To record and export:

```bash
# Start a recording
bmux recording start --name image-demo

# Display some images in your session...

# Stop and export
bmux recording stop
bmux recording list              # find your recording id/name
bmux recording export --format gif <recording-id-or-name>
```

### Optional auto-export for user-initiated recordings

You can have bmux auto-export a GIF when you run user-initiated recording
stop/cut flows (`bmux --record`, `bmux recording stop`, `bmux recording cut`).

```toml
[recording]
# Auto-export GIF after user-initiated stop/cut.
auto_export = true

# Optional dedicated output directory for auto-exported GIFs.
# Supports ~, $VAR, and ${VAR} interpolation.
# Relative paths resolve from the directory that contains bmux.toml.
# If unset, bmux writes GIFs next to the recording directory.
auto_export_dir = "recordings/gif"

[recording.export]
# Exported pixel size as a percentage of the terminal's logical pixels.
# 100 (the default) exports at 1x even when the recording display was 2x
# (Retina); 200 keeps 2x detail at four times the pixels.
scale_percent = 100
```

GIF exports write only the part of each frame that changed, with exact colours
whenever a frame's changed area has at most 255 colours, and merge frames
that show nothing new. At most two exports run at once; others wait.

Exports run on half the machine's cores, which leaves the others to panes.
`recording.export.threads` sets another number; the GIF is the same for any.

### Video export

With [ffmpeg](https://ffmpeg.org) installed, recordings also export to MP4 and
WebM. One export picks it by the output file's extension or by `--format`:

```bash
bmux recording export <recording-id-or-name> --output demo.mp4
bmux recording export <recording-id-or-name> --format webm --output demo.webm
```

Automatic exports stay GIF until you opt in:

```toml
[recording]
auto_export = true

[recording.export]
# auto (the default: GIF unless the output file's name says otherwise),
# gif, mp4 or webm.
format = "mp4"
```

bmux tries encoders in order and uses the first that encodes a short trial at
the recording's size on this machine: NVENC, VAAPI, VideoToolbox, then
`libsvtav1` and `libx264` (`libvpx-vp9` for WebM) on the CPU. Choose, reorder or
exclude them:

```toml
[recording.export]
# Try only these, in this order: ffmpeg encoder names, or the groups nvenc,
# vaapi, videotoolbox, hardware and software. Empty tries every known encoder.
video_encoders = ["vaapi", "libx264"]
# Never run these, not even to try them out.
video_encoders_exclude = ["nvenc"]
# sharp (the default) keeps coloured text exact where the encoder can;
# compatible plays in every player.
video_quality = "sharp"
```

GPUs that `rendering.exclude_adapters` names (such as `["nvidia"]`) do not
encode either. bmux cannot look up an index or a model without opening the GPU:
an index there turns every hardware encoder off, and a model needs its maker's
word beside it (`rtx 4070`, not `4070`).

`video_encoders_exclude = ["hardware"]` encodes on the CPU only. The encoders
are `av1_nvenc`, `hevc_nvenc`, `h264_nvenc`, `av1_vaapi`, `hevc_vaapi`,
`h264_vaapi`, `vp9_vaapi`, `hevc_videotoolbox`, `h264_videotoolbox`, `libsvtav1`,
`libx264` and `libvpx-vp9`. `vaapi_device` names a render node when the first
one that works is not the one you want, and `ffmpeg` the program to run when it
is not on the server's `PATH`.

`sharp` is lossless with `libx264` and with NVENC's HEVC and H.264. Every other
encoder halves the colour resolution (4:2:0), which softens small coloured
text. Lossless H.264 does not play in Safari or QuickTime; use `compatible`
there.

When no allowed encoder works, bmux writes a GIF beside where the video would
have been, says why in the log, and reports the GIF's path. An encoder that
fails midway fails the export and leaves no partial file. One that hangs in its
trial (a failed GPU can do that) is given up after ten seconds, and its GPU is
not tried again for an hour.

CLI overrides for a single invocation:

```bash
bmux recording stop \
  --recordings-dir /tmp/bmux-recordings \
  --recording-auto-export \
  --recording-auto-export-dir /tmp/bmux-gifs
```

If auto-export cannot run (for example no display track data is present), bmux
still completes the recording command and prints a warning.

Supported decode formats in exports:

- **Sixel**: Full native decode to RGBA pixels
- **Kitty**: Raw RGB/RGBA pixels and PNG-compressed payloads
- **iTerm2**: PNG, JPEG, GIF, and BMP via the `image` crate

## Overlapping images

Images that overlap always lie in the same order: while they are shown live, in frozen
scrollback, after you attach again, in bterm, and in a terminal bmux passes them on to.

- A Kitty image with a higher `z` is over one with a lower `z`. Sixel and iTerm2 images count as
  `z=0`. `z` counts among the images of one pane only.
- Otherwise the later one is on top. For Kitty images that is the image whose data was sent later,
  whenever it is placed; of two placements of one image, the one made later. An image whose data
  is sent again under its id, or a placement made again under its ids, stays where it was. One
  that is deleted with its data and sent again is new.

This differs from the Kitty graphics protocol as it is written, which puts the image with the
lower id below. Kitty itself does not do that: it compares when images were first sent, which we
checked in Kitty 0.49.2 with ids that count down. bmux does what Kitty does, so programs made with
Kitty look the same, and the one rule also fits images of the other protocols, which have no ids.

Not done yet: an image with a negative `z` lies below the other images, but still over the text of
its pane. Kitty shows the text over it.

With Sixel and iTerm2 a picture cannot be changed below another: those over it are sent to your
terminal again. Only the ones that overlap it are, so a video beside or below other images costs
little more than its own pictures. A Kitty terminal keeps the images and is only told their order.

An image that lies wholly under an opaque one is not sent to your terminal, and not decoded for
it, until the other is deleted, moved or replaced by one it shows through. So a program that draws
picture after picture in the same place costs you one picture, not all of them. An image with
transparent pixels hides nothing, and a Sixel or iTerm2 image only another of its protocol with the
same size and place. When a pane is over its limits, hidden images go first, then those scrolled
off the screen, then the oldest.

bterm draws what fits in 256 MB of image textures, and a little more from its atlas. When the
images on screen need more than that, it leaves out the lowest.

## Images over a connection

Your terminal and the bmux server exchange images apart from the text of your panes. The server
says where an image is; your side then fetches the image itself in small pieces, unless it still
has it. What that means for you:

- Large images appear. Before, an image that took more than about 290 KB as PNG was never shown,
  without a message; a screenshot or a photo easily takes more.
- Text and keys go first. A large image over a slow connection takes its time: 1.5 MB takes
  about 10 seconds at 2 Mbit/s. What you type meanwhile shows a little later, by a tenth of a
  second as a rule and at times half a second.
- An image that moves (you scroll, zoom, or change tabs) is not sent again. Your side keeps the
  last 32 MiB of images.
- An image appears when all of it has arrived. If a piece fails or arrives damaged, it is fetched
  again a few times; after that the image is left out.
- If a program replaces its image faster than the connection can carry it (a video, say), you
  see fewer of its pictures, not a growing delay.

Scrollback shows images only while it is frozen (`mode = "frozen"` under
`[behavior.scrollback]`). With the default, `live`, scrolling back shows the text without its
images. Images in frozen scrollback are fetched in the same way: the text is there at once, and
each image follows when it has arrived. What you scroll past is not fetched any further. When an
image cannot be had, you see its text and a message. A server from before this change still sends
a screenful of images whole, and only when they take less than about 290 KB.

### Limits

- With Sixel and iTerm2, a key can wait behind a large image. Each of their images is one escape
  sequence, which your terminal must receive whole before anything else. A large image for a
  Kitty terminal goes there in parts that take a few milliseconds each, with text between them.
  bmux uses Kitty graphics where your terminal has it.
- An image that the edge of a pane cuts off is prepared and sent to your terminal again whenever
  a different part of it shows, for example at each step while you scroll it out of view. That
  is between your side and your terminal: the server does not send it again.

## Compression

Connections to other machines are compressed: everything that is sent, and images once more on
their own where that helps. Connections on the same machine never are, because copying the data
is faster than compressing it.

Both machines read this setting from their own configuration, and each can turn compression off
for the connections between them:

```toml
[behavior.compression]
# false: compress nothing on connections to other machines, whichever side
# opened them.
enabled = true

# How images are compressed on top of that: auto, none, zstd or lz4. auto uses
# zstd when both sides have it. PNG and other images that are compressed
# already are sent as they are.
images = "auto"

# How hard the server tries when it compresses an image with zstd (1-19):
# 1 is fastest, 3 is a good balance, 9 and more save little.
level = 3
```

A running server keeps the settings it started with.

## Image Configuration

```toml
[behavior.images]
# Master switch for image protocol support.
enabled = true

# Maximum image size (bytes). Images larger than this are discarded. For raw
# pixels, that is width x height x 4: about 8 MB for a 1920x1080 picture. A PNG
# counts by its file size here; shown, it may have up to 16 million pixels.
max_image_bytes = 10485760  # 10 MiB

# Maximum images per pane. Oldest images are evicted when exceeded.
max_images_per_pane = 100

# Maximum bytes one pane's images hold together (0 = no limit). The pane's
# oldest images are evicted first.
max_pane_image_bytes = 33554432  # 32 MiB

# Maximum bytes the images of every pane of the server hold together
# (0 = no limit). A pane that would exceed it gives up its own oldest images.
max_total_image_bytes = 268435456  # 256 MiB
```

The server reads these when it starts; a running server keeps the limits it
started with.

## Troubleshooting

### Images not appearing

1. Verify your host terminal supports the image protocol being used. Run the raw escape sequence tests above directly in your terminal (outside bmux) to confirm.
2. Check that `behavior.images.enabled` is `true` (default).
3. Ensure the image is within size limits (`max_image_bytes`).
   A Kitty image over them is refused: the program gets `EFBIG` as its answer,
   if it asked for one. Parts of a larger PNG (a source rectangle) are shown, up
   to 10,000x10,000 pixels in all, as in Kitty.
4. Look for "image not shown" in the client's log: it says why an image was left
   out. In Kitty, Ghostty and WezTerm, which keep 320 MB of pictures for each
   screen, the pictures on screen may take 300 MB together (width x height x 4):
   nine of 3840x2160. Another terminal with Kitty graphics, bmux itself included,
   gets 64 MiB (width x height x 4, plus the file): two of 3840x2160 if their
   files are small, otherwise one. When a new picture needs room, those not on
   screen go first, the longest unseen before the others. If the ones on screen
   do not fit together, the lowest in the stack are left out.

### Images appearing in wrong positions after split/zoom

This is expected during layout transitions. Images are re-fetched from the
server with correct positions on the next render cycle.

### Performance with many large images

- Reduce `max_images_per_pane` or `max_pane_image_bytes` to limit memory usage per pane,
  and `max_total_image_bytes` to bound the whole server.
- Over a slow connection, images from `behavior.compression` are compressed for you; a program
  that sends PNG saves the server the work.
- Consider `behavior.compression.level = 1` for faster compression if the server's CPU is the
  bottleneck.
