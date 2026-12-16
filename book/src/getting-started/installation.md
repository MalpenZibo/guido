# Installation

This guide walks you through setting up Guido for development.

## System Requirements

### Wayland Compositor

Guido requires a Wayland compositor with layer shell protocol support. Compatible compositors include:

- **Sway** - i3-compatible Wayland compositor
- **Hyprland** - Dynamic tiling Wayland compositor
- **niri** - Scrollable-tiling Wayland compositor
- **KDE Plasma** - KWin supports layer shell
- **river** - Dynamic tiling Wayland compositor
- **labwc** and **wayfire** - Stacking Wayland compositors

GNOME's Mutter does not implement layer shell.

> **Note:** X11 is not supported. Guido is designed specifically for Wayland layer shell applications.

### System Dependencies

Install the required development libraries for your distribution:

**Arch Linux:**
```bash
sudo pacman -S wayland wayland-protocols libxkbcommon
```

**Debian/Ubuntu:**
```bash
sudo apt install libwayland-dev libxkbcommon-dev
```

**Fedora:**
```bash
sudo dnf install wayland-devel libxkbcommon-devel
```

#### Video

Only for the [`video`](../building-ui/video.md) feature, which is off by default.
These are GStreamer's development files and plugins for the usual formats:

**Arch Linux:**
```bash
sudo pacman -S gstreamer gst-plugins-base gst-plugins-good gst-libav gst-plugin-va
```

**Debian/Ubuntu:**
```bash
sudo apt install libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
    gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav
```

**Fedora:**
```bash
sudo dnf install gstreamer1-devel gstreamer1-plugins-base-devel \
    gstreamer1-plugins-good gstreamer1-plugins-bad-free gstreamer1-plugin-libav
```

An application that plays video needs the plugins wherever it runs, not only
where it is built.

## Adding Guido to Your Project

### New Project

Create a new Rust project and add Guido:

```bash
cargo new my-app
cd my-app
cargo add guido
```

### Existing Project

From the project's directory, which adds the latest release to `Cargo.toml`:

```bash
cargo add guido
```

## Verifying Installation

Create a minimal test application to verify everything works:

```rust,no_run
# extern crate guido;
// src/main.rs
use guido::prelude::*;

fn main() {
    App::new().run(|app| {
        app.add_surface(
            SurfaceConfig::new()
                .width(200)
                .height(100)
                .background_color(Color::rgb(0.1, 0.1, 0.15)),
            || {
                container()
                    .padding(20.0)
                    .background(Color::rgb(0.2, 0.3, 0.4))
                    .child(container().child(text("Hello, Guido!").color(Color::WHITE)))
            },
        );
    });
}
```

Run the application:

```bash
cargo run
```

If you see a small window with "Hello, Guido!" text, the installation is successful.

## Troubleshooting

### "No Wayland display" Error

Ensure you're running in a Wayland session, not X11:
```bash
echo $XDG_SESSION_TYPE  # Should output "wayland"
```

### Compositor Doesn't Support Layer Shell

Some Wayland compositors (like GNOME's Mutter) don't support the layer shell protocol. Use a compatible compositor listed above.

### Missing Libraries

If you get linker errors about missing libraries, ensure the system dependencies are installed. The error messages usually indicate which library is missing.

## Next Steps

Now that Guido is installed, continue to the [Hello World](hello-world.md) tutorial to build your first application.
