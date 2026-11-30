# Colors

Guido provides a simple color system for styling widgets.

## Creating Colors

### RGB (0.0-1.0 range)

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
Color::rgb(0.2, 0.4, 0.8)  // R, G, B values from 0.0 to 1.0
# ;
# }
```

### RGBA with Alpha

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
Color::rgba(0.2, 0.4, 0.8, 0.5)  // 50% transparent
# ;
# }
```

### From 8-bit Values (0-255)

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
Color::from_rgb8(51, 102, 204);       // Same as Color::rgb(0.2, 0.4, 0.8)
Color::from_rgba8(51, 102, 204, 128) // With alpha
# ;
# }
```

### From Hex

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
Color::from_hex(0x3366CC)  // Hex RGB value
# ;
# }
```

### Predefined Colors

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
Color::WHITE;
Color::BLACK;
Color::RED;
Color::GREEN;
Color::BLUE;
Color::YELLOW;
Color::CYAN;
Color::MAGENTA;
Color::GRAY;
Color::TRANSPARENT
# ;
# }
```

## Color Operations

### Lightening and Darkening

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# let color = Color::rgb(0.2, 0.4, 0.8);
let lighter = color.lighter(0.1);  // 10% toward white
let darker = color.darker(0.2);    // 20% toward black
# ;
# }
```

### Mixing

Linear interpolation between two colors, with alpha premultiplied as CSS
interpolates colours: each channel is weighted by how much of it shows.
`Color::TRANSPARENT` is black at no alpha, and mixing with it thins a colour
out rather than darkening it; between two opaque colours it is the plain
channel-by-channel blend. A transition between two colours, and a gradient
between its stops, blend the same way. A spring or an easing that overshoots
is clamped, as CSS clamps: alpha and channels stay within `0.0..=1.0`, so a
bounce past a fade out never darkens what is behind it:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# let color_a = Color::rgb(0.9, 0.2, 0.2);
# let color_b = Color::rgb(0.2, 0.2, 0.9);
let blend = color_a.mix(color_b, 0.5);  // 50/50 blend
let mostly_a = color_a.mix(color_b, 0.2);  // 80% A, 20% B
# ;
# }
```

### Invert

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# let color = Color::rgb(0.2, 0.4, 0.8);
let inverted = color.invert();  // Flip RGB channels
# ;
# }
```

### Grayscale

Convert to perceptual grayscale using Rec. 709 luminance weights:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# let color = Color::rgb(0.2, 0.4, 0.8);
let gray = color.grayscale();
# ;
# }
```

### Luminance

Get the perceived brightness (0.0 = black, 1.0 = white):

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# let color = Color::rgb(0.2, 0.4, 0.8);
let brightness = color.luminance();
# ;
# }
```

### Alpha Manipulation

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# let color = Color::rgb(0.2, 0.4, 0.8);
let semi = color.with_alpha(0.5);      // Set alpha to 0.5
let faded = color.scale_alpha(0.5);    // Halve the current alpha
# ;
# }
```

### Convert to 8-bit

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# let color = Color::rgb(0.2, 0.4, 0.8);
let (r, g, b, a) = color.to_rgba8();  // Each 0-255
# ;
# }
```

## Using Colors with State Layers

Colors integrate with the state layer API for hover effects:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
container()
    .background(Color::rgb(0.2, 0.2, 0.3))
    .when_hovered(|s| s.lighter(0.1))   // Lighten on hover
    .when_pressed(|s| s.darker(0.1))  // Darken on press
# ;
# }
```

Or use explicit colors:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
container()
    .background(Color::rgb(0.3, 0.5, 0.8))
    .when_hovered(|s| s.background(Color::rgb(0.4, 0.6, 0.9)))
    .when_pressed(|s| s.background(Color::rgb(0.2, 0.4, 0.7)))
# ;
# }
```

## Reactive Colors

Colors can be reactive using signals:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
let bg_color = create_signal(Color::rgb(0.2, 0.2, 0.3));

container().background(bg_color)
# ;
# }
```

Or closures:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
let is_active = create_signal(false);

container().background(move || {
    if is_active.get() {
        Color::rgb(0.3, 0.6, 0.4)  // Green when active
    } else {
        Color::rgb(0.2, 0.2, 0.3)  // Gray when inactive
    }
})
# ;
# }
```

## Following the System Theme

Guido ships no palette, so it does not switch one when the desktop goes dark.
What it does provide is the information: `appearance()` is a signal holding the
desktop's preference, and it changes when the user changes it. Your palette is
a memo over that signal:

```rust,no_run
# extern crate guido;
use guido::prelude::*;

fn main() {
    let dark = create_memo(|| appearance().get().color_scheme == ColorScheme::Dark);
    let background = move || {
        if dark.get() {
            Color::rgb(0.08, 0.08, 0.12)
        } else {
            Color::rgb(0.96, 0.96, 0.98)
        }
    };
    let accent = move || {
        appearance()
            .get()
            .accent_color
            .unwrap_or(Color::rgb(0.3, 0.5, 0.8))
    };

    let _ = container()
        .background(background)
        .child(container().background(accent).width(24.0).height(24.0));
}
```

The value comes from the XDG desktop portal, the same source GTK, Qt, SDL and
Flutter read on Linux. An `Appearance` holds four fields:

- `color_scheme`: `Dark`, `Light` or `NoPreference`
- `accent_color`: the colour the user picked, or `None`
- `contrast`: `High` or `NoPreference`
- `reduced_motion`: whether the user asked for less animation

All four stay at their defaults when there is no portal to ask, or when
guido is built without the `appearance` feature, which is on by default.
Your palette should therefore treat `NoPreference` as a real answer. Guido
does not act on `reduced_motion` itself: if you want your animations to
honour it, read the flag where you choose a transition.

### When the First Frame Has to Be Right

`appearance()` starts at the default and changes when the portal answers,
usually a moment after the first frame. Most applications never notice. A
lock screen or a greeter does: it would draw its first frame in the default
scheme and then flip. `App::appearance_timeout` holds the first frame until
the desktop has answered, for at most the time you give it:

```rust,no_run
# extern crate guido;
use guido::prelude::*;
use std::time::Duration;

fn main() {
    App::new()
        .appearance_timeout(Duration::from_millis(200))
        .run(|app| {
            app.add_surface(SurfaceConfig::new(), || text("locked"));
        });
}
```

The desktop is asked as the application starts, so the wait overlaps
connecting to the compositor rather than adding to it. With no portal to ask,
nothing waits, and a portal slower than the timeout is followed when it does
answer.

## Color Tips

### Dark Theme Palette

For dark UIs, use low-saturation colors with subtle variation:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
let background = Color::rgb(0.08, 0.08, 0.12);  // Near black
let surface = Color::rgb(0.12, 0.12, 0.16);     // Slightly lighter
let primary = Color::rgb(0.3, 0.5, 0.8);        // Accent blue
let text = Color::rgb(0.9, 0.9, 0.95);          // Near white
let text_secondary = Color::rgb(0.6, 0.6, 0.7); // Muted text
# ;
# }
```

### Hover States

For hover states, lightening by 5-15% works well:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
# container()
// Subtle hover
.when_hovered(|s| s.lighter(0.05))

// Noticeable hover
.when_hovered(|s| s.lighter(0.1))

// Strong hover
.when_hovered(|s| s.lighter(0.15))
# ;
# }
```

### Transparency

Use alpha for overlays and effects:

```rust
# extern crate guido;
# use guido::prelude::*;
# fn main() {
// Semi-transparent overlay
let overlay = Color::rgba(0.0, 0.0, 0.0, 0.5);

// Or use with_alpha on an existing color
let overlay = Color::BLACK.with_alpha(0.5);

// Ripple color (40% opacity white)
let ripple = Color::WHITE.with_alpha(0.4);
# ;
# }
```
