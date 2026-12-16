# Video

`video()` plays a file where an image would stand. It is behind the `video`
feature, which is off by default, and GStreamer plays it.

## Quick Start

```rust
use guido::prelude::*;

// Silent, playing from the start, back to the start at the end
container()
    .width(fill())
    .height(fill())
    .child(video("./intro.mp4").looped(true).content_fit(ContentFit::Cover))
```

| Property | Default | |
|----------|---------|---|
| `playing` | `true` | Stopped, it shows the frame it stopped on |
| `looped` | `false` | Otherwise it stops on its last frame |
| `muted` | `true` | The audio of one that starts muted is not decoded |
| `volume` | `1.0` | 0 to 1, as amplitude |
| `content_fit` | `Contain` | As an image's — see [IMAGES.md](IMAGES.md) |

All of them take a signal, and so does the path. `Video::handle` gives a `Copy`
`VideoHandle`: `state()`, `position()` and `duration()` are signals, and
`seek()` moves it. `state()` is a `VideoState`, whose `Failed` says why a file
cannot be played.

## How a frame reaches the screen

1. **The player** (`src/video/player.rs`) is a thread for each video, started
   when the widget joins a tree. It owns a `playbin` and waits on one channel
   for what the widget asks and what GStreamer reports. Whatever can block
   blocks that thread. Only the last seek asked for is kept while one is under
   way.
   A pipeline is not closed before it has opened: GStreamer's threads can lock
   each other up if it is. And it is a `playbin` rather than the newer
   `playbin3`, which in GStreamer 1.24 can crash or lock up as it is opened and
   closed.
2. **GStreamer's clock** says when a frame is due, so sound and picture agree.
   The frame, in NV12, is handed over from GStreamer's own thread through a
   signal's writer, which wakes the loop. A frame replaces one not drawn yet,
   and one too late to be seen is dropped.
3. **A loop has no gap.** A looped video is played as a *segment*: its end is
   reported before it has been shown, and the player goes back to the start
   behind it, so the first frame follows the last as any frame follows another.
   A format that cannot do that goes back once it has ended, and waits a moment
   on its last frame.
4. **The widget** (`src/widgets/video.rs`) reads the frame in `paint` and only
   its size in `layout`: a new frame repaints the video's rect and lays out
   nothing.
5. **The video pass** (`src/renderer/video_pass.rs`) writes the two planes into
   textures the stream keeps and converts them into an RGBA one, by the matrix
   and range the file declares and standing up what was stored on its side, as a
   phone stores a portrait clip. It does so once a frame of video: a surface
   repainting around a paused one writes nothing.
6. **The image quad** draws that texture, so clips, corners, transforms,
   opacity and layers hold for a video because they hold for an image.

## What it costs

A frame the GPU decoded is copied once, at 1.5 bytes a pixel, into those
textures: the decoder's surfaces are read and not imported. One decoded in
software is first repacked as NV12 by GStreamer. A clip is decoded by the GPU
only in a format it knows, which for H.264 is 8-bit 4:2:0. What is
kept is 5.5 bytes a pixel of GPU memory for each video, freed on the first frame
after the widget goes.

Every video track of a file is decoded, though one is shown, and every audio
track once it is heard.

A video that starts muted decodes no audio and opens no stream on the sound
server. The price is the first time it is unmuted: the pipeline is built again,
and the picture holds still for a moment while it gets back to where it was.
After that it can be muted and unmuted freely: its audio goes on being decoded,
and its stream stays open.

## What it needs

To build: GStreamer's development files and those of its base plugins. To play:
the plugins that read the file — `gst-plugins-good` for MP4, Matroska and WebM,
and `gst-plugin-va` or `gst-libav` to decode H.264. GStreamer picks the decoder,
and a hardware one first.

## Testing

`tests/video_frames.rs` and the two `a_video_*` goldens write their own NV12
frames through `guido::testing::video_frames`, so they need no decoder. The
player's tests encode their own clips with GStreamer's base and good plugins.
Hardware decoding, and sound against picture, are checked by hand:

```bash
cargo run --example video_example --features video -- clip.mp4

# The longest wait between two frames, within a turn of the loop and between two
GUIDO_VIDEO_CLIP=$PWD/clip.mp4 cargo test --all-features --lib longest_wait -- --ignored --nocapture
```
