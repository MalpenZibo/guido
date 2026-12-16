# Video

`video()` plays a file where an image would stand. It is behind a feature, which
an application that plays no video leaves off:

```bash
cargo add guido --features video
```

It needs [GStreamer](../getting-started/installation.md#video), to build and to
run.

## Playing a File

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
container()
    .width(fill())
    .height(fill())
    .child(video("./intro.mp4").looped(true).content_fit(ContentFit::Cover))
# ;
# }
```

Left alone a video is silent, starts at once, and stops on its last frame. The
container gives it its size, as it does an [image's](images.md), and
`content_fit` says how the frames fill it. Rounded corners, opacity and
transforms on the container around it apply to it too.

The GPU decodes a clip only in a format it knows, and anything else costs the
processor a good deal more. 8-bit 4:2:0 H.264 is the safe choice:

```bash
ffmpeg -i original.mov -c:v libx264 -pix_fmt yuv420p intro.mp4
```

## Controlling It

`playing`, `looped`, `muted` and `volume` all take a signal:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
let playing = create_signal(true);
let muted = create_signal(true);

container()
    .on_click(move || playing.update(|p| *p = !*p))
    .child(video("./intro.mp4").playing(playing).muted(muted).volume(0.8))
# ;
# }
```

A looped video goes from its last frame to its first without a pause. One that
starts muted decodes no sound, so the first time it is unmuted the picture holds
still for a moment.

Started again after its end, a video starts over. Hiding one does not stop it:
set `playing` as you hide it.

## Following and Seeking

`handle()` returns a `VideoHandle`, which can be copied into any closure. Take it
before giving the video to its container:

```rust
# extern crate guido;
# use guido::prelude::*;
# use std::time::Duration;
# fn main() {
let clip = video("./intro.mp4");
let handle = clip.handle();
let (state, position) = (handle.state(), handle.position());

container()
    .layout(Flex::column())
    .child(clip)
    .child(text(move || match state.get() {
        VideoState::Failed(why) => format!("Cannot play it: {why}"),
        _ => format!("{}s", position.get().as_secs()),
    }))
    .child(
        container()
            .on_click(move || handle.seek(Duration::from_secs(10)))
            .child(text("Skip the titles")),
    )
# ;
# }
```

`duration()` is `None` until the file is open. `state()` is `Loading`, `Playing`,
`Paused`, `Ended` or `Failed` — a file that is not there, or that no installed
plugin can read, shows nothing and is `Failed`.

## Fading One In

A video has no frame to show while it is `Loading`:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
let clip = video("./intro.mp4");
let state = clip.handle().state();

container()
    .opacity(
        (move || if state.get() == VideoState::Loading { 0.0 } else { 1.0 })
            .transition(300.0),
    )
    .child(clip)
# ;
# }
```
