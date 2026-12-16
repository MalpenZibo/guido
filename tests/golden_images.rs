//! Pixel goldens: the render path end to end, on a real GPU, with no
//! compositor anywhere.
//!
//! `render_snapshots.rs` stops at the render tree — it says what would be
//! drawn and where. Everything after that point (the SDF shaders, corner
//! curvature, border and shadow rasterization, gradients, clipping, the
//! backdrop blur passes, HiDPI scaling) has no oracle but a human looking at
//! a screenshot. These tests give it one: each scenario is laid out, painted,
//! flattened and rendered into a texture this test owns, read back, and
//! compared pixel by pixel against a committed PNG.
//!
//! **The font is part of the golden too.** Text metrics depend on the fonts
//! installed on the machine, which is why the render-tree snapshots leave text
//! out entirely. These do not: a font is vendored under `tests/assets/` and
//! registered before any renderer exists, and every scenario that draws text
//! names it. Nothing here can reach a system font, so nothing here depends on
//! which machine it ran on.
//!
//! That matters because transformed text takes a path of its own — rasterised
//! to a texture and drawn as a quad rather than handed to glyphon — and until
//! there was a font, no golden had put a single glyph through it.
//!
//! **The rasterizer is part of the golden.** Two GPUs do not antialias an
//! edge identically, so a golden blessed on a desktop GPU cannot be verified
//! in CI. The reference is lavapipe, Mesa's software Vulkan implementation —
//! the same one wgpu itself tests against. Install it (`vulkan-swrast` on
//! Arch, `mesa-vulkan-drivers` on Debian/Ubuntu) and point the loader at it:
//!
//! ```sh
//! export VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.x86_64.json
//! cargo test --test golden_images
//! ```
//!
//! Its *version* is not, and cannot be: `ubuntu-latest` installs whatever Mesa
//! its archive holds that day, and no runner label pins a package version. Two
//! versions of lavapipe agree exactly on the shapes and disagree slightly on
//! glyph antialiasing — measured between LLVM 20.1.2 on the runner and LLVM
//! 22.1.8 on a developer's machine, the whole disagreement across a text
//! scenario was four pixels of seventy-nine thousand, three units of 255 each.
//! `TOLERANCE` is set to absorb that and nothing larger.
//!
//! If the drift ever grows past it, the answer is to pin the rasterizer for
//! real — a container running the goldens with one fixed Mesa, in CI and on
//! developer machines alike — and not to widen the tolerance again. Widening it
//! twice is how a threshold stops meaning anything.
//!
//! On any other adapter — no Vulkan at all, or a desktop GPU — these skip
//! rather than fail. A golden holds only against the rasterizer it was blessed
//! on, so running it elsewhere reports a few dozen moved pixels on every
//! scenario, every time, and none of them is a regression. Skipping is what
//! lets `cargo test` on a developer's machine still mean something. CI sets
//! `GUIDO_GOLDEN_REQUIRED=1` in the one job that must not skip, where a skip is
//! a failure — a skipped test that reports green is worth less than no test.
//!
//! **Creating a reference is not rewriting one.** A scenario with no picture
//! needs one, and making it is ordinary work:
//!
//! ```sh
//! UPDATE_GOLDEN=1 cargo test --test golden_images
//! ```
//!
//! Pointed at a reference that already exists, it declines and lets the
//! comparison run instead — because rewriting a picture that disagrees with the
//! code makes a failing test pass without changing anything back. That is
//! `REBLESS_GOLDEN=1`, and the rule both harnesses read is `common::blessing`;
//! a hook refuses it, and CI refuses a pull request that
//! rewrites a reference without the `golden-update` label. So it is always
//! somebody's decision, taken with the diff in front of them. On failure the
//! three images (expected, actual, and a map of what moved) are written to
//! `target/golden-failures/` and uploaded as a CI artifact.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

mod common;

use guido::layout::Constraints;
use guido::prelude::*;
use guido::renderer::{Fill, FillRule, Join, Path as VectorPath, Stroke};
use guido::renderer::{FlattenScratch, GpuContext, RenderNode, Renderer, flatten_root_into};
use guido::tree::Tree;
use guido::widgets::Widget;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// Non-sRGB 8-bit RGBA: the same family of format the Wayland surface picks,
/// so what is read back here is what the compositor would have been handed.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Vendored so the goldens do not depend on what a machine happens to have
/// installed: DejaVu Sans Mono, under the licence beside it. Registered per
/// test thread, because the registry is thread-local and each test builds its
/// own renderer.
const FONT: &[u8] = include_bytes!("assets/DejaVuSansMono.ttf");
const FONT_FAMILY: &str = "DejaVu Sans Mono";

/// Per-channel difference below which two pixels are the same pixel.
///
/// Two was enough while every scenario drew shapes: on one rasterizer the
/// expected difference is zero, and two absorbed the last of the floating-point
/// noise. Glyphs are not shapes — their antialiasing is where two versions of
/// lavapipe legitimately disagree, by three units on four pixels of a text
/// scenario, while the shapes stayed identical to the last bit.
///
/// So four, which is a recalibration against evidence the original number was
/// not chosen with, and not a way past a failure: a regression moves geometry,
/// and geometry moves a pixel by tens or hundreds. Four is still far below
/// anything a person can see.
const TOLERANCE: u8 = 4;

/// One device for the whole test binary: creating it costs more than every
/// scenario put together.
fn ctx() -> Option<&'static GpuContext> {
    static CTX: OnceLock<Option<GpuContext>> = OnceLock::new();
    CTX.get_or_init(|| {
        let _ = env_logger::builder().is_test(true).try_init();
        GpuContext::try_new()
    })
    .as_ref()
}

fn is_software_rasterizer(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("llvmpipe") || name.contains("lavapipe") || name.contains("swiftshader")
}

/// An image as it comes off the GPU: tightly packed RGBA8, no padding.
struct Pixels {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// Lay out, paint, flatten and render `widget` into a texture, and read it
/// back. `logical` is the viewport in logical pixels, the unit layout speaks;
/// `scale` is the HiDPI factor, so the texture is `logical * scale`.
fn render_pixels(
    ctx: &GpuContext,
    renderer: &mut Renderer,
    widget: impl Widget + 'static,
    logical: (f32, f32),
    scale: f32,
    clear: Color,
) -> Pixels {
    let (logical_width, logical_height) = logical;
    // The rule `surface::buffer_size` applies to a Wayland buffer, spelled
    // again rather than called: that one is `pub(crate)` and takes a logical
    // size in whole pixels, and a scenario names its viewport in the `f32`
    // layout speaks. Both round halfway away from zero, which is what a
    // scenario at a fractional scale depends on.
    let width = (logical_width * scale).round() as u32;
    let height = (logical_height * scale).round() as u32;

    // Layout and paint: the same two passes `render_snapshots` runs, and
    // neither needs a compositor or a GPU.
    let mut tree = Tree::new();
    let root = tree.register(Box::new(widget));
    tree.with_widget_mut(root, |w, id, t| w.register_children(t, id));
    tree.layout_widget(
        root,
        Constraints::new(0.0, 0.0, logical_width, logical_height),
    );

    let mut node = RenderNode::new(root.as_u64());
    tree.paint_widget(root, &mut node, scale);

    let mut commands = Vec::new();
    let mut layers = Vec::new();
    let mut scratch = FlattenScratch::default();
    let _ = flatten_root_into(&node, scale, &mut commands, &mut layers, &mut scratch);
    let frame = scratch.frame(&commands, &layers);

    let device = ctx.device.clone();
    let queue = ctx.queue.clone();

    let extent = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("golden target"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    renderer.set_screen_size(width as f32, height as f32);
    renderer.set_scale_factor(scale);
    // A large SVG asks the worker for its raster on the frame that first draws
    // it, and is drawn on the next. The picture is the first frame that asked
    // for nothing. Waiting for the worker is `testing`'s, so without it a
    // scenario of a large SVG does not exist — see the two that say so.
    #[cfg(feature = "testing")]
    {
        let mut started = guido::testing::finish_image_decodes();
        loop {
            renderer.render_to_view(&view, width, height, &frame, clear);
            let now = guido::testing::finish_image_decodes();
            if now == started {
                break;
            }
            started = now;
        }
    }
    #[cfg(not(feature = "testing"))]
    renderer.render_to_view(&view, width, height, &frame, clear);

    // Readback. Rows in a mapped buffer are padded to 256 bytes; the copy is
    // made against the padded stride and unpadded on the way out.
    let unpadded = width * 4;
    let padded = unpadded.div_ceil(256) * 256;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("golden readback"),
        size: u64::from(padded) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("golden readback encoder"),
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
        },
        extent,
    );
    queue.submit(std::iter::once(encoder.finish()));

    let slice = buffer.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = tx.send(result);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("the GPU never finished the readback");
    rx.recv()
        .expect("the map callback never fired")
        .expect("the readback buffer would not map");

    let mapped = slice
        .get_mapped_range()
        .expect("the readback buffer was just mapped whole");
    let mut data = Vec::with_capacity((unpadded * height) as usize);
    for row in 0..height {
        let start = (row * padded) as usize;
        data.extend_from_slice(&mapped[start..start + unpadded as usize]);
    }
    drop(mapped);
    buffer.unmap();

    Pixels {
        width,
        height,
        data,
    }
}

// ---------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------

fn golden_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.png"))
}

fn failures_dir() -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join("golden-failures")
}

fn write_png(path: &Path, pixels: &Pixels) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create output directory");
    }
    ::image::RgbaImage::from_raw(pixels.width, pixels.height, pixels.data.clone())
        .expect("pixel buffer does not match its own dimensions")
        .save(path)
        .unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
}

/// Where the two images disagree, in magenta over a dimmed copy of what was
/// rendered — so the map reads as "here, on this frame", not as noise.
fn diff_image(expected: &Pixels, actual: &Pixels) -> Pixels {
    let (width, height) = (actual.width as i32, actual.height as i32);

    let changed: Vec<bool> = expected
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.data.as_chunks::<4>().0.iter())
        .map(|(e, a)| (0..4).any(|c| e[c].abs_diff(a[c]) > TOLERANCE))
        .collect();

    // Dilated by a pixel: thirty pixels moved on an antialiased edge are
    // invisible at natural size, and a picture nobody can read is not a signal.
    let near = |x: i32, y: i32| {
        (-1..=1).any(|dy| {
            (-1..=1).any(|dx| {
                let (nx, ny) = (x + dx, y + dy);
                nx >= 0
                    && ny >= 0
                    && nx < width
                    && ny < height
                    && changed[(ny * width + nx) as usize]
            })
        })
    };

    let mut data = Vec::with_capacity(actual.data.len());
    for y in 0..height {
        for x in 0..width {
            if near(x, y) {
                data.extend_from_slice(&[255, 0, 255, 255]);
            } else {
                let a = &actual.data[((y * width + x) * 4) as usize..][..4];
                let dim = ((u16::from(a[0]) + u16::from(a[1]) + u16::from(a[2])) / 9 + 24) as u8;
                data.extend_from_slice(&[dim, dim, dim, 255]);
            }
        }
    }

    Pixels {
        width: actual.width,
        height: actual.height,
        data,
    }
}

/// The one assertion every scenario ends in.
fn assert_golden(name: &str, adapter: &str, actual: Pixels) {
    let path = golden_path(name);

    let blessing = common::blessing_from_env("GOLDEN", path.exists());
    if common::write_if_blessed(&path, blessing, || {
        assert!(
            is_software_rasterizer(adapter)
                || std::env::var_os("GUIDO_GOLDEN_ANY_ADAPTER").is_some(),
            "refusing to bless `{name}` on `{adapter}`.\n\
             Goldens are compared against lavapipe in CI, and no two rasterizers \
             antialias an edge the same way, so a golden blessed here would fail \
             there for reasons that have nothing to do with the change.\n\
             Install lavapipe and re-run under the same variable, on lavapipe:\n  \
             VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.x86_64.json"
        );
        write_png(&path, &actual);
        eprintln!("blessed {name} ({adapter})");
    }) {
        return;
    }

    let expected = ::image::open(&path)
        .unwrap_or_else(|_| {
            panic!(
                "missing golden `{name}`. Create it with:\n  \
                 UPDATE_GOLDEN=1 cargo test --test golden_images"
            )
        })
        .to_rgba8();

    let expected = Pixels {
        width: expected.width(),
        height: expected.height(),
        data: expected.into_raw(),
    };

    assert_eq!(
        (expected.width, expected.height),
        (actual.width, actual.height),
        "golden `{name}` is {}x{} but the scenario rendered {}x{}",
        expected.width,
        expected.height,
        actual.width,
        actual.height
    );

    if let Some(report) = differences(name, &expected, &actual) {
        panic!(
            "`{name}` renders differently: {report}, on adapter `{adapter}`.\n\
             If the change is intended, re-bless on lavapipe with \
             REBLESS_GOLDEN=1 and put the diff in the pull request — that diff \
             is the review."
        );
    }
}

/// How two renders differ beyond `TOLERANCE`, or `None` if they do not — with
/// the three images written to `target/golden-failures/` when they do.
///
/// The report is what somebody reads at 3am, or what an agent reads instead of
/// guessing: how much moved, by how much, and where.
fn differences(name: &str, expected: &Pixels, actual: &Pixels) -> Option<String> {
    let mut changed = 0usize;
    let mut worst = 0u8;
    let mut first = Vec::new();
    for (index, (e, a)) in expected
        .data
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.data.as_chunks::<4>().0.iter())
        .enumerate()
    {
        let delta = (0..4).map(|c| e[c].abs_diff(a[c])).max().unwrap_or(0);
        if delta > TOLERANCE {
            changed += 1;
            worst = worst.max(delta);
            if first.len() < 6 {
                let (x, y) = (index as u32 % actual.width, index as u32 / actual.width);
                first.push(format!(
                    "({x},{y}) expected rgba{:?} got rgba{:?}",
                    (e[0], e[1], e[2], e[3]),
                    (a[0], a[1], a[2], a[3])
                ));
            }
        }
    }
    if changed == 0 {
        return None;
    }

    let dir = failures_dir();
    write_png(&dir.join(format!("{name}.expected.png")), expected);
    write_png(&dir.join(format!("{name}.actual.png")), actual);
    write_png(
        &dir.join(format!("{name}.diff.png")),
        &diff_image(expected, actual),
    );

    let total = (actual.width * actual.height) as f64;
    Some(format!(
        "{changed} of {total:.0} pixels ({:.3}%), worst channel delta {worst}\n\
         {}\n\
         Images written to {}",
        100.0 * changed as f64 / total,
        first.join("\n"),
        dir.display()
    ))
}

/// Render one scenario and hold it against its golden.
fn golden(
    name: &str,
    logical: (f32, f32),
    scale: f32,
    clear: Color,
    widget: impl Widget + 'static,
) {
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let pixels = render_with_own_renderer(ctx, widget, logical, scale, clear);
    assert_golden(name, adapter, pixels);
}

/// The device a golden may be drawn on, and its adapter's name — or `None`,
/// having said why, where the scenario has to skip.
fn rasterizer(name: &str) -> Option<(&'static GpuContext, &'static str)> {
    let required = std::env::var_os("GUIDO_GOLDEN_REQUIRED").is_some();

    let Some(ctx) = ctx() else {
        assert!(
            !required,
            "`{name}` needs a Vulkan adapter and found none, and \
             GUIDO_GOLDEN_REQUIRED is set. In CI this means lavapipe is not \
             installed, or VK_ICD_FILENAMES does not point at it."
        );
        eprintln!("skipping golden `{name}`: no Vulkan adapter on this machine");
        return None;
    };

    // A golden holds only against the rasterizer it was blessed on, so running
    // it on anything else produces a failure that is not a regression — a few
    // dozen pixels on the corner tangents, every time, for every scenario. On
    // another adapter it skips instead, which is what makes `cargo test` on a
    // machine with a GPU mean something. The job that must not skip says so.
    let adapter = ctx.adapter_info.name.as_str();
    if !is_software_rasterizer(adapter) && std::env::var_os("GUIDO_GOLDEN_ANY_ADAPTER").is_none() {
        assert!(
            !required,
            "`{name}` ran on `{adapter}`, and GUIDO_GOLDEN_REQUIRED is set. The \
             goldens are blessed against lavapipe; point VK_ICD_FILENAMES at it."
        );
        eprintln!(
            "skipping golden `{name}`: `{adapter}` is not the rasterizer these \
             were blessed on. Point VK_ICD_FILENAMES at lavapipe to run them."
        );
        return None;
    }
    Some((ctx, adapter))
}

/// One scenario's pixels, from a renderer made for it and dropped after.
fn render_with_own_renderer(
    ctx: &GpuContext,
    widget: impl Widget + 'static,
    logical: (f32, f32),
    scale: f32,
    clear: Color,
) -> Pixels {
    // The font registry is thread-local and is read once, when a font system
    // is first built. So it is filled on this thread, before the renderer that
    // will read it exists. Registering the same bytes twice costs nothing.
    guido::load_font(FONT.to_vec());

    // A renderer per test, and dropped before the test returns. It caches
    // with `Rc` — the library it belongs to draws from one thread — so it
    // cannot be shared between test threads, and keeping one per thread in a
    // `thread_local` drops it during TLS teardown, where the state its own
    // drop reaches has already been torn down. The device it draws with is
    // still the shared one, which is the part that costs.
    let mut renderer = Renderer::new(ctx.device.clone(), ctx.queue.clone(), FORMAT);
    let pixels = render_pixels(ctx, &mut renderer, widget, logical, scale, clear);
    drop(renderer);
    pixels
}

const BACKDROP: Color = Color::rgb(0.08, 0.08, 0.10);

fn box_of(w: f32, h: f32) -> Container {
    container().width(w).height(h)
}

fn swatch(w: f32, h: f32, c: Color) -> Container {
    box_of(w, h).background(c)
}

/// A backdrop with nowhere to hide: two colours far enough apart that a blur
/// of them is neither, so what the effect reached is legible at a glance.
///
/// Shared by every backdrop scenario, so the frost a container cuts and the
/// frost a text cuts are judged against the same picture.
fn stripes(width: f32, count: usize, bar: f32) -> Container {
    let bars: Vec<AnyWidget> = (0..count)
        .map(|i| {
            let colour = if i % 2 == 0 {
                Color::rgb(0.85, 0.35, 0.30)
            } else {
                Color::rgb(0.15, 0.45, 0.85)
            };
            swatch(width, bar, colour).into_any()
        })
        .collect();
    container()
        .width(width)
        .height(fill())
        .layout(Flex::column())
        .children(bars)
}

/// Always the vendored family, never whatever the machine happens to have.
fn label(content: &str, size: f32) -> Text {
    text(content)
        .font_family(FontFamily::name(FONT_FAMILY))
        .font_size(size)
        .color(Color::WHITE)
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

/// The five corner curvatures, at a radius large enough that the shape of the
/// curve — not just its extent — is on the pixels. This is the SDF the whole
/// shape pipeline is built on.
#[test]
fn corner_curvature_family() {
    let base = |c: Color| swatch(90.0, 90.0, c).corners(28.0);
    let blue = Color::rgb(0.30, 0.55, 0.95);

    let view = container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::row().spacing(16.0))
        .child(base(blue))
        .child(base(blue).corners(Corners::squircle(28.0)))
        .child(base(blue).corners(Corners::bevel(28.0)))
        .child(base(blue).corners(Corners::scoop(28.0)))
        .child(base(blue).corners(Corners::superellipse(28.0, 1.5)));

    golden(
        "corner_curvature_family",
        (570.0, 122.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// The curvatures above the ledge where the norm used to overflow.
///
/// `superellipse_length` raises each offset to `n = 2^k` before taking the
/// root. A 28-pixel offset at `k = 5` is `28^32`, about `10^46`, and `f32`
/// stops at `3.4 × 10^38` — so the sum was `inf` whatever the other offset
/// held, and the distance was `inf` for every fragment the corner box
/// reaches, the straight sides included.
///
/// What that drew is not a missing corner. `inf` reaches `fwidth`, and on
/// lavapipe the antialiasing collapses: the three high-k swatches came out as
/// hard-edged squares a pixel wider all round, which is why this golden's
/// difference against the unfixed shader is a one-pixel outline about each of
/// them rather than four bites. Undefined is undefined and another adapter
/// may do something else — what this golden pins is that on the one the
/// project blesses against, the picture is the curve and not an artefact.
///
/// `Corners::superellipse` is public and takes any `f32`, so this range is
/// reachable by anybody who asks for it, and by any transition whose endpoint
/// is in it. The curve here is barely distinguishable from a square corner —
/// that is what a superellipse *is* as `n` grows — and drawing very nearly a
/// square, antialiased, is the correct answer.
#[test]
fn corners_above_the_overflow_ledge() {
    let base = |k: f32| {
        swatch(90.0, 90.0, Color::rgb(0.30, 0.55, 0.95)).corners(Corners::superellipse(28.0, k))
    };

    let view = container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::row().spacing(16.0))
        .child(base(3.0))
        .child(base(4.0))
        .child(base(5.0))
        .child(base(6.0))
        .child(base(8.0));

    golden(
        "corners_above_the_overflow_ledge",
        (570.0, 122.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Borders at the widths where the SDF is easiest to get wrong — one pixel,
/// and wide enough to meet itself around a tight corner — over gradients, so
/// the fill and the stroke are on the same pixels.
#[test]
fn borders_and_gradients() {
    let card = |w: f32, radius: f32| {
        box_of(120.0, 80.0)
            .corners(radius)
            .border(w, Color::rgb(0.95, 0.85, 0.35))
            .gradient(LinearGradient::vertical(
                Color::rgb(0.20, 0.35, 0.75),
                Color::rgb(0.75, 0.20, 0.45),
            ))
    };

    let view = container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::column().spacing(16.0))
        .child(
            container()
                .layout(Flex::row().spacing(16.0))
                .child(card(1.0, 0.0))
                .child(card(3.0, 12.0))
                .child(card(10.0, 30.0)),
        )
        .child(
            container()
                .layout(Flex::row().spacing(16.0))
                .child(
                    box_of(120.0, 80.0)
                        .corners(12.0)
                        .gradient(LinearGradient::horizontal(
                            Color::rgb(0.10, 0.60, 0.50),
                            Color::rgb(0.90, 0.90, 0.20),
                        )),
                )
                .child(
                    box_of(120.0, 80.0)
                        .corners(Corners::squircle(24.0))
                        .gradient(LinearGradient::diagonal(
                            Color::rgb(0.90, 0.30, 0.10),
                            Color::rgb(0.10, 0.10, 0.60),
                        ))
                        .border(2.0, Color::WHITE),
                ),
        );

    golden("borders_and_gradients", (440.0, 224.0), 1.0, BACKDROP, view);
}

/// A gradient from `TRANSPARENT` keeps the colour it fades to, as CSS
/// gradients do: the stops are mixed with alpha premultiplied, so halfway to
/// red over white is a pale red. Mixed channel by channel it is half of black
/// and half of red at half alpha — over white, a dull pink darker than both
/// ends.
#[test]
fn a_gradient_from_transparent_keeps_its_colour() {
    const NAME: &str = "a_gradient_from_transparent_keeps_its_colour";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let view = container().background(Color::WHITE).child(
        box_of(200.0, 20.0).gradient(LinearGradient::horizontal(Color::TRANSPARENT, Color::RED)),
    );
    let pixels = render_with_own_renderer(ctx, view, (200.0, 20.0), 1.0, Color::WHITE);
    let at = |x: u32| {
        let i = ((10 * pixels.width + x) * 4) as usize;
        (pixels.data[i], pixels.data[i + 1])
    };
    for x in [20, 100, 180] {
        let (red, green) = at(x);
        assert!(
            red >= 255 - TOLERANCE,
            "at x={x} the red is all there, and less of the white: red {red}, green {green}"
        );
    }
    let (_, green) = at(100);
    assert!(
        green.abs_diff(128) <= TOLERANCE,
        "halfway, half the white shows: green {green}"
    );
}

/// A ladder of shadows. Shadows are the one thing in the pipeline that draws
/// outside the widget's own box, so a golden catches both the falloff and the
/// quad expansion that has to make room for it.
#[test]
fn shadow_ladder() {
    let view = container()
        .background(Color::rgb(0.92, 0.92, 0.94))
        .padding(24.0)
        .layout(Flex::row().spacing(24.0))
        .children(
            common::LADDER[..5]
                .iter()
                .map(|&step| swatch(70.0, 70.0, Color::WHITE).corners(10.0).shadow(step)),
        );

    golden(
        "shadow_ladder",
        (494.0, 118.0),
        1.0,
        Color::rgb(0.92, 0.92, 0.94),
        view,
    );
}

/// A shadow never shrinks the shape that casts it.
///
/// The vertex shader grows a shape's quad by its shadow on each side, and a
/// negative spread larger than the rest of that side's growth used to make it
/// shrink instead, so the shape's own fill was not drawn there. No reference
/// image: every pixel inside the box has to be the box.
#[test]
fn a_shadow_never_shrinks_the_shape_that_casts_it() {
    const NAME: &str = "a_shadow_never_shrinks_the_shape_that_casts_it";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let light = Color::rgb(0.92, 0.92, 0.94);
    let render = |shadow: Shadow| {
        let view = container()
            .background(light)
            .padding(40.0)
            .child(swatch(40.0, 40.0, Color::RED).shadow(shadow));
        render_with_own_renderer(ctx, view, (120.0, 120.0), 1.0, light)
    };
    let at = |pixels: &Pixels, x: u32, y: u32| {
        let i = ((y * pixels.width + x) * 4) as usize;
        [pixels.data[i], pixels.data[i + 1], pixels.data[i + 2]]
    };
    // The box as it is drawn with no shadow at all.
    let bare = render(Shadow::none());
    for (what, shadow, shows_at) in [
        // Pulled in on top only: 3·2 − 8 is below zero there. Still cast
        // below the box, where the offset carries it past the bottom edge.
        (
            "an offset tight shadow",
            Shadow::new((0.0, 8.0), 2.0, -6.0, Color::rgba(0.0, 0.0, 0.0, 0.6)),
            Some((60, 81)),
        ),
        // Pulled in on every side, by 3·0.5 − 5. Its blur is not zero, which
        // would leave the shader's smoothstep with equal edges, undefined in
        // WGSL. It lies wholly inside the box, so nothing of it shows.
        (
            "a near-hard inset shadow",
            Shadow::new((0.0, 0.0), 0.5, -5.0, Color::rgba(0.0, 0.0, 0.0, 0.6)),
            None,
        ),
    ] {
        let pixels = render(shadow);
        if let Some((x, y)) = shows_at {
            let (drawn, background) = (at(&pixels, x, y), at(&bare, x, y));
            assert!(
                background[0].saturating_sub(drawn[0]) > 20,
                "with {what}, the shadow is not drawn below the box at ({x}, {y}): \
                 {drawn:?} against {background:?}"
            );
        }
        // The whole box, but for its bottom row when the shadow is cast below
        // it: that edge is antialiased over the shadow, not over the
        // background. No shadow reaches the other three edges.
        let bottom = if shows_at.is_some() { 79 } else { 80 };
        for y in 40..bottom {
            for x in 40..80 {
                let (drawn, expected) = (at(&pixels, x, y), at(&bare, x, y));
                let off = (0..3)
                    .map(|c| drawn[c].abs_diff(expected[c]))
                    .max()
                    .unwrap_or(0);
                assert!(
                    off <= TOLERANCE,
                    "with {what}, the box is not drawn at ({x}, {y}): {drawn:?} where it \
                     is {expected:?} with no shadow"
                );
            }
        }
    }
}

/// The three degrees of freedom the elevation table could not reach: a shadow
/// thrown sideways, a coloured one, and one with spread.
///
/// `elevation` wrote `(0.0, offset_y)`, a spread of `0.0` and black at the
/// alpha its level was paired with, so no golden that existed before `shadow`
/// could show any of these — which is why this is a new reference rather than a
/// moved one.
#[test]
fn shadow_variations() {
    let sideways = Shadow::new((16.0, 0.0), 8.0, 0.0, Color::rgba(0.0, 0.0, 0.0, 0.35));
    let coloured = Shadow::new((0.0, 6.0), 12.0, 0.0, Color::rgba(0.85, 0.1, 0.2, 0.55));
    let spread = Shadow::new((0.0, 0.0), 6.0, 8.0, Color::rgba(0.1, 0.2, 0.8, 0.45));

    let view = container()
        .background(Color::rgb(0.92, 0.92, 0.94))
        .padding(30.0)
        .layout(Flex::row().spacing(30.0))
        .children([sideways, coloured, spread].map(|shadow| {
            swatch(70.0, 70.0, Color::WHITE)
                .corners(10.0)
                .shadow(shadow)
        }));

    golden(
        "shadow_variations",
        (350.0, 130.0),
        1.0,
        Color::rgb(0.92, 0.92, 0.94),
        view,
    );
}

/// The side of a card in `translucent_cards`, and how far apart they stand.
const TRANSLUCENT_CARD: (f32, f32) = (80.0, 90.0);
const TRANSLUCENT_STEP: f32 = 110.0;
const TRANSLUCENT_PADDING: f32 = 30.0;
const TRANSLUCENT_SIZE: (f32, f32) = (470.0, 160.0);

/// Four translucent cards over bright bars, each casting its outer shadows by
/// one of the paths that draws them, or none when `shadowed` is false: a black
/// shadow on the fill's own instance; a coloured glow pulled in by a negative
/// spread; a second shadow, drawn by an instance of its own under the fill;
/// and a merged shape with a shadow and a glow, drawn by `fs_merged` and again
/// for the glow alone.
fn translucent_cards(shadowed: bool) -> Container {
    let glass = Color::rgba(0.02, 0.02, 0.03, 0.6);
    let drop = Shadow::new((0.0, 10.0), 18.0, 0.0, Color::BLACK.with_alpha(0.5));
    let glow = Shadow::new((0.0, 0.0), 14.0, -4.0, Color::rgba(0.95, 0.25, 0.2, 0.8));
    let shadows = |list: Shadows| if shadowed { list } else { Shadows::none() };
    let (w, h) = TRANSLUCENT_CARD;
    let card = |list: Shadows| {
        swatch(w, h, glass)
            .corners(Corners::squircle(20.0))
            .shadow(shadows(list))
    };
    let merged = container()
        .layout(Flex::row())
        .merge_children(MERGE_DISTANCE)
        .shadow(shadows(Shadows::new([drop, glow])))
        .children([0, 1].map(|_| swatch(w / 2.0, h, glass).corners(20.0)));

    let bars: Vec<AnyWidget> = (0..47)
        .map(|i| {
            let colour = [
                Color::rgb(0.98, 0.86, 0.25),
                Color::rgb(0.96, 0.96, 0.96),
                Color::rgb(0.25, 0.82, 0.92),
            ][i % 3];
            swatch(10.0, TRANSLUCENT_SIZE.1, colour).into_any()
        })
        .collect();
    container()
        .width(TRANSLUCENT_SIZE.0)
        .height(TRANSLUCENT_SIZE.1)
        .layout(ZStack::new())
        .child(container().layout(Flex::row()).children(bars))
        .child(
            container()
                .padding(TRANSLUCENT_PADDING)
                .layout(Flex::row().spacing(TRANSLUCENT_STEP - w))
                .child(card(drop.into()))
                .child(card(glow.into()))
                .child(card(Shadows::new([glow, drop])))
                .child(merged),
        )
}

/// An outer shadow is drawn outside its box and nowhere under it, as CSS
/// draws a `box-shadow` outside the border box alone: a translucent fill
/// shows the bars behind it exactly as it does with no shadow at all.
///
/// Every path an outer shadow is drawn by — the fill's own instance, a further
/// shadow's instance of its own, and a merged shape's — is held to the cards
/// without shadows over the whole of each card but a band along its edge, at
/// every pixel and exactly. The golden keeps the shadows outside.
#[test]
fn an_outer_shadow_is_drawn_outside_a_translucent_fill() {
    const NAME: &str = "an_outer_shadow_is_drawn_outside_a_translucent_fill";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let render = |shadowed: bool| {
        render_with_own_renderer(
            ctx,
            translucent_cards(shadowed),
            TRANSLUCENT_SIZE,
            1.0,
            BACKDROP,
        )
    };
    let (shadowed, bare) = (render(true), render(false));

    // Ten pixels in from every side: past the edge's antialiasing, and inside
    // a squircle's corner, which bulges further out than a circle's.
    let inset = 10;
    let (w, h) = (TRANSLUCENT_CARD.0 as u32, TRANSLUCENT_CARD.1 as u32);
    let top = TRANSLUCENT_PADDING as u32;
    for card in 0..4 {
        let left = TRANSLUCENT_PADDING as u32 + card * TRANSLUCENT_STEP as u32;
        for y in top + inset..top + h - inset {
            for x in left + inset..left + w - inset {
                let (drawn, expected) = (rgba(&shadowed, x, y), rgba(&bare, x, y));
                assert_eq!(
                    drawn, expected,
                    "card {card} at ({x}, {y}) is {drawn:?} with its shadows and \
                     {expected:?} without: an outer shadow shows through its fill"
                );
            }
        }
        // And the shadows are drawn at all, below each card.
        let (x, y) = (left + w / 2, top + h + 4);
        assert_ne!(
            rgba(&shadowed, x, y),
            rgba(&bare, x, y),
            "card {card} casts nothing below it at ({x}, {y})"
        );
    }

    assert_golden(NAME, adapter, shadowed);
}

/// Where `translucent_shadow_rings` puts its boxes: one per row, down the
/// left side.
const RING_BOX: (f32, f32) = (100.0, 20.0);
const RING_PADDING: f32 = 20.0;
const RING_STEP: f32 = 40.0;
const RING_SPREAD: f32 = 5.0;
const RING_SIZE: (f32, f32) = (140.0, 220.0);

/// Five boxes over black, each with a spread shadow and no blur, so the ring
/// around each is flat: white at 11% around a fill of the same glass, as a
/// hover ring is spelled; white at 50%; red at 50% on the fill's own
/// instance; red at 50% as a second shadow, drawn by an instance of its own
/// beneath a thin black first one; and red at 50% around a merged shape.
fn translucent_shadow_rings() -> (Container, [[f32; 3]; 5]) {
    let ring = |c: Color| Shadow::new((0.0, 0.0), 0.0, RING_SPREAD, c);
    let glass = Color::WHITE.with_alpha(0.11);
    let half_white = Color::WHITE.with_alpha(0.5);
    let half_red = Color::rgb(1.0, 0.0, 0.0).with_alpha(0.5);
    let grey = Color::rgb(0.5, 0.5, 0.5);
    let (w, h) = RING_BOX;
    let pill = |fill: Color| swatch(w, h, fill).corners(9.0);
    let hairline = Shadow::new((0.0, 0.0), 0.0, 1.0, Color::BLACK);
    let merged = container()
        .layout(Flex::row())
        .merge_children(MERGE_DISTANCE)
        .shadow(ring(half_red))
        .children([0, 1].map(|_| pill(grey).width(w / 2.0)));
    let view = container()
        .padding(RING_PADDING)
        .layout(Flex::column().spacing(RING_STEP - h))
        .child(pill(glass).shadow(ring(glass)))
        .child(pill(grey).shadow(ring(half_white)))
        .child(pill(grey).shadow(ring(half_red)))
        .child(pill(grey).shadow([hairline, ring(half_red)]))
        .child(merged);
    let expected = [
        [0.11; 3],
        [0.5; 3],
        [0.5, 0.0, 0.0],
        [0.5, 0.0, 0.0],
        [0.5, 0.0, 0.0],
    ];
    (view, expected)
}

/// A shadow's colour is drawn at its own alpha, as a fill of that colour
/// is: over black, a ring of alpha `a` reads `a × 255`, on every path an
/// outer shadow is drawn by — the fill's own instance, a further shadow's
/// instance, and a merged shape's.
///
/// The shader once handed the blend a colour already multiplied by its
/// alpha, and the blend multiplied it again: a white ring at 11% read 3
/// where its fill beside it read 28.
#[test]
fn a_shadow_is_drawn_at_its_own_alpha() {
    const NAME: &str = "a_shadow_is_drawn_at_its_own_alpha";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let (view, expected) = translucent_shadow_rings();
    let pixels = render_with_own_renderer(ctx, view, RING_SIZE, 1.0, Color::BLACK);

    // Half the spread out from the box's left side, on its middle row: inside
    // the ring, clear of both its edges.
    let x = (RING_PADDING - RING_SPREAD / 2.0) as u32;
    for (row, colour) in expected.iter().enumerate() {
        let y = (RING_PADDING + row as f32 * RING_STEP + RING_BOX.1 / 2.0) as u32;
        let drawn = rgba(&pixels, x, y);
        for c in 0..3 {
            let want = (colour[c] * 255.0).round() as u8;
            assert!(
                drawn[c].abs_diff(want) <= 1,
                "row {row}: the ring at ({x}, {y}) reads {drawn:?}, where a shadow of \
                 {colour:?} over black reads {want} in channel {c}"
            );
        }
    }

    assert_golden(NAME, adapter, pixels);
}

/// A shape over its own shadow keeps the colour it has without one: a black
/// shadow over black adds nothing, so a shape casting one is the same shape,
/// pixel for pixel, at its antialiased edge as much as anywhere — for an
/// opaque fill and a translucent one, on each path an outer shadow is drawn by.
///
/// The edge is where the shadow shows through: there the shape covers part of
/// the pixel and the shadow the rest, and a composite handing the blend a
/// colour already multiplied by its alpha darkened the shape's share too.
#[test]
fn a_shape_over_its_shadow_keeps_its_own_colour() {
    const NAME: &str = "a_shape_over_its_shadow_keeps_its_own_colour";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let shadow = Shadow::new((0.0, 0.0), 0.0, RING_SPREAD, Color::BLACK.with_alpha(0.5));
    let render = |shadowed: bool| {
        let shadows = |list: Shadows| if shadowed { list } else { Shadows::none() };
        let pill = |fill: Color| swatch(80.0, 30.0, fill).corners(Corners::squircle(12.0));
        let row = |fill: Color| {
            container()
                .layout(Flex::row().spacing(20.0))
                .child(pill(fill).shadow(shadows(shadow.into())))
                .child(pill(fill).shadow(shadows(Shadows::new([shadow, shadow]))))
                .child(
                    container()
                        .layout(Flex::row())
                        .merge_children(MERGE_DISTANCE)
                        .shadow(shadows(shadow.into()))
                        .children([0, 1].map(|_| pill(fill).width(40.0))),
                )
        };
        let view = container()
            .padding(20.0)
            .layout(Flex::column().spacing(20.0))
            .child(row(Color::rgb(0.9, 0.6, 0.2)))
            .child(row(Color::rgb(0.9, 0.6, 0.2).with_alpha(0.6)));
        render_with_own_renderer(ctx, view, (320.0, 120.0), 1.0, Color::BLACK)
    };
    let (shadowed, bare) = (render(true), render(false));
    let edge_pixels = bare
        .data
        .chunks(4)
        .filter(|p| p[0] > 0 && p[0] < 120)
        .count();
    assert!(
        edge_pixels > 0,
        "the shapes have to have an antialiased edge for the comparison to mean anything"
    );
    if let Some(report) = differences(NAME, &bare, &shadowed) {
        panic!("a black shadow over black changes the shape that casts it: {report}");
    }
}

/// A shape's antialiased edge is drawn whole whether or not it casts a
/// shadow: a shadow the colour of the background, which adds nothing, leaves
/// every pixel as it was — the ring just outside each box included — at scale
/// one and two, upright, turned and shrunk, alone and merged (#836).
///
/// The shader fades an edge over half a pixel either side of it. The quad a
/// shadow is drawn on reaches past the box and holds the outer half of that
/// fade; a quad that was the box alone held only the inner half, and the same
/// shape lost its fringe the moment it lost its shadow.
#[test]
fn an_edge_is_drawn_whole_with_or_without_a_shadow() {
    const NAME: &str = "an_edge_is_drawn_whole_with_or_without_a_shadow";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    // Opaque and the background's own colour, so the shadow changes nothing
    // it is drawn over; its spread is only there to make the quad larger.
    let shadow = Shadow::new((0.0, 0.0), 0.0, 6.0, BACKDROP);
    let render = |shadowed: bool, scale: f32| {
        let shadows = |list: Shadows| if shadowed { list } else { Shadows::none() };
        let fill = Color::rgb(0.9, 0.85, 0.7);
        let shape = |w: f32, h: f32, fill: Color| swatch(w, h, fill).shadow(shadows(shadow.into()));
        let first = container()
            .layout(Flex::row().spacing(16.0))
            .child(shape(60.0, 30.0, fill).corners(Corners::squircle(12.0)))
            .child(shape(60.0, 30.0, fill.with_alpha(0.6)).corners(10.0))
            .child(
                shape(60.0, 30.0, fill)
                    .corners(8.0)
                    .border(3.0, Color::rgb(0.3, 0.6, 0.9)),
            )
            .child(shape(30.0, 30.0, fill));
        let second = container()
            .layout(Flex::row().spacing(16.0))
            .child(shape(60.0, 30.0, fill).corners(8.0).rotate(17.0))
            .child(shape(60.0, 30.0, fill).corners(8.0).scale(0.5))
            .child(
                container()
                    .layout(Flex::row())
                    .merge_children(MERGE_DISTANCE)
                    .shadow(shadows(shadow.into()))
                    .children([0, 1].map(|_| swatch(30.0, 30.0, fill).corners(10.0))),
            );
        // A fraction of a pixel off the grid at both scales, so no edge lands
        // on a pixel boundary and every one has a fringe to lose.
        let view = container()
            .padding(Padding::all(20.0).with_left(20.3).with_top(20.6))
            .layout(Flex::column().spacing(24.25))
            .child(first)
            .child(second);
        render_with_own_renderer(ctx, view, (330.0, 140.0), scale, BACKDROP)
    };
    for scale in [1.0, 2.0] {
        let (shadowed, bare) = (render(true, scale), render(false, scale));
        if let Some(report) = differences(&format!("{NAME}_at_{scale}x"), &shadowed, &bare) {
            panic!(
                "at scale {scale}, a shadow that adds nothing changes the edge of the \
                 shape that casts it: {report}"
            );
        }
    }
}

/// Square shapes on the pixel grid are drawn as their pixels: four opaque
/// squares meeting in a block, each of its own colour, at scale one and two —
/// every pixel inside a square is that square's colour, every pixel outside
/// the block the background, and nothing at a seam is a mix of the two sides.
///
/// The edge's fade is a pixel wide, half the distance's `fwidth` either side
/// of it, which is the share of a pixel the shape covers. Twice that, a pixel
/// either side, smeared a sixth of each square into its neighbour and its
/// own edge row a sixth towards what was beneath.
#[test]
fn abutting_squares_on_the_pixel_grid_do_not_mix() {
    const NAME: &str = "abutting_squares_on_the_pixel_grid_do_not_mix";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let colours = [
        [Color::rgb(0.9, 0.2, 0.2), Color::rgb(0.2, 0.3, 0.9)],
        [Color::rgb(0.2, 0.8, 0.3), Color::rgb(0.95, 0.85, 0.2)],
    ];
    let (margin, side) = (10.0, 20.0);
    for scale in [1.0f32, 2.0] {
        let view = container()
            .padding(margin)
            .layout(Flex::column())
            .children(colours.map(|row| {
                container()
                    .layout(Flex::row())
                    .children(row.map(|colour| swatch(side, side, colour)))
            }));
        let logical = margin * 2.0 + side * 2.0;
        let pixels = render_with_own_renderer(ctx, view, (logical, logical), scale, BACKDROP);
        let expected = |x: u32, y: u32| -> Color {
            let at = |p: u32| ((p as f32 + 0.5) / scale - margin) / side;
            let (column, row) = (at(x), at(y));
            if (0.0..2.0).contains(&column) && (0.0..2.0).contains(&row) {
                colours[row as usize][column as usize]
            } else {
                BACKDROP
            }
        };
        let mut wrong = Vec::new();
        for y in 0..pixels.height {
            for x in 0..pixels.width {
                let want = expected(x, y).to_rgba8();
                let got = rgba(&pixels, x, y);
                if [want.0, want.1, want.2]
                    .iter()
                    .zip(&got)
                    .any(|(w, g)| w.abs_diff(*g) > 1)
                {
                    wrong.push(((x, y), got, want));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "at {scale}x, {} pixels are not the colour of the square or the background \
             they lie in, the first {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(6)]
        );
    }
}

/// A square's corner off the pixel grid covers its pixel by the share of the
/// pixel it covers: a white square whose corners fall on pixel centres, over
/// black, at scale one and two, reads a quarter white at each corner pixel,
/// half along each side, and white inside.
///
/// The corner is its two sides faded apart and multiplied. Faded as the one
/// distance the shape has there — the larger of the two sides' — it read half
/// white, the share of its nearer side alone.
#[test]
fn a_square_corner_off_the_grid_covers_its_pixel_by_its_area() {
    const NAME: &str = "a_square_corner_off_the_grid_covers_its_pixel_by_its_area";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    for scale in [1.0f32, 2.0] {
        // Half a device pixel off the grid on both axes, at either scale.
        let off = 10.0 + 0.5 / scale;
        let view = container()
            .padding(Padding::all(10.0).with_left(off).with_top(off))
            .child(swatch(20.0, 20.0, Color::WHITE));
        let pixels = render_with_own_renderer(ctx, view, (40.0, 40.0), scale, Color::BLACK);
        // The pixel the top left corner's centre sits on, the one beside it
        // along the top side, and one inside.
        let corner = (10.0 * scale) as u32;
        for ((x, y), share) in [
            ((corner, corner), 0.25),
            ((corner + 3, corner), 0.5),
            ((corner + 3, corner + 3), 1.0),
        ] {
            let got = rgba(&pixels, x, y)[0];
            let want = (share * 255.0f32).round() as u8;
            assert!(
                got.abs_diff(want) <= 2,
                "at {scale}x the pixel ({x}, {y}) reads {got}, where a square covering \
                 {share} of it over black reads {want}"
            );
        }
    }
}

/// A shadow draws nothing past the reach it reports.
///
/// `Shadow::extent` is what a damage rect and a cull rect grow by. The shader
/// is what draws, and nothing compared the two. A pixel the shadow reaches past
/// its extent is composited only when something else repaints it, and left on
/// screen otherwise, as a ring around a card that moved or lost its shadow.
///
/// No reference image. On each side the shadow is drawn no further than two
/// blurs and the spread, moved by its offset along that axis: the first whole
/// pixel past that is the background, against a light one a faint shadow
/// still visibly darkens. And `extent` has to cover the furthest of the four.
#[test]
fn a_shadow_draws_nothing_past_the_extent_it_reports() {
    const NAME: &str = "a_shadow_draws_nothing_past_the_extent_it_reports";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let light = Color::rgb(0.92, 0.92, 0.94);
    // Offset on both axes, blur and spread all at once, so every term counts
    // and every side reaches a different distance.
    let shadow = Shadow::new((4.0, 6.0), 8.0, 2.0, Color::rgba(0.0, 0.0, 0.0, 0.6));
    let (margin, side) = (40.0, 40.0);
    let view = container()
        .background(light)
        .padding(margin)
        .child(swatch(side, side, Color::WHITE).shadow(shadow));
    let logical = margin * 2.0 + side;
    let pixels = render_with_own_renderer(ctx, view, (logical, logical), 1.0, light);

    let at = |x: u32, y: u32| -> [u8; 3] {
        let i = ((y * pixels.width + x) * 4) as usize;
        [pixels.data[i], pixels.data[i + 1], pixels.data[i + 2]]
    };
    let background = at(0, 0);
    let off = |p: [u8; 3]| {
        (0..3)
            .map(|c| p[c].abs_diff(background[c]))
            .max()
            .unwrap_or(0)
    };

    let (near, far) = (margin as u32, (margin + side) as u32);
    let middle = (margin + side / 2.0) as u32;
    assert!(
        off(at(middle, far + 2)) > TOLERANCE,
        "the shadow has to be drawn at all for its edge to mean anything"
    );

    let spill = 2.0 * shadow.blur + shadow.spread;
    let (dx, dy) = shadow.offset;
    let extent = shadow.extent();
    for (label, reach) in [
        ("below", spill + dy),
        ("above", spill - dy),
        ("right", spill + dx),
        ("left", spill - dx),
    ] {
        // The first whole pixel past this side's reach: pixel `p` spans
        // `p..p + 1`, so on the near sides it is the one before `near - out`.
        let out = reach.ceil() as u32;
        let (x, y) = match label {
            "below" => (middle, far + out),
            "above" => (middle, near - out - 1),
            "right" => (far + out, middle),
            _ => (near - out - 1, middle),
        };
        let darkened = off(at(x, y));
        assert!(
            darkened <= TOLERANCE,
            "{label} the box, {out} px out, past the {reach} px the shadow reaches \
             there, it still darkens the background by {darkened} units"
        );
        assert!(
            extent >= reach,
            "{label} the box the shadow is drawn {reach} px out, past an extent of \
             {extent}: that ring is outside every rect that repaints it"
        );
    }
}

/// A blur below zero draws the hard-edged shadow a blur just above zero does.
///
/// A spring bringing a blur down to zero overshoots below it. The shader's
/// falloff, `smoothstep(-blur, 2·blur, distance)`, runs backwards then: the
/// shadow was drawn at full strength on the side its offset points away from,
/// and not at all on the side it points towards.
///
/// No reference image: the two renders are compared with each other. The
/// reference blur is 0.01 rather than zero: `smoothstep` with equal edges is
/// undefined in WGSL, so zero is floored as a negative blur is, and would
/// compare the floor with itself.
#[test]
fn a_blur_below_zero_draws_a_hard_shadow() {
    const NAME: &str = "a_blur_below_zero_draws_a_hard_shadow";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let light = Color::rgb(0.92, 0.92, 0.94);
    let render = |blur: f32| {
        let shadow = Shadow::new((0.0, 6.0), blur, 2.0, Color::rgba(0.0, 0.0, 0.0, 0.6));
        let view = container()
            .background(light)
            .padding(40.0)
            .child(swatch(40.0, 40.0, Color::WHITE).shadow(shadow));
        render_with_own_renderer(ctx, view, (120.0, 120.0), 1.0, light)
    };
    let hard = render(0.01);
    let at = |x: u32, y: u32| hard.data[((y * hard.width + x) * 4) as usize];
    assert!(
        at(0, 0).saturating_sub(at(60, 86)) > 20,
        "the shadow has to be drawn below the box for the comparison to mean anything"
    );

    if let Some(report) = differences(NAME, &hard, &render(-1.0)) {
        panic!("a blur of -1 is not drawn as a blur of 0.01 is: {report}");
    }
}

/// `pixels` with every pixel `keep` turns down cleared, so a comparison reads
/// only the ones it keeps.
fn only_where(pixels: &Pixels, keep: impl Fn(u32, u32) -> bool) -> Pixels {
    let data = pixels
        .data
        .chunks(4)
        .enumerate()
        .flat_map(|(i, p)| {
            let (x, y) = (i as u32 % pixels.width, i as u32 / pixels.width);
            if keep(x, y) {
                [p[0], p[1], p[2], p[3]]
            } else {
                [0; 4]
            }
        })
        .collect();
    Pixels {
        width: pixels.width,
        height: pixels.height,
        data,
    }
}

/// The red channel of one pixel.
fn red_at(pixels: &Pixels, x: u32, y: u32) -> u8 {
    pixels.data[((y * pixels.width + x) * 4) as usize]
}

/// An inset shadow is drawn inside the shape it belongs to: dark at the edge,
/// gone by the centre, and nothing of it outside.
///
/// Zero offset and a 30 px blur inside a rounded rect, which fades out at three
/// blurs in — so the box is wide enough that its centre is past that. Beside it
/// the same box with the shadow offset down and to the right, the "pressed in"
/// look: dark along the top and the left, clear along the other two.
#[test]
fn an_inset_shadow_darkens_the_edge_and_leaves_the_centre() {
    const NAME: &str = "an_inset_shadow_darkens_the_edge_and_leaves_the_centre";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let light = Color::rgb(0.92, 0.92, 0.94);
    let dark = Color::rgba(0.0, 0.0, 0.0, 0.6);
    let glow = Shadow::new((0.0, 0.0), 30.0, 0.0, dark).inset();
    let pressed = Shadow::new((6.0, 6.0), 6.0, 0.0, dark).inset();
    let view = container()
        .background(light)
        .padding(30.0)
        .layout(Flex::row().spacing(30.0))
        .children([
            swatch(200.0, 200.0, Color::WHITE)
                .corners(24.0)
                .shadow(glow),
            swatch(120.0, 120.0, Color::WHITE)
                .corners(16.0)
                .shadow(pressed),
        ]);
    let pixels = render_with_own_renderer(ctx, view, (440.0, 260.0), 1.0, light);

    let (edge, centre, outside) = (
        red_at(&pixels, 31, 130),
        red_at(&pixels, 130, 130),
        red_at(&pixels, 20, 130),
    );
    assert!(
        edge < 170,
        "just inside the edge the shadow is dark, and it is {edge}"
    );
    assert!(
        centre >= 255 - TOLERANCE,
        "the centre is three blurs in and clear of it, and it is {centre}"
    );
    assert_eq!(
        outside,
        red_at(&pixels, 0, 0),
        "an inset shadow draws nothing outside its box"
    );
    // The pressed one is dark where its offset pulls the shadow in from, and
    // clear on the opposite edges.
    let (top, bottom) = (red_at(&pixels, 320, 31), red_at(&pixels, 320, 148));
    assert!(
        top + 40 < bottom,
        "offset down, the shadow lies along the top ({top}) and not the bottom ({bottom})"
    );

    assert_golden(NAME, adapter, pixels);
}

/// An inset shadow with no blur and a 1.5 px spread is a ring inside the
/// edge, at scale 2 so it is three whole pixels deep.
///
/// The second box has a border, and the ring starts where the border ends:
/// an inset shadow is drawn inside the padding box, as CSS draws one, so the
/// border does not cover it.
#[test]
fn an_inset_spread_is_a_ring_inside_the_edge() {
    const NAME: &str = "an_inset_spread_is_a_ring_inside_the_edge";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let light = Color::rgb(0.92, 0.92, 0.94);
    let ring = Shadow::new((0.0, 0.0), 0.0, 1.5, Color::rgb(0.85, 0.1, 0.2)).inset();
    let view = container()
        .background(light)
        .padding(20.0)
        .layout(Flex::row().spacing(20.0))
        .children([
            swatch(80.0, 60.0, Color::WHITE).corners(12.0).shadow(ring),
            swatch(80.0, 60.0, Color::WHITE)
                .corners(12.0)
                .border(4.0, Color::rgb(0.2, 0.3, 0.8))
                .shadow(ring),
        ]);
    let pixels = render_with_own_renderer(ctx, view, (220.0, 100.0), 2.0, light);

    // Halfway down each box's left side, in physical pixels: the first box
    // starts at 40, the second at 240 with its border 8 deep.
    let green = |x: u32| pixels.data[((100 * pixels.width + x) * 4) as usize + 1];
    for (what, ring_at, clear_at) in [("without a border", 41, 46), ("inside a border", 249, 254)] {
        assert!(
            green(ring_at) < 60,
            "{what}, the ring is drawn at x = {ring_at}, and that pixel's green is {}",
            green(ring_at)
        );
        assert!(
            green(clear_at) >= 255 - TOLERANCE,
            "{what}, the ring is three pixels deep and x = {clear_at} is past it, \
             but its green is {}",
            green(clear_at)
        );
    }

    assert_golden(NAME, adapter, pixels);
}

/// Two shadows on one box are drawn as two boxes stacked on each other would
/// draw them: the first in the list on top, as CSS orders `box-shadow`.
///
/// A tight shadow and a soft one, which is how most design systems spell an
/// elevation. The comparison is the oracle; the golden keeps the picture.
#[test]
fn two_shadows_draw_as_two_stacked_boxes() {
    const NAME: &str = "two_shadows_draw_as_two_stacked_boxes";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let light = Color::rgb(0.92, 0.92, 0.94);
    let tight = Shadow::new((0.0, 1.0), 2.0, 0.0, Color::rgba(0.0, 0.0, 0.0, 0.3));
    let soft = Shadow::new((0.0, 8.0), 16.0, 4.0, Color::rgba(0.1, 0.1, 0.4, 0.25));
    let render = |card: Container| {
        let view = container().background(light).padding(40.0).child(card);
        render_with_own_renderer(ctx, view, (180.0, 160.0), 1.0, light)
    };
    let card = || swatch(100.0, 80.0, Color::WHITE).corners(12.0);

    let layered = render(card().shadow([tight, soft]));
    let stacked = render(card().shadow(soft).child(card().shadow(tight)));
    assert!(
        red_at(&layered, 90, 130) + 20 < red_at(&layered, 0, 0),
        "the soft shadow has to be drawn below the box for the comparison to mean anything"
    );
    // Everywhere but the box's own antialiased outline, which the two stacked
    // boxes draw twice over — their two fills each cover a fraction of those
    // pixels — and the one box once. That is the boxes differing, not the
    // shadows: a band two pixels either side of the edge.
    let outline = |x: u32, y: u32| {
        let (cx, cy, hw, hh, r) = (90.0, 80.0, 50.0, 40.0, 12.0);
        let qx = (x as f32 + 0.5 - cx).abs() - hw + r;
        let qy = (y as f32 + 0.5 - cy).abs() - hh + r;
        let outside = qx.max(0.0).hypot(qy.max(0.0));
        let distance = outside + qx.max(qy).min(0.0) - r;
        distance.abs() <= 2.5
    };
    let off_the_outline = |pixels: &Pixels| only_where(pixels, |x, y| !outline(x, y));
    if let Some(report) = differences(NAME, &off_the_outline(&stacked), &off_the_outline(&layered))
    {
        panic!("two shadows on one box are not drawn as two stacked boxes: {report}");
    }

    assert_golden(NAME, adapter, layered);
}

/// Rotation, scale and translation, including a transform inherited through a
/// parent — the case where the world transform is a chain and not a matrix
/// somebody wrote down.
#[test]
fn transforms_and_pivots() {
    let card = |c: Color| swatch(70.0, 40.0, c).corners(8.0);

    let view = container()
        .background(BACKDROP)
        .padding(20.0)
        .layout(Flex::column().spacing(18.0))
        .child(
            container()
                .layout(Flex::row().spacing(24.0))
                .child(card(Color::rgb(0.90, 0.30, 0.30)).rotate(20.0))
                .child(
                    card(Color::rgb(0.30, 0.80, 0.40))
                        .rotate(20.0)
                        .pivot(Pivot::TOP_LEFT),
                )
                .child(card(Color::rgb(0.35, 0.55, 0.95)).scale(0.7)),
        )
        .child(
            box_of(240.0, 90.0)
                .background(Color::rgb(0.18, 0.18, 0.24))
                .corners(10.0)
                .rotate(8.0)
                .layout(Flex::row().spacing(10.0))
                .padding(10.0)
                .child(card(Color::rgb(0.95, 0.75, 0.20)).rotate(15.0).scale(0.8))
                .child(card(Color::rgb(0.60, 0.35, 0.90)).translate((6.0, -8.0))),
        );

    golden("transforms_and_pivots", (330.0, 230.0), 1.0, BACKDROP, view);
}

/// A clip is only tested by content that would cover the corner if nothing
/// stopped it. The first two boxes hold a child far larger than themselves, so
/// what is left on screen *is* the clip: if the corner curvature does not
/// reach the clip, the silhouette comes out square and the golden says so. The
/// third is the ordinary case — content that overflows at an angle.
#[test]
fn rounded_clipping() {
    let clipped = |corners: Corners| {
        box_of(140.0, 100.0)
            .background(Color::rgb(0.15, 0.20, 0.30))
            .corners(corners)
            .overflow(Overflow::Hidden)
            .child(swatch(300.0, 300.0, Color::rgb(0.95, 0.45, 0.25)))
    };

    let view = container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::row().spacing(16.0))
        .child(clipped(Corners::rounded(24.0)))
        .child(clipped(Corners::squircle(24.0)))
        .child(
            box_of(140.0, 100.0)
                .background(Color::rgb(0.15, 0.20, 0.30))
                .corners(24.0)
                .overflow(Overflow::Hidden)
                .child(swatch(200.0, 160.0, Color::rgb(0.30, 0.85, 0.65)).rotate(15.0)),
        );

    golden("rounded_clipping", (484.0, 132.0), 1.0, BACKDROP, view);
}

/// A clip that has been turned clips to the turned shape, not to the box
/// around it.
///
/// Each box holds a child far larger than itself, so what survives on screen
/// *is* the clip — and the whole error is visible as silhouette. An 80×80
/// square turned 45° has a 113×113 bounding box: a clip that degrades to that
/// box stops clipping a 100×100 child at all, and what shows is the child,
/// square-cornered and at its full size, instead of a rounded 80×80 diamond.
///
/// Three angles because the failure is not all-or-nothing. At 15° the box is
/// ~98 wide and trims the child slightly, with corners that are square where
/// the clip's are round; at 45° it does not trim at all; at 90° the box is
/// exact again, so that column must not move and says the fix did not reach
/// past rotation into the cases that already worked.
///
/// The fourth turns an *ancestor* instead, and the clip is declared by a child
/// that does not turn at all. A clip is placed by the world transform it was
/// flattened under, so this is the same computation — but "the same by
/// construction" is what a fix says about itself right up until the one
/// arrangement it forgot, and this one costs a column.
#[test]
fn rotated_clipping() {
    let clipped = |degrees: f32| {
        box_of(80.0, 80.0)
            .background(Color::rgb(0.15, 0.20, 0.30))
            .corners(16.0)
            .overflow(Overflow::Hidden)
            .rotate(degrees)
            .child(swatch(100.0, 100.0, Color::rgb(0.95, 0.45, 0.25)))
    };

    let view = container()
        .background(BACKDROP)
        .padding(30.0)
        .layout(Flex::row().spacing(30.0))
        .child(clipped(15.0))
        .child(clipped(45.0))
        .child(clipped(90.0))
        .child(
            box_of(80.0, 80.0)
                .rotate(35.0)
                .child(clipped(0.0).background(Color::rgb(0.30, 0.20, 0.15))),
        );

    golden("rotated_clipping", (510.0, 140.0), 1.0, BACKDROP, view);
}

/// A checkerboard, so the clip's edge is unmistakable: every square that
/// survives is one the clip let through.
///
/// Generated rather than loaded — `ImageSource::Rgba` takes pixels directly, so
/// this depends on no file and decodes nothing.
fn checkerboard(size: u32, square: u32) -> ImageSource {
    checkerboard_at(size, square, 0xff)
}

/// The same checkerboard with every texel at `alpha`.
fn checkerboard_at(size: u32, square: u32, alpha: u8) -> ImageSource {
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let dark = ((x / square) + (y / square)).is_multiple_of(2);
            pixels.extend_from_slice(&if dark {
                [0x1f, 0x2b, 0x3a, alpha]
            } else {
                [0xf2, 0x73, 0x40, alpha]
            });
        }
    }
    ImageSource::Rgba {
        width: size,
        height: size,
        pixels: pixels.into(),
    }
}

/// An image is clipped by the same shape a rectangle is, and follows it through
/// a rotation.
///
/// Images take a pipeline of their own — a textured quad with the clip carried
/// on its four vertices, not the shape shader's per-instance SDF — and until
/// this scenario existed no golden drew an image at all, clipped or otherwise.
/// So the two halves of clipping could disagree, and the only thing that would
/// have noticed is somebody looking at a screen.
///
/// Left: upright, where the clip and its bounding box are the same thing.
/// Middle: the same 90×90 image in the same 70×70 rounded clip, turned 30° —
/// the checks turn with it and the silhouette stays a rounded square.
///
/// Right: a *squircle* clip, which this pipeline could not cut until now. Its
/// SDF took a rect and four radii and no curvature, so a squircle clip cut an
/// image with circular corners while the container beside it cut with
/// squircular ones — one clip, two shapes, depending on which pipeline was
/// asked. It is a few pixels at four corners, which is the size of thing a
/// golden exists to hold.
#[test]
fn clipped_images() {
    let clipped = |corners: Corners, degrees: f32| {
        box_of(70.0, 70.0)
            .corners(corners)
            .overflow(Overflow::Hidden)
            .rotate(degrees)
            // A box only lays content out larger than itself along an axis it
            // scrolls, so the overflow the clip cuts is the content's own.
            .scroll(Scroll::both().visibility(ScrollbarVisibility::Hidden))
            .child(
                box_of(90.0, 90.0)
                    .child(image(checkerboard(90, 15)).content_fit(ContentFit::Cover)),
            )
    };

    let view = container()
        .background(BACKDROP)
        .padding(30.0)
        .layout(Flex::row().spacing(30.0))
        .child(clipped(Corners::rounded(14.0), 0.0))
        .child(clipped(Corners::rounded(14.0), 30.0))
        .child(clipped(Corners::squircle(24.0), 0.0));

    golden("clipped_images", (330.0, 130.0), 1.0, BACKDROP, view);
}

/// Neighbours on an atlas page do not bleed into each other (#546).
///
/// Four tiny solid images — red, green, blue, white — are uploaded one after
/// another, so they land side by side on the same page, and each is magnified
/// far past its texels at a fractional position, so bilinear filtering reads
/// right up to its edge. Had the texel beyond that edge been the neighbour
/// rather than a gutter repeating the image, each square would show a fringe
/// of the next colour. The bottom row turns and scales them, which samples the
/// edge at every angle. Every edge should look as a texture of its own drew it.
#[test]
fn atlas_neighbours_do_not_bleed() {
    let solid = |rgb: [u8; 3]| ImageSource::Rgba {
        width: 3,
        height: 3,
        pixels: [rgb[0], rgb[1], rgb[2], 0xff].repeat(9).into(),
    };
    let colours = [
        [0xe0, 0x20, 0x20],
        [0x20, 0xc0, 0x40],
        [0x20, 0x40, 0xe0],
        [0xff; 3],
    ];
    let tile = move |rgb: [u8; 3]| {
        box_of(33.5, 33.5).child(image(solid(rgb)).content_fit(ContentFit::Fill))
    };

    let view = container()
        .background(BACKDROP)
        .padding(10.25)
        .layout(Flex::column().spacing(12.5))
        .child(
            container()
                .layout(Flex::row().spacing(6.5))
                .children(colours.map(tile)),
        )
        .child(
            container()
                .layout(Flex::row().spacing(14.0))
                .children(colours.map(move |rgb| tile(rgb).rotate(17.0).scale(1.2))),
        );

    golden(
        "atlas_neighbours_do_not_bleed",
        (190.0, 110.0),
        1.5,
        BACKDROP,
        view,
    );
}

/// A tint draws a monochrome SVG in its colour and keeps its coverage (#545).
///
/// A black ring with a bar through it, so the antialiased curve and the
/// straight edge both have to keep their alpha when the colour changes. Left:
/// untinted, the SVG's own black. Middle: tinted red, over exactly the same
/// coverage. Right: tinted with a half-transparent green, which fades the
/// icon as an opacity would.
#[cfg(feature = "svg")]
#[test]
fn tinted_svg() {
    let icon = || {
        ImageSource::SvgBytes(
            br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24"><circle cx="12" cy="12" r="9" fill="none" stroke="#000" stroke-width="3"/><rect x="4" y="11" width="16" height="2"/></svg>"##
                .to_vec()
                .into(),
        )
    };
    let tile = |tint: Option<Color>| {
        let image = image(icon());
        let image = match tint {
            Some(tint) => image.tint(tint),
            None => image,
        };
        box_of(60.0, 60.0)
            .background(Color::rgb(0.85, 0.85, 0.85))
            .child(image)
    };

    let view = container()
        .background(BACKDROP)
        .padding(20.0)
        .layout(Flex::row().spacing(20.0))
        .child(tile(None))
        .child(tile(Some(Color::rgb(0.9, 0.1, 0.1))))
        .child(tile(Some(Color::rgba(0.1, 0.7, 0.2, 0.5))));

    golden("tinted_svg", (260.0, 100.0), 1.0, BACKDROP, view);
}

/// Transformed text is composited over its background, not darkened past it
/// (#556).
///
/// An orange label on a light tile is drawn by glyphon directly and, scaled by
/// 1.0001 — a transform, so it goes through the text quad — once more beside
/// it. Correct compositing puts every pixel of a label on the straight line
/// from the tile's colour to the text's, whatever its coverage, and so does
/// any filtering of premultiplied texels: the quad samples a texture
/// rasterized at twice the resolution, so its pixels cannot match glyphon's,
/// but they must lie on the same line. Measured on the green and blue
/// channels, where orange and the tile are far apart: the fraction of the way
/// along the line each says a pixel is has to agree.
///
/// Red before: glyphon leaves the quad's texture premultiplied and the quad
/// blended it as straight alpha, so an edge pixel was `rgb·a·a + dst·(1−a)` —
/// darker than the line, and further off it in green than in blue.
#[test]
fn transformed_text_lies_between_its_colour_and_the_background() {
    const NAME: &str = "transformed_text_lies_between_its_colour_and_the_background";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let tile = |scale: f32| {
        box_of(120.0, 50.0)
            .background(Color::rgb(0.92, 0.92, 0.88))
            .child(
                container()
                    .width(fill())
                    .height(fill())
                    .scale(scale)
                    .child(label("Guido", 32.0).color(Color::rgb(0.95, 0.45, 0.25))),
            )
    };
    let view = container()
        .background(BACKDROP)
        .padding(10.0)
        .layout(Flex::row().spacing(10.0))
        .child(tile(1.0))
        .child(tile(1.0001));
    let pixels = render_with_own_renderer(ctx, view, (270.0, 70.0), 1.0, BACKDROP);

    let at = |x: u32, y: u32| -> [f32; 3] {
        let i = ((y * pixels.width + x) * 4) as usize;
        std::array::from_fn(|c| f32::from(pixels.data[i + c]))
    };
    // The tile's colour from a corner no glyph reaches, and the text's from
    // the pixel furthest from it — a stem 32 px type covers whole.
    let worst_off_the_line = |left: u32| -> f32 {
        // Inside the tile by a margin: its own edge blends into the backdrop.
        let region: Vec<[f32; 3]> = (13..57)
            .flat_map(|y| (left + 3..left + 117).map(move |x| (x, y)))
            .map(|(x, y)| at(x, y))
            .collect();
        let background = at(left + 3, 13);
        let along = |p: [f32; 3], text: [f32; 3], c: usize| {
            (p[c] - background[c]) / (text[c] - background[c])
        };
        let text = *region
            .iter()
            .max_by(|p, q| (background[2] - p[2]).total_cmp(&(background[2] - q[2])))
            .expect("a tile has pixels");
        region
            .iter()
            .filter(|&&p| along(p, text, 2) > 0.1)
            .map(|&p| (along(p, text, 1) - along(p, text, 2)).abs())
            .fold(0.0, f32::max)
    };
    let (direct, transformed) = (worst_off_the_line(10), worst_off_the_line(140));
    assert!(
        direct < 0.05,
        "glyphon's own text is off the line by {direct:.3}: the measure is wrong, not the quad"
    );
    assert!(
        transformed < 0.05,
        "a pixel of the transformed label is {transformed:.3} further along the line in \
         green than in blue: it was darkened past its colour, not composited over the tile \
         (glyphon's own text: {direct:.3})"
    );
    assert_golden(NAME, adapter, pixels);
}

/// An untinted coloured SVG blends like a raster image of the same pixels
/// (#549).
///
/// An orange circle over a light tile, twice: left as the SVG, right as an
/// `ImageSource::Rgba` of the raster the renderer makes of it — 40 logical
/// pixels at the 2× SVG quality is 80 — taken out of tiny-skia's premultiplied
/// form by hand, since `Rgba` takes straight pixels. Both are 80-pixel textures
/// drawn into the same 40-pixel box, so they match to the bit or the SVG's
/// pixels were uploaded differently.
///
/// Red before: the SVG was uploaded premultiplied into a pipeline that blends
/// straight alpha, so its antialiased edge was multiplied by its alpha twice
/// and came out as a dark ring.
#[cfg(feature = "svg")]
#[test]
fn coloured_svg_edges_blend_like_a_raster() {
    const NAME: &str = "coloured_svg_edges_blend_like_a_raster";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let svg: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><circle cx="20" cy="20" r="17" fill="#f27340"/></svg>"##;

    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
        .expect("the SVG parses");
    let mut pixmap = resvg::tiny_skia::Pixmap::new(80, 80).expect("an 80-pixel pixmap");
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(2.0, 2.0),
        &mut pixmap.as_mut(),
    );
    let straight: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let c = pixel.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();

    let tile = |source: ImageSource| {
        box_of(40.0, 40.0)
            .background(Color::rgb(0.92, 0.92, 0.88))
            .child(image(source).content_fit(ContentFit::Fill))
    };
    let view = container()
        .background(BACKDROP)
        .padding(10.0)
        .layout(Flex::row().spacing(10.0))
        .child(tile(ImageSource::SvgBytes(svg.to_vec().into())))
        .child(tile(ImageSource::Rgba {
            width: 80,
            height: 80,
            pixels: straight.into(),
        }));
    let pixels = render_with_own_renderer(ctx, view, (110.0, 60.0), 1.0, BACKDROP);

    let pixel = |x: u32, y: u32| &pixels.data[((y * pixels.width + x) * 4) as usize..][..4];
    let differ: Vec<_> = (10..50)
        .flat_map(|y| (10..50).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel(x, y) != pixel(x + 50, y))
        .collect();
    assert!(
        differ.is_empty(),
        "{} pixels of the SVG differ from the same raster drawn straight, first at {:?}: \
         svg {:?}, raster {:?}",
        differ.len(),
        differ[0],
        pixel(differ[0].0, differ[0].1),
        pixel(differ[0].0 + 50, differ[0].1),
    );
    assert_golden(NAME, adapter, pixels);
}

/// An SVG stretched by `Fill` is rasterized at the size it is stretched to
/// (#813).
///
/// A circle 40 pixels a side, drawn into a 160 × 40 box, twice: above as the
/// SVG, below as an `ImageSource::Rgba` of the same circle rasterized at the
/// box's size — 320 × 80, at the 2× SVG quality — by resvg directly. So they
/// match to the bit, or the SVG was rasterized at some other size and
/// stretched.
///
/// Red before: the raster was the size that fits inside the box, 80 × 80,
/// stretched four times across, so the ellipse's left and right edges were
/// smeared over four pixels each. A 320 × 80 raster past the line an SVG is
/// drawn inside the frame: the worker's, and waiting for it needs `testing`.
#[cfg(all(feature = "svg", feature = "testing"))]
#[test]
fn a_stretched_svg_is_rasterized_at_the_size_it_is_stretched_to() {
    const NAME: &str = "a_stretched_svg_is_rasterized_at_the_size_it_is_stretched_to";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let svg: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><circle cx="20" cy="20" r="17" fill="#f27340"/></svg>"##;

    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
        .expect("the SVG parses");
    let mut pixmap = resvg::tiny_skia::Pixmap::new(320, 80).expect("a 320 × 80 pixmap");
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(8.0, 2.0),
        &mut pixmap.as_mut(),
    );
    let straight: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let c = pixel.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();

    let tile = |source: ImageSource| {
        box_of(160.0, 40.0)
            .background(Color::rgb(0.92, 0.92, 0.88))
            .child(image(source).content_fit(ContentFit::Fill))
    };
    let view = container()
        .background(BACKDROP)
        .padding(10.0)
        .layout(Flex::column().spacing(10.0))
        .child(tile(ImageSource::SvgBytes(svg.to_vec().into())))
        .child(tile(ImageSource::Rgba {
            width: 320,
            height: 80,
            pixels: straight.into(),
        }));
    let pixels = render_with_own_renderer(ctx, view, (180.0, 110.0), 1.0, BACKDROP);

    let pixel = |x: u32, y: u32| &pixels.data[((y * pixels.width + x) * 4) as usize..][..4];
    let differ: Vec<_> = (10..50)
        .flat_map(|y| (10..170).map(move |x| (x, y)))
        .filter(|&(x, y)| pixel(x, y) != pixel(x, y + 50))
        .collect();
    assert!(
        differ.is_empty(),
        "{} pixels of the stretched SVG differ from the same circle rasterized at its box, \
         first at {:?}: svg {:?}, raster {:?}",
        differ.len(),
        differ[0],
        pixel(differ[0].0, differ[0].1),
        pixel(differ[0].0, differ[0].1 + 50),
    );
    assert_golden(NAME, adapter, pixels);
}

/// An SVG covering its box is rasterized only where the box shows it, and
/// that part is exactly the middle of the whole (#813).
///
/// A circle crossed by two bars, 40 pixels a side, covering a 160 × 40 box:
/// the box shows its middle quarter. Above, the SVG; below, an
/// `ImageSource::Rgba` of the same document rasterized whole at the covering
/// scale — 320 × 320, at the 2× SVG quality — by resvg directly, and its
/// middle 80 rows cut out by hand. Not to the bit: tiny-skia's antialiasing
/// of a curve moves by sixteenths of coverage with where the pixmap's edge
/// falls, which is ten levels at most here. A crop one raster row out of place
/// is a hundred, at the off-centre bar, which is there for that.
///
/// The SVG's raster is the 320 × 80 it shows rather than the 320 × 320 it is
/// cut from: past the line an SVG is drawn inside the frame, so the worker's,
/// and waiting for it needs `testing`.
#[cfg(all(feature = "svg", feature = "testing"))]
#[test]
fn a_covering_svg_is_the_middle_of_the_same_svg_rasterized_whole() {
    const NAME: &str = "a_covering_svg_is_the_middle_of_the_same_svg_rasterized_whole";
    const TOLERANCE: u8 = 12;
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let svg: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><circle cx="20" cy="20" r="17" fill="#f27340"/><rect x="2" y="17" width="36" height="2" fill="#357ac9"/><rect x="8" y="22" width="24" height="1" fill="#1d1d24"/></svg>"##;

    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default())
        .expect("the SVG parses");
    let mut pixmap = resvg::tiny_skia::Pixmap::new(320, 320).expect("a 320-pixel pixmap");
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(8.0, 8.0),
        &mut pixmap.as_mut(),
    );
    let middle: Vec<u8> = pixmap.pixels()[120 * 320..200 * 320]
        .iter()
        .flat_map(|pixel| {
            let c = pixel.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();

    let tile = |source: ImageSource, fit: ContentFit| {
        box_of(160.0, 40.0)
            .background(Color::rgb(0.92, 0.92, 0.88))
            .child(image(source).content_fit(fit))
    };
    let view = container()
        .background(BACKDROP)
        .padding(10.0)
        .layout(Flex::column().spacing(10.0))
        .child(tile(
            ImageSource::SvgBytes(svg.to_vec().into()),
            ContentFit::Cover,
        ))
        .child(tile(
            ImageSource::Rgba {
                width: 320,
                height: 80,
                pixels: middle.into(),
            },
            ContentFit::Fill,
        ));
    let pixels = render_with_own_renderer(ctx, view, (180.0, 110.0), 1.0, BACKDROP);

    let pixel = |x: u32, y: u32| &pixels.data[((y * pixels.width + x) * 4) as usize..][..4];
    let apart = |x: u32, y: u32| {
        pixel(x, y)
            .iter()
            .zip(pixel(x, y + 50))
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0)
    };
    let (worst, at) = (10..50)
        .flat_map(|y| (10..170).map(move |x| (x, y)))
        .map(|(x, y)| (apart(x, y), (x, y)))
        .max()
        .unwrap();
    assert!(
        worst <= TOLERANCE,
        "the covering SVG is {worst} levels from the middle of the same SVG rasterized \
         whole at {at:?}: svg {:?}, raster {:?}",
        pixel(at.0, at.1),
        pixel(at.0, at.1 + 50),
    );
    assert_golden(NAME, adapter, pixels);
}

/// An 80 × 240 raster, past the line an SVG is drawn inside the frame below:
/// it is the worker's, and waiting for the worker needs `testing`.
#[cfg(all(feature = "svg", feature = "testing"))]
#[test]
fn fractional_svg_keeps_its_vector_aspect() {
    let source = ImageSource::SvgBytes(
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="0.5" height="1.5" viewBox="0 0 0.5 1.5"><rect width="0.5" height="1.5" fill="#f27340"/></svg>"##
            .to_vec()
            .into(),
    );
    let view = container().background(BACKDROP).padding(20.0).child(
        box_of(120.0, 120.0)
            .background(Color::rgb(0.12, 0.16, 0.22))
            .child(image(source).content_fit(ContentFit::Contain)),
    );

    golden(
        "fractional_svg_keeps_its_vector_aspect",
        (160.0, 160.0),
        1.0,
        BACKDROP,
        view,
    );
}

#[cfg(feature = "svg")]
#[test]
fn fractional_svg_fills_its_raster_when_stretched() {
    let Some((ctx, _)) = rasterizer("fractional_svg_fills_its_raster_when_stretched") else {
        return;
    };
    let render = |width: &str, height: &str| {
        let source = ImageSource::SvgBytes(
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\"><rect width=\"100%\" height=\"100%\" fill=\"#f27340\"/></svg>"
            )
            .into_bytes()
            .into(),
        );
        render_with_own_renderer(
            ctx,
            box_of(2.0, 2.0).child(image(source).content_fit(ContentFit::Fill)),
            (2.0, 2.0),
            1.0,
            BACKDROP,
        )
        .data
    };

    let expected = render("1", "1");
    assert_eq!(expected, [242, 115, 64, 255].repeat(4));
    assert_eq!(render("0.6", "1.5"), expected);
    assert_eq!(render("1.5", "0.6"), expected);
}

/// A 514 × 514 raster: the worker's, as the one above is.
#[cfg(all(feature = "svg", feature = "testing"))]
#[test]
fn fractional_svg_fills_a_standalone_texture() {
    let Some((ctx, _)) = rasterizer("fractional_svg_fills_a_standalone_texture") else {
        return;
    };
    let source = ImageSource::SvgBytes(
        br##"<svg xmlns="http://www.w3.org/2000/svg" width="0.5" height="1.5"><rect width="50%" height="100%" fill="#f27340"/><rect x="50%" width="50%" height="100%" fill="#357ac9"/></svg>"##
            .to_vec()
            .into(),
    );
    let pixels = render_with_own_renderer(
        ctx,
        box_of(257.0, 257.0).child(image(source).content_fit(ContentFit::Fill)),
        (257.0, 257.0),
        1.0,
        BACKDROP,
    );
    let pixel = |x, y| &pixels.data[((y * pixels.width + x) * 4) as usize..][..4];
    assert_eq!(&pixel(64, 128)[..3], &[242, 115, 64]);
    assert_eq!(&pixel(192, 128)[..3], &[53, 122, 201]);
    assert_eq!(pixel(256, 128), pixel(192, 128));
}

/// Two clips a quarter turn apart still cut exactly.
///
/// `merge_exact` rewrites the inner clip in the outer's coordinates when
/// the map between them sends a rect to a rect. A quarter turn does — the axes
/// swap rather than lean — but it also sends the top-left corner to the
/// top-right, and `CornerRadii` is four numbers in a fixed order. So the pair
/// used to fall back to the axis-aligned box around each, which for a turned
/// outer clip is 157% larger than the shape and lets the content out on every
/// side (#397).
///
/// Left: the outer clip alone, turned, for the silhouette the others should
/// keep. Middle: a child clip a quarter turn further round. Right: a child
/// mirrored instead, which `Container::scale` reaches with a negative factor
/// and which moves the corners the same way.
///
/// Both children are rounded at one corner only, and at the one corner a
/// quarter turn and a mirror disagree about — so the three cells have to differ
/// from each other as well as from the fallback, which squares all four.
#[test]
fn clips_a_quarter_turn_apart() {
    let content = || {
        container()
            .width(fill())
            .height(fill())
            .background(Color::rgb(0.95, 0.75, 0.25))
    };

    let outer = |child: AnyWidget| {
        box_of(96.0, 96.0)
            .corners(Corners::rounded(22.0))
            .overflow(Overflow::Hidden)
            .rotate(25.0)
            .background(Color::rgb(0.20, 0.22, 0.30))
            .layout(ZStack::new())
            .child(child)
    };

    // The top-*right* corner, and one corner only. A whole rounded edge maps to
    // itself under a mirror and would prove nothing about where corners go; the
    // top-left is no better, since a quarter turn and a mirror-x both send it
    // to the top-right. They part company at this one: the turn sends it to the
    // bottom-right and the mirror to the top-left.
    let inner = |degrees: f32, scale: Scale| {
        box_of(96.0, 96.0)
            .corners(Corners::rounded(CornerRadii {
                top_left: 0.0,
                top_right: 40.0,
                bottom_right: 0.0,
                bottom_left: 0.0,
            }))
            .overflow(Overflow::Hidden)
            .rotate(degrees)
            .scale(scale)
            .layout(ZStack::new())
            .child(content())
            .into_any()
    };

    let view = container()
        .background(BACKDROP)
        .padding(26.0)
        .layout(Flex::row().spacing(26.0))
        .child(outer(content().into_any()))
        .child(outer(inner(90.0, Scale::NONE)))
        .child(outer(inner(0.0, Scale::new(-1.0, 1.0))));

    golden(
        "clips_a_quarter_turn_apart",
        (370.0, 148.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Clips inside clips cut exactly what both of them cut.
///
/// Two clips merge into one rounded rect only where that rect is their
/// intersection; everywhere else the inner keeps its shape and the outer is
/// tested beside it, down a chain (#698). Before, the two were always folded
/// into one, taking the smaller radius at each corner — so a square scroller
/// filling a rounded card squared the card's corners, and any pair one rounded
/// rect cannot describe was drawn as one it could.
///
/// Top row: a rounded card holding a full-size scroller whose rows reach its
/// corners, merged into the card's own shape; a circle over a squircle on the
/// same box, at two radii, merged into the circle, which cuts deeper
/// everywhere; and a circle over a squircle inset from its corners, chained,
/// since the circle's curve crosses the squircle's sides. Bottom row, chained
/// all three: a squircle over a smaller circle on one box, whose corners
/// cross; an outer clip turned 25° over an upright inner one; and an inner
/// clip scaled unevenly, whose corners are ellipses.
#[test]
fn nested_clips_cut_exactly() {
    golden(
        "nested_clips_cut_exactly",
        NESTED_CLIPS_SIZE,
        1.0,
        BACKDROP,
        nested_clips(),
    );
}

/// The same cells at scale 2, where a chain's records carry the surface scale
/// in their maps and a shape given in the wrong units would cut at half or
/// twice its size.
#[test]
fn nested_clips_cut_exactly_at_scale_2x() {
    golden(
        "nested_clips_cut_exactly_at_scale_2x",
        NESTED_CLIPS_SIZE,
        2.0,
        BACKDROP,
        nested_clips(),
    );
}

const NESTED_CLIPS_SIZE: (f32, f32) = (514.0, 270.0);

/// One scene for both scales.
fn nested_clips() -> Container {
    let rows = container()
        .layout(Flex::column())
        .children(ROW_COLOURS.map(|c| swatch(NESTED_CARD, NESTED_CARD / 4.0, c)));
    let content = || {
        container()
            .width(fill())
            .height(fill())
            .background(Color::rgb(0.95, 0.75, 0.25))
    };
    nested_clips_of(&content, rows)
}

const NESTED_CARD: f32 = 96.0;

/// Four colours far enough apart that where one row ends and the next begins,
/// and where a clip cuts either, reads at a glance.
const ROW_COLOURS: [Color; 4] = [
    Color::rgb(0.90, 0.35, 0.25),
    Color::rgb(0.95, 0.75, 0.25),
    Color::rgb(0.30, 0.70, 0.45),
    Color::rgb(0.25, 0.50, 0.90),
];

/// A column of full-width rows `height` tall, in `ROW_COLOURS`, `repeat`
/// times over.
fn colour_rows(height: f32, repeat: usize) -> Container {
    container().layout(Flex::column()).children(
        ROW_COLOURS
            .repeat(repeat)
            .into_iter()
            .map(move |c| container().width(fill()).height(height).background(c)),
    )
}

/// The seven pairs of clips, each cutting `content`; the first cell scrolls
/// `scrolled` instead.
fn nested_clips_of(content: &dyn Fn() -> Container, scrolled: Container) -> Container {
    const CARD: f32 = NESTED_CARD;
    let navy = Color::rgb(0.20, 0.22, 0.30);
    let card = |corners: Corners| {
        box_of(CARD, CARD)
            .corners(corners)
            .overflow(Overflow::Hidden)
            .background(navy)
            .layout(ZStack::new())
    };
    let clip = |w: f32, h: f32, corners: Corners| {
        box_of(w, h)
            .corners(corners)
            .overflow(Overflow::Hidden)
            .layout(ZStack::new())
            .child(content())
    };

    let rows = container()
        .width(fill())
        .height(fill())
        .scroll(Scroll::vertical().visibility(ScrollbarVisibility::Hidden))
        .child(scrolled);

    let merged = container()
        .layout(Flex::row().spacing(26.0))
        .child(card(Corners::rounded(24.0)).child(rows))
        .child(card(Corners::rounded(48.0)).child(clip(CARD, CARD, Corners::squircle(12.0))))
        .child(card(Corners::rounded(48.0)).child(clip(CARD, CARD, Corners::squircle(40.0))))
        .child(card(Corners::rounded(48.0)).padding(8.0).child(clip(
            80.0,
            80.0,
            Corners::squircle(12.0),
        )));
    let chained = container()
        .layout(Flex::row().spacing(26.0))
        .child(card(Corners::squircle(30.0)).child(clip(CARD, CARD, Corners::rounded(20.0))))
        .child(
            card(Corners::rounded(22.0))
                .rotate(25.0)
                .child(clip(CARD, CARD, Corners::rounded(16.0)).rotate(-25.0)),
        )
        .child(
            card(Corners::rounded(24.0))
                .child(clip(CARD, CARD, Corners::rounded(20.0)).scale(Scale::new(1.0, 0.8))),
        );

    container()
        .background(BACKDROP)
        .padding(26.0)
        .layout(Flex::column().spacing(26.0))
        .child(merged)
        .child(chained)
}

/// An image is cut by every clip above it, as a shape is.
///
/// Images draw through the textured quad, which carries its clip on four
/// vertices rather than in an instance, and walks a chain in a shader of its
/// own. The same seven pairs as `nested_clips_cut_exactly`, a checkerboard in
/// each, so a cut the quad gets wrong shows against the one the shapes got
/// right.
#[test]
fn nested_clips_cut_images_exactly() {
    let checks = || {
        box_of(NESTED_CARD, NESTED_CARD)
            .child(image(checkerboard(96, 12)).content_fit(ContentFit::Cover))
    };
    golden(
        "nested_clips_cut_images_exactly",
        NESTED_CLIPS_SIZE,
        1.0,
        BACKDROP,
        nested_clips_of(&checks, checks()),
    );
}

/// A backdrop blur is cut by every clip above it, and so is a frosted text.
///
/// The pass narrows its viewport to the box every clip leaves open and walks
/// the chain per fragment in the composite. Each cell is a pair of clips that
/// cannot be merged, over a frost larger than both. Left: a circle over a
/// squircle inset from its corners. Middle: an outer clip turned 25° over an
/// upright inner one. Right: frosted, stroked lines in a square inset from a
/// rounded card by less than the card's corners reach.
#[test]
fn backdrop_blur_is_cut_by_a_chain_of_clips() {
    let card = || {
        box_of(150.0, 150.0)
            .background(Color::rgba(0.10, 0.10, 0.16, 0.30))
            .translate((-30.0, -30.0))
            .backdrop_blur(BackdropBlur::new(14.0).sources(BackdropSources::SURFACE))
    };
    let frosted = || {
        label("MMMMMM", 22.0)
            .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
            .backdrop_blur(12.0)
            .text_stroke(TextStroke::new(2.0, Color::BLACK))
            .nowrap()
    };
    let clip = |side: f32, corners: Corners| {
        box_of(side, side)
            .corners(corners)
            .overflow(Overflow::Hidden)
            .layout(ZStack::new())
    };
    // A box only lays content out larger than itself along an axis it
    // scrolls, so the inner clip scrolls and the frost overflows it.
    let scroller = |side: f32, corners: Corners| {
        clip(side, corners).scroll(Scroll::both().visibility(ScrollbarVisibility::Hidden))
    };
    let cell = |pair: Container| {
        container()
            .width(120.0)
            .height(180.0)
            .layout(Flex::row().center())
            .child(pair)
            .into_any()
    };
    let lines = container()
        .width(200.0)
        .translate((-10.0, -6.0))
        .layout(Flex::column().spacing(2.0))
        .children([frosted(), frosted(), frosted(), frosted()]);

    let view = container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes(360.0, 13, 14.0).into_any(),
            container()
                .width(fill())
                .height(fill())
                .layout(Flex::row())
                .children([
                    cell(
                        clip(96.0, Corners::rounded(48.0))
                            .padding(8.0)
                            .child(scroller(80.0, Corners::squircle(12.0)).child(card())),
                    ),
                    cell(
                        clip(96.0, Corners::rounded(22.0)).rotate(25.0).child(
                            scroller(96.0, Corners::rounded(16.0))
                                .rotate(-25.0)
                                .child(card()),
                        ),
                    ),
                    cell(
                        clip(96.0, Corners::rounded(30.0))
                            .padding(4.0)
                            .child(scroller(88.0, Corners::rounded(0.0)).child(lines)),
                    ),
                ])
                .into_any(),
        ]);

    golden(
        "backdrop_blur_is_cut_by_a_chain_of_clips",
        (360.0, 180.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// A text is cut by every clip above it, as a shape is.
///
/// Text has two paths and both have to hear about a chain. Glyphon takes four
/// integers, so it is given the box every clip leaves open, and a text any one
/// of the clips would cut differently from its box goes to the quad, which
/// walks the chain in its shader. The same seven pairs as
/// `nested_clips_cut_exactly`, each holding four lines that run out of it on
/// the right and reach its corners on the left — so every cell is cut by a
/// shape, and every cell goes to the quad.
#[test]
fn nested_clips_cut_text_exactly() {
    let lines = || {
        container().layout(Flex::column()).children(
            ["MMMMMMMMMM", "WWWWWWWWWW", "MMMMMMMMMM", "WWWWWWWWWW"]
                .map(|line| box_of(200.0, NESTED_CARD / 4.0).child(label(line, 20.0).nowrap())),
        )
    };
    golden(
        "nested_clips_cut_text_exactly",
        NESTED_CLIPS_SIZE,
        1.0,
        BACKDROP,
        nested_clips_of(&lines, lines()),
    );
}

/// A text is clipped by the same shape a rectangle is, and follows it through
/// a rotation.
///
/// The mirror of `clipped_images`, and the half of clipping that was still a
/// box. Every other pipeline tests a fragment in the clip's own space; text
/// took `PlacedShape::world_aabb` and was cut by the upright box around the
/// shape, so a turned scroller let its text out at the corners — over an 80%
/// larger area at 20 degrees (#405).
///
/// Left: upright, where the clip and its box are the same thing — the control,
/// and the one cell glyphon draws, since only a transformed text takes the
/// quad. Middle: the same text in the same clip, turned 30 degrees, so the cut
/// has to follow the turned edge rather than the box. Right: turned the other
/// way *and* a squircle, because the quad clip carries a curvature and a corner
/// is where a box and a shape differ most — an upright squircle would have gone
/// to glyphon and tested none of it.
///
/// Each line is long enough to run out of its clip on both sides, so the cut is
/// what the picture is of.
#[test]
fn clipped_text() {
    let clipped = |corners: Corners, degrees: f32| {
        box_of(96.0, 96.0)
            .corners(corners)
            .background(Color::rgb(0.18, 0.20, 0.28))
            .overflow(Overflow::Hidden)
            .rotate(degrees)
            // A box only lays content out larger than itself along an axis it
            // scrolls, so the overflow the clip cuts is the content's own.
            .scroll(Scroll::horizontal().visibility(ScrollbarVisibility::Hidden))
            .child(
                container()
                    .height(96.0)
                    .layout(Flex::column().main_alignment(MainAlignment::Center))
                    // Each line is about twice the width of the clip, so every
                    // one of them runs out on both sides. A text that fits its
                    // clip proves nothing about where the clip's edge is.
                    .child(nowrap_line("MMMMMMMM"))
                    .child(nowrap_line("WWWWWWWW"))
                    .child(nowrap_line("MMMMMMMM")),
            )
    };

    fn nowrap_line(content: &'static str) -> Container {
        container()
            .width(220.0)
            .child(label(content, 26.0).nowrap())
    }

    let view = container()
        .background(BACKDROP)
        .padding(30.0)
        .layout(Flex::row().spacing(30.0))
        .child(clipped(Corners::rounded(16.0), 0.0))
        .child(clipped(Corners::rounded(16.0), 30.0))
        .child(clipped(Corners::squircle(28.0), -20.0));

    golden("clipped_text", (408.0, 156.0), 1.0, BACKDROP, view);
}

/// An upright text in an upright rounded card, which glyphon cannot cut.
///
/// The everyday half of #405, and the one that has nothing to do with
/// rotation. `TextBounds` is four integers, so the only clip glyphon can
/// honour is an upright rectangle — and a rounded card *is* upright, so
/// nothing about the text or the container looked like the transformed case
/// that was fixed first. The box around the card squares off its four
/// corners, and any glyph reaching into one showed outside the card it is in.
///
/// A radius of 34 on a 130-wide card, and lines long enough to run out of it
/// on both sides at the height where the corner is deepest. Left: the corners
/// at the top, where two lines reach them. Right: the same card turned 12
/// degrees, so the box is wrong along every edge rather than only at the
/// corners — the two failures are different sizes and this shows both.
#[test]
fn text_is_cut_by_the_corners_of_its_card() {
    let card = |degrees: f32| {
        box_of(130.0, 96.0)
            .corners(Corners::rounded(34.0))
            .background(Color::rgb(0.18, 0.20, 0.28))
            .overflow(Overflow::Hidden)
            .rotate(degrees)
            .layout(Flex::column().main_alignment(MainAlignment::Center))
            .child(wide_line("MMMMMM"))
            .child(wide_line("WWWWWW"))
            .child(wide_line("MMMMMM"))
    };

    fn wide_line(content: &'static str) -> Container {
        container()
            .width(260.0)
            .child(label(content, 28.0).nowrap())
    }

    let view = container()
        .background(BACKDROP)
        .padding(28.0)
        .layout(Flex::row().spacing(28.0))
        .child(card(0.0))
        .child(card(12.0));

    golden(
        "text_is_cut_by_the_corners_of_its_card",
        (372.0, 152.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// A label squeezed into a box shorter than itself is cut by its card, not by
/// its box, whichever path draws it.
///
/// Each card holds a label 28 tall in a box 10 tall, as a panel that closes
/// squeezes it. Left: square corners, so glyphon draws it and the card alone
/// cuts it. Middle: corners that reach its letters, which send it to the quad
/// path. Right: the card turned, which does too. The quad used to shape the
/// label in its box's height and cut every letter at the box's bottom edge
/// (#913); all three show the whole line.
#[test]
fn a_squeezed_label_is_cut_by_its_card_not_its_box() {
    let card = |corners: f32, degrees: f32| {
        box_of(120.0, 56.0)
            .corners(Corners::rounded(corners))
            .background(Color::rgb(0.18, 0.20, 0.28))
            .overflow(Overflow::Hidden)
            .rotate(degrees)
            .padding(6.0)
            .child(container().height(10.0).child(label("Mgyp", 28.0).nowrap()))
    };

    let view = container()
        .background(BACKDROP)
        .padding(24.0)
        .layout(Flex::row().spacing(24.0))
        .child(card(0.0, 0.0))
        .child(card(20.0, 0.0))
        .child(card(0.0, 8.0));

    golden(
        "a_squeezed_label_is_cut_by_its_card_not_its_box",
        (456.0, 104.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Letters set on lines shorter than they are reach past them, above the
/// first and below the last, whichever path draws them.
///
/// Two lines of 32-pixel letters set 19 apart, an accent on the first and
/// descenders on the second. Left: glyphon. Middle: corners that send them to
/// the quad path. Right: turned. The quad's texture was as tall as the lines
/// and a fixed padding, and cut the accent's top and the descenders' bottom.
#[test]
fn tightly_set_lines_keep_their_overhang() {
    let card = |corners: f32, degrees: f32| {
        box_of(120.0, 96.0)
            .corners(Corners::rounded(corners))
            .background(Color::rgb(0.18, 0.20, 0.28))
            .overflow(Overflow::Hidden)
            .rotate(degrees)
            .padding([20.0, 12.0])
            .child(
                container()
                    .width(96.0)
                    .child(label("ÁÉ gyp", 32.0).line_height(LineHeight::Relative(0.6))),
            )
    };

    let view = container()
        .background(BACKDROP)
        .padding(24.0)
        .layout(Flex::row().spacing(24.0))
        .child(card(0.0, 0.0))
        .child(card(40.0, 0.0))
        .child(card(0.0, 8.0));

    golden(
        "tightly_set_lines_keep_their_overhang",
        (456.0, 144.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Two cards over stripes, one upright and one turned, each filtering the
/// surface's own content through its own shape.
///
/// The stripes are drawn by the scene because `SURFACE` blurs what is already
/// on the target, and over an empty background there is nothing to see. Each
/// card's border marks the shape; the blurred area is the mask. Where the two
/// come apart, they have come apart.
fn frosted_cards() -> Container {
    let stripes = stripes(360.0, 14, 14.0);

    let case = |degrees: f32| {
        container()
            .width(180.0)
            .height(180.0)
            .layout(Flex::row().center())
            .child(
                box_of(110.0, 70.0)
                    .corners(16.0)
                    .background(Color::rgba(0.10, 0.10, 0.16, 0.35))
                    .border(2.0, Color::rgba(1.0, 1.0, 1.0, 0.55))
                    .rotate(degrees)
                    .backdrop_blur(BackdropBlur::new(12.0).sources(BackdropSources::SURFACE)),
            )
            .into_any()
    };

    container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes.into_any(),
            container()
                .width(fill())
                .height(fill())
                .layout(Flex::row())
                .children([case(0.0), case(25.0)])
                .into_any(),
        ])
}

/// A backdrop blur is filtered to the shape the container drew, and follows it
/// through a rotation.
///
/// **No golden drew a backdrop blur at all before this.** The whole pass — the
/// offscreen target, the downsample, the two gaussian passes, the masked
/// composite — was watched by nobody, which is how `BackdropRegion` came to
/// carry a rect, four radii and no transform without anything objecting.
#[test]
fn backdrop_blur_follows_its_shape() {
    golden(
        "backdrop_blur_follows_its_shape",
        (360.0, 180.0),
        1.0,
        BACKDROP,
        frosted_cards(),
    );
}

/// The same two cards at scale 2.
///
/// The mask's shape and the map that reaches it have to agree about their
/// units, and at scale 1 every wrong pairing agrees by accident. Here they do
/// not: a shape given in physical pixels against a map landing in logical ones
/// is out by a factor of two, the SDF reads inside everywhere it is asked, and
/// the frost fills the whole viewport — which is the bounding box, which is the
/// thing all of this exists to stop, back again on every HiDPI screen.
///
/// One scene for both, so "the same two cards" stays true when either is
/// edited.
#[test]
fn backdrop_blur_follows_its_shape_at_scale_2x() {
    golden(
        "backdrop_blur_follows_its_shape_at_scale_2x",
        (360.0, 180.0),
        2.0,
        BACKDROP,
        frosted_cards(),
    );
}

/// A frosted panel drawn at half its size is the picture of one half the size,
/// glass and all: its blur is in its own units, as its corners and border are.
///
/// Held against each other and not against a reference, which says what is
/// meant: a radius that ignored the transform would frost the first as a panel
/// twice its size.
#[test]
fn a_backdrop_blur_shrinks_with_its_panel() {
    let name = "a_backdrop_blur_shrinks_with_its_panel";
    let Some((ctx, _)) = rasterizer(name) else {
        return;
    };
    // `k` times every length the panel has, drawn at `1 / k` of that.
    let scene = |k: f32| {
        let panel = box_of(80.0 * k, 60.0 * k)
            .corners(12.0 * k)
            .border(2.0 * k, Color::rgba(1.0, 1.0, 1.0, 0.55))
            .scale(1.0 / k)
            .backdrop_blur(BackdropBlur::new(8.0 * k).sources(BackdropSources::SURFACE));
        container()
            .width(fill())
            .height(fill())
            .layout(ZStack::new().align(Alignment::CENTER))
            .child(stripes(200.0, 14, 14.0))
            .child(panel)
    };
    let draw = |k| render_with_own_renderer(ctx, scene(k), (200.0, 160.0), 1.0, BACKDROP);
    let as_written = draw(1.0);
    for k in [2.0, 0.5] {
        if let Some(report) = differences(&format!("{name}.{k}"), &as_written, &draw(k)) {
            panic!("a panel {k} times the size, drawn at 1 / {k}, is frosted otherwise: {report}");
        }
    }
}

/// A backdrop blur is cut by its scroller's shape, not by the box around it.
///
/// The backdrop pass was the last consumer to test a clip as four numbers.
/// Every other pipeline carries a clip as a `PlacedShape` and tests the
/// fragment in the clip's own space; this one narrowed its viewport to
/// `world_aabb` and stopped there, so a frosted card in the corner of a rounded
/// scroller blurred the corner the scroller had not drawn, and a turned
/// scroller leaked by the same 73% that motivated #198 (#401).
///
/// Each cell is a card larger than its scroller, so the blur runs at the clip
/// on every side and the cut is the picture. Left: a rounded scroller, where
/// the corners are what a box gets wrong. Right: the same, turned 20°, where
/// the whole outline is.
#[test]
fn backdrop_blur_is_cut_by_its_scroller() {
    golden(
        "backdrop_blur_is_cut_by_its_scroller",
        (360.0, 180.0),
        1.0,
        BACKDROP,
        scrollers(),
    );
}

/// One scene for both scales, so "the same two scrollers" stays true when
/// either is edited.
fn scrollers() -> Container {
    // Shifted up and to the left so it juts out of the scroller on those sides
    // as well as the others. A card the layout has already fitted inside its
    // clip leaves the clip nothing to narrow, and the narrowing is what a
    // viewport is.
    let card = || {
        box_of(150.0, 150.0)
            .background(Color::rgba(0.10, 0.10, 0.16, 0.30))
            .translate((-34.0, -30.0))
            .backdrop_blur(BackdropBlur::new(14.0).sources(BackdropSources::SURFACE))
    };

    let scroller = |degrees: f32| {
        container()
            .width(180.0)
            .height(180.0)
            .layout(Flex::row().center())
            .child(
                box_of(104.0, 104.0)
                    .corners(Corners::rounded(34.0))
                    .overflow(Overflow::Hidden)
                    .rotate(degrees)
                    .border(2.0, Color::rgba(1.0, 1.0, 1.0, 0.75))
                    .layout(ZStack::new())
                    .child(card()),
            )
            .into_any()
    };

    container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes(360.0, 13, 14.0).into_any(),
            container()
                .width(fill())
                .height(fill())
                .layout(Flex::row())
                .children([scroller(0.0), scroller(20.0)])
                .into_any(),
        ])
}

/// The same two scrollers at scale 2.
///
/// The clip arrives logical, like the shape beside it, and the pass carries the
/// surface scale itself — so the viewport is narrowed by `clip * scale` and the
/// fragment is carried back by a map with the scale already folded in. Two
/// conventions, and at scale 1 every wrong pairing of them agrees.
///
/// Neither scroller sits at the origin, which is the other half: a clip whose
/// corner is at zero scales the same whether the factor is applied or divided.
#[test]
fn backdrop_blur_is_cut_by_its_scroller_at_scale_2x() {
    golden(
        "backdrop_blur_is_cut_by_its_scroller_at_scale_2x",
        (360.0, 180.0),
        2.0,
        BACKDROP,
        scrollers(),
    );
}

/// A frosted text is cut by its scroller's shape too, and so is its contour.
///
/// The clip reaches three fragment shaders, not one: `fs_composite` cuts a
/// container's blur, `fs_composite_mask` cuts a text's, and `fs_outline` cuts
/// the contour dilated around it. `backdrop_blur_is_cut_by_its_scroller` covers
/// the first. This covers the other two, and it has to exist rather than being
/// a third cell there, because the only frosted text in a clip anywhere else is
/// in an **upright square** one — the single placement where a clip's shape and
/// the box around it are the same picture, so nothing there could tell them
/// apart.
///
/// Left: a turned scroller, where the box leaks four corner triangles. Right: a
/// rounded one, where it leaks four corners. Both texts carry a stroke, so the
/// contour runs at the clip as well — a clip that stopped a frost but not the
/// stroke on it would be two halves of one effect disagreeing.
#[test]
fn frosted_text_is_cut_by_its_scroller() {
    let frosted = || {
        label("MMMM", 22.0)
            .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
            .backdrop_blur(12.0)
            .text_stroke(TextStroke::new(2.0, Color::BLACK))
            .nowrap()
    };

    let scroller = |corners: Corners, degrees: f32| {
        container()
            .width(180.0)
            .height(180.0)
            .layout(Flex::row().center())
            .child(
                box_of(84.0, 84.0)
                    .corners(corners)
                    .overflow(Overflow::Hidden)
                    .rotate(degrees)
                    // A box only lays content out larger than itself along an axis it
                    // scrolls, so the overflow the clip cuts is the content's own.
                    .scroll(Scroll::horizontal().visibility(ScrollbarVisibility::Hidden))
                    .child(
                        container().height(84.0).layout(Flex::row().center()).child(
                            container()
                                .width(150.0)
                                .layout(Flex::column().spacing(2.0))
                                .child(frosted())
                                .child(frosted())
                                .child(frosted()),
                        ),
                    ),
            )
            .into_any()
    };

    let view = container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes(360.0, 13, 14.0).into_any(),
            container()
                .width(fill())
                .height(fill())
                .layout(Flex::row())
                .children([
                    scroller(Corners::rounded(8.0), 25.0),
                    scroller(Corners::rounded(40.0), 0.0),
                ])
                .into_any(),
        ]);

    golden(
        "frosted_text_is_cut_by_its_scroller",
        (360.0, 180.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// A backdrop blur cut by the three corner curvatures that are not a circle.
///
/// `backdrop_blur_follows_its_shape` uses `corners(16.0)` — `Corners::rounded`,
/// k = 1. The backdrop composite read the curvature as `max(k, 0.05) * 2` where
/// the shape shader and the quad shader read `pow(2, k)`, and those two
/// expressions agree at exactly k = 1 and k = 2 — `rounded` and `squircle`, the
/// two a scenario reaches for. So #403 sat under every picture there was.
///
/// These are the three that tell them apart: a **bevel** (k = 0), where the
/// wrong reading gives n = 0.1 and blurs a deep concave notch inside an
/// octagonal border; a **scoop** (k = −1), which the backdrop had no concave
/// branch for at all; and a k of 0.5 between the two agreeing points, because
/// `Corners` interpolates and an animation sweeps k continuously rather than
/// landing on the constants.
///
/// Each card's border marks the shape, drawn by the shape shader; the blurred
/// area is the backdrop's own idea of it. The two read one `curvature` and have
/// to make one corner out of it.
#[test]
fn backdrop_blur_follows_every_curvature() {
    let case = |corners: Corners| {
        container()
            .width(150.0)
            .height(150.0)
            .layout(Flex::row().center())
            .child(
                box_of(110.0, 110.0)
                    .corners(corners)
                    .background(Color::rgba(0.10, 0.10, 0.16, 0.35))
                    .border(2.0, Color::rgba(1.0, 1.0, 1.0, 0.75))
                    .backdrop_blur(BackdropBlur::new(12.0).sources(BackdropSources::SURFACE)),
            )
            .into_any()
    };

    let view = container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes(450.0, 11, 14.0).into_any(),
            container()
                .width(fill())
                .height(fill())
                .layout(Flex::row())
                .children([
                    case(Corners::bevel(34.0)),
                    case(Corners::superellipse(34.0, 0.5)),
                    case(Corners::scoop(34.0)),
                ])
                .into_any(),
        ]);

    golden(
        "backdrop_blur_follows_every_curvature",
        (450.0, 150.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// A frosted text over the same stripes, at rest and under three transforms.
///
/// The glyphs are the window: what they cover shows the backdrop blurred, and
/// their own colour is the tint over it. The coverage mask is rasterized in the
/// text's own space, so whether it follows the letters through a transform is
/// exactly what these four cells put side by side.
///
/// The turned one carries a stroke as well. Over frost a stroke is a true
/// contour, dilated from the same mask — so it is the one part of the effect
/// measured in mask texels rather than read from them, and it would sit at the
/// wrong width or in the wrong place if that space were got wrong.
///
/// The sixth wraps, which is the only way to catch the mask and the glyphs
/// being shaped in different buffers — see the comment on the cell.
///
/// The fifth is a text too wide for the box it is in, so the frost's viewport
/// is cut on every side. That case used to be carried by a `mask_rect` uniform
/// re-mapping the clipped viewport onto the mask's uv, and the uniform is gone
/// — a fragment's place in the text's own space already accounts for the cut.
/// Nothing watched it before, which is how four deleted floats could have been
/// four deleted floats and a defect.
fn frosted_labels() -> Container {
    let stripes = stripes(576.0, 12, 15.0);

    let cell = |label: Text, place: fn(Container) -> Container| {
        place(
            container()
                .width(96.0)
                .height(180.0)
                .layout(Flex::row().center())
                .child(label.nowrap()),
        )
        .into_any()
    };

    // The one cell that wraps, and the only kind that can tell two shapings
    // apart: a single line breaks nowhere, so it agrees with anything. The mask
    // is shaped separately from the glyphs over it, and a transformed text is
    // drawn by a different shaper than an untransformed one — with the mask
    // following the wrong one, the frost here wrapped a glyph later than the
    // letters did and left a frosted `g` floating where no letter was.
    let wrapping = |label: Text, place: fn(Container) -> Container| {
        place(
            container()
                .width(96.0)
                .height(180.0)
                .layout(Flex::row().center())
                .child(container().width(72.0).child(label.wrap(true))),
        )
        .into_any()
    };

    let frosted = || {
        label("Ag", 34.0)
            .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
            .backdrop_blur(14.0)
    };

    // The frost's viewport runs past this box on every side, and the clip is
    // what stops it. Nothing else here cuts a viewport.
    let scrolled = container()
        .width(96.0)
        .height(180.0)
        .layout(Flex::row().center())
        .child(
            container()
                .width(58.0)
                .height(30.0)
                .overflow(Overflow::Hidden)
                .layout(Flex::row().center())
                .child(frosted().nowrap()),
        );

    container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes.into_any(),
            container()
                .width(fill())
                .height(fill())
                .layout(Flex::row())
                .children([
                    cell(frosted(), |c| c),
                    cell(frosted(), |c| c.scale(1.6)),
                    cell(frosted(), |c| c.scale((0.7, 1.8))),
                    cell(
                        frosted().text_stroke(TextStroke::new(2.0, Color::BLACK)),
                        |c| c.rotate(30.0),
                    ),
                    scrolled.into_any(),
                    wrapping(
                        label("Ag gj", 30.0)
                            .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                            .backdrop_blur(14.0),
                        |c| c.scale(1.3),
                    ),
                ])
                .into_any(),
        ])
}

/// A frosted text keeps its frost under a scale and a rotation.
///
/// Before this the renderer refused the job outright for anything but a
/// translation, so three of these four cells showed sharp letters over a sharp
/// backdrop — the effect absent rather than wrong, and absent in exactly the
/// transforms a hover or an `animate_transform` reaches for (#199).
#[test]
fn frosted_text_follows_its_letters() {
    golden(
        "frosted_text_follows_its_letters",
        (576.0, 180.0),
        1.0,
        BACKDROP,
        frosted_labels(),
    );
}

/// The same four at scale 2.
///
/// The mask's frame is logical and the map that reaches it folds the surface
/// scale in, the way a container's shape does; the glyph origin inside the mask
/// is in texels, which is a third unit again. At scale 1 two of the three agree
/// by accident.
#[test]
fn frosted_text_follows_its_letters_at_scale_2x() {
    golden(
        "frosted_text_follows_its_letters_at_scale_2x",
        (576.0, 180.0),
        2.0,
        BACKDROP,
        frosted_labels(),
    );
}

/// A text that wraps, at scale 2, over a box narrow enough to force the break.
///
/// Nothing in this file wrapped before — every label is one line, and one line
/// agrees with any shaping buffer, which is how the buffer rule came to be
/// unwatched. A text is shaped in the width it was laid out in, taken to
/// physical pixels by the scale, and a mutation of that arithmetic passed the
/// whole suite.
///
/// At scale 2 rather than 1 because that is where the scale in it is legible:
/// at scale 1 the multiply is indistinguishable from half a dozen wrong rules.
/// A box narrower than 200 logical pixels, which used to be a floor on the
/// width, is `a_wrapped_text_is_drawn_on_the_lines_it_was_measured_on`'s.
#[test]
fn text_wraps_where_the_box_ends_at_scale_2x() {
    let view = container()
        .background(BACKDROP)
        .padding(12.0)
        .layout(Flex::column().spacing(10.0))
        .child(
            container()
                .width(260.0)
                .child(label("wrap this line where the box ends", 20.0).wrap(true)),
        )
        .child(
            container()
                .width(210.0)
                .child(label("and this one sooner, being narrower", 16.0).wrap(true)),
        );

    golden(
        "text_wraps_where_the_box_ends_at_scale_2x",
        (290.0, 220.0),
        2.0,
        BACKDROP,
        view,
    );
}

/// A frosted text centred over sixteen upright bars, 160 wide.
///
/// Upright, where `stripes` lays them flat: a frost that slid along its line
/// would blur the same flat bar it blurred before, and only bars standing
/// across the line tell the two places apart.
fn frosted_over_bars(height: f32, frosted: impl Widget + 'static) -> Container {
    let bars: Vec<AnyWidget> = (0..16)
        .map(|i| {
            let colour = if i % 2 == 0 {
                Color::rgb(0.85, 0.35, 0.30)
            } else {
                Color::rgb(0.15, 0.45, 0.85)
            };
            swatch(10.0, height, colour).into_any()
        })
        .collect();
    container()
        .width(160.0)
        .height(height)
        .layout(ZStack::new())
        .child(container().layout(Flex::row()).children(bars))
        .child(
            container()
                .width(160.0)
                .height(fill())
                .layout(
                    Flex::column()
                        .main_alignment(MainAlignment::Center)
                        .cross_alignment(CrossAlignment::Center),
                )
                .child(frosted),
        )
}

/// Texts aligned across their own boxes, each box painted behind its text so
/// the picture says what the line was aligned against.
///
/// Every box is narrower than 200 logical pixels, the width an upright text
/// was once shaped in, and a hugging box is narrower than the width its text
/// was laid out in too, which is the case that matters: a line centred in
/// either rather than in its box sits visibly right of centre, and a line never
/// aligned hangs from the left edge. The cells, top to bottom on the left:
/// a wrapped text, whose box is its widest line; two paragraphs split by an
/// explicit newline; a single line stretched wider than itself, centred and
/// then at the end; and a justified one. On the right, the two other paths a
/// text is shaped by — a frosted text, whose frost is shaped apart from its
/// letters and has to break and align its lines where they do, and a turned
/// card, which is drawn as a quad.
fn aligned_labels() -> Container {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);

    // A box that hugs its text, so its background is the text's own box.
    let hugged = |label: Text| container().background(INK).child(label);
    // A box the text is stretched across, which is the text's box too.
    let stretched = |label: Text| {
        container()
            .width(170.0)
            .background(INK)
            .layout(Flex::column().cross_alignment(CrossAlignment::Stretch))
            .child(label)
    };
    let centred = |content: &str| label(content, 16.0).align(TextAlign::Center);

    let left = container()
        .width(180.0)
        .layout(
            Flex::column()
                .spacing(10.0)
                .cross_alignment(CrossAlignment::Center),
        )
        .child(
            container()
                .width(150.0)
                .child(hugged(centred("every line of this one is centred"))),
        )
        .child(hugged(centred("one paragraph\nand then two")))
        .child(stretched(centred("centred")))
        .child(stretched(label("at the end", 16.0).align(TextAlign::End)))
        .child(stretched(
            label("justified from edge to edge of it", 16.0).align(TextAlign::Justified),
        ));

    let turned = container()
        .width(150.0)
        .rotate(12.0)
        .child(hugged(centred("turned, and still centred")));

    let frosted = frosted_over_bars(
        110.0,
        container().width(150.0).child(
            label("frost under each of its lines", 22.0)
                .align(TextAlign::Center)
                .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                .backdrop_blur(10.0),
        ),
    );

    container()
        .background(BACKDROP)
        .padding(12.0)
        .layout(Flex::row().spacing(16.0))
        .child(left)
        .child(
            container()
                .layout(
                    Flex::column()
                        .spacing(30.0)
                        .cross_alignment(CrossAlignment::Center),
                )
                .padding([14.0, 0.0])
                // The frost first, for the layout this picture was drawn
                // with. A frost painted after a turned card is
                // `frost_survives_a_turned_sibling`'s to watch.
                .child(frosted)
                .child(turned),
        )
}

#[test]
fn text_aligns_within_its_own_box() {
    golden(
        "text_aligns_within_its_own_box",
        (380.0, 290.0),
        1.0,
        BACKDROP,
        aligned_labels(),
    );
}

/// The same at a scale the widths are not a whole multiple of, where a line
/// shaped anywhere but the width it was measured in is most likely to break
/// where the measurer did not.
#[test]
fn text_aligns_within_its_own_box_at_scale_1_5x() {
    golden(
        "text_aligns_within_its_own_box_at_scale_1_5x",
        (380.0, 290.0),
        1.5,
        BACKDROP,
        aligned_labels(),
    );
}

/// A text whose box fits its only line is drawn the same whatever its
/// alignment: there is no room for a line to move into.
///
/// Held against the start-aligned picture rather than a file, because the claim
/// is that the two are the same — on every path a text can take, which is why
/// one of them is turned.
#[test]
fn an_alignment_moves_nothing_in_a_box_that_fits() {
    let Some((ctx, _)) = rasterizer("an_alignment_moves_nothing_in_a_box_that_fits") else {
        return;
    };

    let view = |align: TextAlign| {
        container()
            .background(BACKDROP)
            .padding(12.0)
            // Not stretched: a stretched box is wider than its line, which is
            // the case the property is for.
            .layout(
                Flex::column()
                    .spacing(12.0)
                    .cross_alignment(CrossAlignment::Start),
            )
            .child(label("fits", 18.0).align(align))
            .child(
                container()
                    .rotate(20.0)
                    .child(label("fits, turned", 18.0).align(align)),
            )
    };
    let draw = |align| render_with_own_renderer(ctx, view(align), (180.0, 110.0), 1.0, BACKDROP);

    let start = draw(TextAlign::Start);
    for align in [TextAlign::Center, TextAlign::End, TextAlign::Justified] {
        let other = draw(align);
        let moved = start
            .data
            .iter()
            .zip(&other.data)
            .filter(|(a, b)| a.abs_diff(**b) > TOLERANCE)
            .count();
        if moved > 0 {
            let dir = failures_dir();
            write_png(&dir.join("fits.start.png"), &start);
            write_png(&dir.join(format!("fits.{align:?}.png")), &other);
            write_png(
                &dir.join(format!("fits.{align:?}.diff.png")),
                &diff_image(&start, &other),
            );
        }
        assert_eq!(
            moved, 0,
            "{align:?} moved {moved} channels of a text that fits"
        );
    }
}

/// The same composition at scale 2. Every radius, border width and shadow
/// extent is scaled in the shader rather than in layout, so a HiDPI bug is
/// invisible to every test that does not render at a scale factor.
#[test]
fn hidpi_at_scale_2x() {
    let view = container()
        .background(BACKDROP)
        .padding(12.0)
        .layout(Flex::row().spacing(12.0))
        .child(
            swatch(80.0, 60.0, Color::rgb(0.30, 0.55, 0.95))
                .corners(16.0)
                .border(2.0, Color::WHITE),
        )
        .child(
            swatch(80.0, 60.0, Color::WHITE)
                .corners(Corners::squircle(16.0))
                .shadow(common::LADDER[3]),
        );

    golden("hidpi_at_scale_2x", (200.0, 84.0), 2.0, BACKDROP, view);
}

/// A sibling of the scenario above at scale 1.5, where the scale is not an
/// integer.
///
/// Not the same composition, and deliberately so: every number in it is odd
/// and there is a label the other has not got. Radii, border widths and shadow
/// extents are scaled in the shader and glyphs are rasterised at `font_size *
/// scale`; at 2 every one of those lands on a whole physical pixel, so a
/// half-pixel error there is invisible. Nothing lands on one here. The surface
/// is 201x85 logical — 301.5 x 127.5 physical, rounded halfway away from zero
/// — and the padding, spacing and sizes are odd, so each edge falls between
/// two pixels rather than on one.
///
/// This is the scale the compositor used to round up to 2 and downscale from,
/// which no golden could see: the pixels were right for a scale of 2 and the
/// screen was not showing them at 2.
#[test]
fn hidpi_at_scale_1_5x() {
    let view = container()
        .background(BACKDROP)
        .padding(11.0)
        .layout(Flex::row().spacing(13.0))
        .child(
            swatch(81.0, 63.0, Color::rgb(0.30, 0.55, 0.95))
                .corners(15.0)
                .border(3.0, Color::WHITE),
        )
        .child(
            container()
                .layout(Flex::column().spacing(7.0))
                .child(
                    swatch(83.0, 35.0, Color::WHITE)
                        .corners(Corners::squircle(15.0))
                        .shadow(common::LADDER[3]),
                )
                .child(label("1.5", 21.0)),
        );

    golden("hidpi_at_scale_1_5x", (201.0, 85.0), 1.5, BACKDROP, view);
}

/// Text as glyphon draws it: axis-aligned, several sizes on one surface. This
/// is the path every label takes until something transforms it.
#[test]
fn text_at_rest() {
    let view = container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::column().spacing(10.0))
        .child(label("Guido", 28.0))
        .child(label("layer shell", 18.0))
        .child(label("0123456789", 13.0))
        .child(
            box_of(200.0, 44.0)
                .background(Color::rgb(0.20, 0.30, 0.45))
                .corners(8.0)
                .padding(10.0)
                .child(label("on a card", 16.0)),
        );

    golden("text_at_rest", (240.0, 190.0), 1.0, BACKDROP, view);
}

/// Text under a transform, which is a pipeline of its own: rasterised to a
/// texture and drawn as a quad rather than handed to glyphon. Until this
/// scenario existed, no golden had put a glyph through it.
///
/// The angles stop short of 90° and 270°, which `text_at_right_angles` covers
/// on their own. At exactly those two the
/// glyphs vanish — #218, measured across eighty angles and reproduced nowhere
/// else, not at 89.9° and not at 90.1°.
#[test]
fn text_transformed() {
    let card = |degrees: f32| {
        box_of(150.0, 46.0)
            .background(Color::rgb(0.18, 0.20, 0.28))
            .corners(6.0)
            .padding(8.0)
            .rotate(degrees)
            .child(label("rotated", 16.0))
    };

    let view = container()
        .background(BACKDROP)
        .padding(30.0)
        .layout(Flex::column().spacing(30.0))
        .child(
            container()
                .layout(Flex::row().spacing(40.0))
                .child(card(0.0))
                .child(card(30.0)),
        )
        .child(
            container()
                .layout(Flex::row().spacing(40.0))
                .child(card(135.0))
                .child(card(180.0)),
        )
        .child(
            box_of(150.0, 46.0)
                .background(Color::rgb(0.28, 0.18, 0.24))
                .corners(6.0)
                .padding(8.0)
                .scale(1.4)
                .child(label("scaled", 16.0)),
        );

    golden("text_transformed", (440.0, 320.0), 1.0, BACKDROP, view);
}

/// The quarter turns, which drew nothing at all until #218 was fixed.
///
/// `a` and `d` are both `cos θ` for a rotation, so the shortcut that skips text
/// scaled to nothing read a quarter turn as a collapse and threw the glyphs
/// away — at exactly 90° and 270° and nowhere else, not at 89.9° and not at
/// 90.1°, which is how it survived every angle anybody happened to try.
#[test]
fn text_at_right_angles() {
    let card = |degrees: f32| {
        box_of(150.0, 46.0)
            .background(Color::rgb(0.18, 0.20, 0.28))
            .corners(6.0)
            .padding(8.0)
            .rotate(degrees)
            .child(label("quarter", 16.0))
    };

    // A card 150 long stands 150 tall once it is turned, so the surface is
    // sized for the turn and the cards are centred in it. A golden that crops
    // its own subject watches less than it appears to.
    let view = container()
        .background(BACKDROP)
        .width(360.0)
        .height(220.0)
        .layout(Flex::row().spacing(40.0).center())
        .child(card(90.0))
        .child(card(270.0));

    golden("text_at_right_angles", (360.0, 220.0), 1.0, BACKDROP, view);
}

/// Everything a container draws, at a fraction of its alpha.
///
/// Each cell is one thing to fade — a fill, a border with nothing inside it, a
/// shadow and the fill that casts it, a gradient, a line of text and an image
/// — at `alpha` of its own colour's alpha, the image's texels included. None of
/// them overlaps another, which is the case where fading
/// each draw on its own and fading the group as one agree.
fn every_draw_at(alpha: f32) -> Container {
    let image_alpha = (alpha * 255.0).round() as u8;
    let at = |c: Color| Color::rgba(c.r, c.g, c.b, c.a * alpha);
    container()
        .layout(Flex::row().spacing(24.0))
        .child(swatch(50.0, 50.0, at(Color::rgb(0.85, 0.35, 0.30))).corners(10.0))
        .child(
            box_of(50.0, 50.0)
                .corners(10.0)
                .border(4.0, at(Color::rgb(0.30, 0.80, 0.45))),
        )
        .child(
            swatch(50.0, 50.0, at(Color::rgb(0.95, 0.95, 0.95)))
                .corners(10.0)
                .shadow(Shadow::new(
                    (0.0, 6.0),
                    8.0,
                    0.0,
                    at(Color::rgb(0.95, 0.75, 0.20)),
                )),
        )
        .child(
            box_of(50.0, 50.0)
                .corners(10.0)
                .gradient(LinearGradient::horizontal(
                    at(Color::rgb(0.15, 0.45, 0.85)),
                    at(Color::rgb(0.85, 0.20, 0.75)),
                )),
        )
        .child(label("Ag", 28.0).color(at(Color::WHITE)))
        .child(
            box_of(50.0, 50.0)
                .child(image(checkerboard_at(50, 10, image_alpha)).content_fit(ContentFit::Cover)),
        )
}

/// `opacity(0.5)` draws what halving every colour's alpha draws, and a half
/// inside a half draws what a quarter does — when it is applied draw by draw,
/// which is [`OpacityMode::Modulate`] and is what this scenario is about: each
/// pipeline's own fade. Under the default a container whose draws overlap is
/// composited as one layer, and every pipeline draws inside it at full
/// strength; `group_opacity_fades_an_overlap_as_one_picture` is that one.
///
/// The oracle is a second render rather than a picture: the same cells built
/// with their colours halved by hand, which is what the opacity is defined to
/// be. The golden beside it is what says either of the two changed at all.
///
/// Every pipeline a colour reaches is here. The shape pipeline fades on the
/// CPU, into each of an instance's five colours; the text is glyphon's, which
/// fades its vertex colour; the image is the textured quad's, which fades on
/// a vertex attribute of its own. A pipeline that ignored the opacity would
/// draw its cell at full strength in the first render and at half in the
/// second.
#[test]
fn opacity_is_every_colour_at_a_fraction_of_its_alpha() {
    let name = "opacity_is_every_colour_at_a_fraction_of_its_alpha";
    let quarter = Color::rgba(0.85, 0.35, 0.30, 0.25);
    let scene = |cells: Container, nested: Container| {
        container()
            .background(BACKDROP)
            .padding(24.0)
            .layout(Flex::column().spacing(24.0))
            .child(cells)
            .child(nested)
    };
    let faded = scene(
        every_draw_at(1.0)
            .opacity(0.5)
            .opacity_mode(OpacityMode::Modulate),
        container()
            .opacity(0.5)
            .opacity_mode(OpacityMode::Modulate)
            .child(
                swatch(50.0, 50.0, Color::rgb(0.85, 0.35, 0.30))
                    .corners(10.0)
                    .opacity(0.5)
                    .opacity_mode(OpacityMode::Modulate),
            ),
    );
    // The image's texels round a half to 128/255 and the opacity multiplies by
    // exactly 0.5, so the two differ there by a fraction of one unit.
    let by_hand = scene(
        every_draw_at(0.5),
        container().child(swatch(50.0, 50.0, quarter).corners(10.0)),
    );

    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let logical = (500.0, 200.0);
    let faded = render_with_own_renderer(ctx, faded, logical, 1.0, BACKDROP);
    let by_hand = render_with_own_renderer(ctx, by_hand, logical, 1.0, BACKDROP);
    if let Some(report) = differences(&format!("{name}.by_hand"), &by_hand, &faded) {
        panic!(
            "an opacity of a half is not every colour at half its alpha: {report} \
             (expected is by hand, actual is the opacity)"
        );
    }
    assert_golden(name, adapter, faded);
}

/// The two draws the first scenario cannot hold against a colour: a frost,
/// which has none, and a turned text, whose texture holds the colour it was
/// rasterised with.
///
/// Three frosted cards over the stripes, at an opacity of one, a half and
/// nothing — the last is the stripes alone, blur and card gone together — and a
/// frosted, outlined text and a turned label at a half, for the contour the
/// backdrop pass draws and for the textured quad transformed text is drawn as.
///
/// Every fade here is [`OpacityMode::Modulate`], because the pipelines' own
/// fades are the subject. Under the default each of these overlaps — a card
/// over its frost, a label over its background — so each would be a layer,
/// and a frost inside a layer sees only the layer:
/// `a_backdrop_inside_a_layer_frosts_only_the_layer` is that picture.
#[test]
fn opacity_fades_a_frost_and_a_turned_text() {
    let centred = |content: AnyWidget| {
        container()
            .width(120.0)
            .height(160.0)
            .layout(
                Flex::row()
                    .main_alignment(MainAlignment::Center)
                    .cross_alignment(CrossAlignment::Center),
            )
            .child(content)
            .into_any()
    };
    let card = |opacity: f32| {
        centred(
            box_of(90.0, 70.0)
                .corners(16.0)
                .background(Color::rgba(0.10, 0.10, 0.16, 0.35))
                .border(2.0, Color::rgba(1.0, 1.0, 1.0, 0.55))
                .backdrop_blur(BackdropBlur::new(12.0).sources(BackdropSources::SURFACE))
                .opacity(opacity)
                .opacity_mode(OpacityMode::Modulate)
                .into_any(),
        )
    };
    let frosted_text = container()
        .opacity(0.5)
        .opacity_mode(OpacityMode::Modulate)
        .child(
            label("Ag", 40.0)
                .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                .backdrop_blur(14.0)
                .text_stroke(TextStroke::new(2.0, Color::BLACK))
                .nowrap(),
        )
        .into_any();
    let turned = box_of(96.0, 40.0)
        .background(Color::rgb(0.18, 0.20, 0.28))
        .corners(6.0)
        .padding(8.0)
        .rotate(30.0)
        .opacity(0.5)
        .opacity_mode(OpacityMode::Modulate)
        .child(label("turned", 16.0))
        .into_any();

    let view = container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes(600.0, 10, 16.0).into_any(),
            container()
                .width(fill())
                .height(fill())
                .layout(Flex::row())
                .children([
                    card(1.0),
                    card(0.5),
                    card(0.0),
                    centred(frosted_text),
                    centred(turned),
                ])
                .into_any(),
        ]);

    golden(
        "opacity_fades_a_frost_and_a_turned_text",
        (600.0, 160.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Text cut to its lines, through every path that draws one.
///
/// Each label sits in a tinted box of its own width, so where the cut lands
/// is judged against where the box ends. From the top: a text that fits and
/// is drawn as it would be without a limit; one line ending in `…`; two
/// wrapped lines, the second ending in `…`; the same two clipped, with no
/// mark; an unwrapped line in a narrow box ending in `…`; the mark at the
/// start and in the middle. Then the two paths that shape a text apart from
/// glyphon: a turned label, which the quad draws, and a frosted one, whose
/// mask has to be cut where its letters are or the frost holds a word they
/// do not.
fn cut_to_lines() -> Container {
    const LONG: &str = "a title far longer than the box it has to sit in";
    let tint = Color::rgb(0.20, 0.30, 0.45);
    let row = |width: f32, label: Text| container().width(width).background(tint).child(label);

    container()
        .background(BACKDROP)
        .padding(12.0)
        .layout(Flex::row().spacing(20.0))
        .child(
            container()
                .layout(Flex::column().spacing(8.0))
                .child(row(
                    180.0,
                    label("fits", 16.0)
                        .max_lines(1)
                        .overflow(TextOverflow::Ellipsis),
                ))
                .child(row(
                    180.0,
                    label(LONG, 16.0)
                        .max_lines(1)
                        .overflow(TextOverflow::Ellipsis),
                ))
                .child(row(
                    180.0,
                    label(LONG, 16.0)
                        .max_lines(2)
                        .overflow(TextOverflow::Ellipsis),
                ))
                .child(row(180.0, label(LONG, 16.0).max_lines(2)))
                .child(row(
                    120.0,
                    label(LONG, 16.0).nowrap().overflow(TextOverflow::Ellipsis),
                ))
                .child(row(
                    180.0,
                    label(LONG, 16.0)
                        .max_lines(1)
                        .overflow(TextOverflow::EllipsisStart),
                ))
                .child(row(
                    180.0,
                    label(LONG, 16.0)
                        .max_lines(1)
                        .overflow(TextOverflow::EllipsisMiddle),
                )),
        )
        .child(
            container()
                .layout(Flex::column().spacing(24.0))
                .child(
                    container().padding([16.0, 0.0]).child(
                        row(
                            160.0,
                            label(LONG, 16.0)
                                .max_lines(1)
                                .overflow(TextOverflow::Ellipsis),
                        )
                        .rotate(-12.0),
                    ),
                )
                .child(
                    container()
                        .width(180.0)
                        .height(90.0)
                        .layout(ZStack::new())
                        .child(stripes(180.0, 6, 15.0))
                        .child(
                            label(LONG, 28.0)
                                .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                                .backdrop_blur(8.0)
                                .max_lines(2)
                                .overflow(TextOverflow::Ellipsis),
                        ),
                ),
        )
}

#[test]
fn text_cut_to_its_lines() {
    golden(
        "text_cut_to_its_lines",
        (420.0, 250.0),
        1.0,
        BACKDROP,
        cut_to_lines(),
    );
}

/// The same at scale 2, where every path shapes at twice the width and twice
/// the size, and has to put the cut where the measurer did at one.
#[test]
fn text_cut_to_its_lines_at_scale_2x() {
    golden(
        "text_cut_to_its_lines_at_scale_2x",
        (420.0, 250.0),
        2.0,
        BACKDROP,
        cut_to_lines(),
    );
}

/// A frosted label painted after a turned card with a background.
///
/// The two do not overlap; the card being turned is all it takes. Before #487
/// the letters here showed sharp bars under a flat tint.
#[test]
fn frost_survives_a_turned_sibling() {
    let frosted = frosted_over_bars(
        80.0,
        label("frost", 40.0)
            .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
            .backdrop_blur(10.0)
            .nowrap(),
    );

    let view = container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(
            Flex::column()
                .spacing(30.0)
                .cross_alignment(CrossAlignment::Center),
        )
        .child(
            box_of(150.0, 30.0)
                .background(Color::rgb(0.18, 0.20, 0.28))
                .rotate(12.0),
        )
        .child(frosted);

    golden(
        "frost_survives_a_turned_sibling",
        (200.0, 190.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Three two-line paragraphs at 14 pixels, each on a card exactly as tall as
/// its lines: the font's own line height (1.164 × 14 ≈ 16.3 for DejaVu Sans
/// Mono), one and a half times the size (21), and twenty pixels.
///
/// The three pitches are the property — the distance from the first line's
/// glyphs to the second's — and each card's height says the measurer agrees
/// with where glyphon put them. A line height only one of the two honoured
/// would draw the second line off its card.
#[test]
fn line_height_follows_the_font_or_the_declaration() {
    let paragraph = |line_height: LineHeight| {
        container()
            .background(Color::rgb(0.18, 0.20, 0.28))
            .child(label("line one\nline two", 14.0).line_height(line_height))
    };

    let view = container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::column().spacing(12.0))
        .child(paragraph(LineHeight::Normal))
        .child(paragraph(LineHeight::Relative(1.5)))
        .child(paragraph(LineHeight::Absolute(20.0)));

    golden(
        "line_height_follows_the_font_or_the_declaration",
        (120.0, 172.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Letter spacing through all three paths a text is drawn by, each label on a
/// box that hugs it so the picture says the measurer and the glyphs agree: a
/// spacing only one of them honoured would leave letters off the end of their
/// box, or a box running on past them.
///
/// The top three are one word at no spacing, three pixels and a pixel and a
/// half tighter, as glyphon draws them. Under them the clusters whose spacing
/// is cosmic-text's to decide, at none and at six pixels: an `x` with an accent
/// it has no composed form for, whose mark is a glyph of its own and lands a
/// spacing right of its base; an `e` with one the shaper composes into `é`;
/// the lam-alef ligature, two letters and one glyph; and three joined Arabic
/// letters, pulled apart between them.
///
/// Then a frosted word over upright bars, upright and turned, whose frost is
/// shaped apart from its letters and has to space them the same; and the word
/// and the clusters on turned and scaled cards, which are drawn as quads.
fn spaced_labels() -> Container {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);
    let hugged = |label: Text| container().background(INK).child(label);
    let word = |spacing: f32| hugged(label("tracking", 18.0).letter_spacing(spacing));
    let clusters = |spacing: f32| {
        container()
            .layout(Flex::row().spacing(12.0))
            .child(hugged(
                label("x\u{301}e\u{301}", 22.0).letter_spacing(spacing),
            ))
            // Centred in a box that is exactly its line, which is where a
            // line starting at the start also sits; where a right-to-left
            // line starts is `right_to_left_label_starts_in_its_own_box`'s.
            .child(hugged(
                label("\u{644}\u{627} \u{633}\u{644}\u{645}", 22.0)
                    .letter_spacing(spacing)
                    .align(TextAlign::Center),
            ))
    };

    let upright = container()
        .layout(
            Flex::column()
                .spacing(8.0)
                .cross_alignment(CrossAlignment::Start),
        )
        .child(word(0.0))
        .child(word(3.0))
        .child(word(-1.5))
        .child(clusters(0.0))
        .child(clusters(6.0));

    let frosted = |degrees: f32| {
        frosted_over_bars(
            70.0,
            container().rotate(degrees).child(
                label("Ag", 30.0)
                    .letter_spacing(8.0)
                    .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                    .backdrop_blur(8.0)
                    .nowrap(),
            ),
        )
    };

    let card = |child: Container| {
        container()
            .background(Color::rgb(0.18, 0.20, 0.28))
            .corners(6.0)
            .padding(8.0)
            .child(child)
    };

    container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::column().spacing(20.0))
        .child(upright)
        .child(
            container()
                .layout(Flex::row().spacing(20.0))
                .child(frosted(0.0))
                .child(frosted(15.0)),
        )
        .child(
            container()
                .layout(Flex::row().spacing(30.0).center())
                .padding([10.0, 0.0])
                .child(card(word(3.0)).rotate(10.0))
                .child(card(clusters(6.0)).scale(1.2)),
        )
}

/// Letter spacing at scale 1, through glyphon, the frost's mask and the quad.
#[test]
fn letter_spacing_reaches_every_path() {
    golden(
        "letter_spacing_reaches_every_path",
        (420.0, 350.0),
        1.0,
        BACKDROP,
        spaced_labels(),
    );
}

/// The same at scale 1.5, where the spacing is taken from logical pixels to
/// physical ones by a factor that is not a whole number — and where a spacing
/// handed to the shaper unscaled, or scaled twice, would come out a third off
/// rather than coinciding.
#[test]
fn letter_spacing_reaches_every_path_at_scale_1_5x() {
    golden(
        "letter_spacing_reaches_every_path_at_scale_1_5x",
        (420.0, 350.0),
        1.5,
        BACKDROP,
        spaced_labels(),
    );
}

/// Four 64px cells, each holding a box whose declared size is not the size it
/// ends up, with a 16px marker centred in it. The first is the control,
/// declared at 64. The second is declared 128 and cut by the cell; the third
/// is the same with 8px of padding; the fourth is declared 16 and raised to 64
/// by its own `at_least`.
///
/// Every marker sits in the middle of its cell, on both axes. A box that laid
/// its children out in the length it declared rather than the size it was
/// given put the second and third markers at (56, 56) — on the cell's far
/// corner — and the fourth at (0, 0).
#[test]
fn a_cut_box_centres_its_children_in_what_is_left() {
    let marker = || swatch(16.0, 16.0, Color::WHITE);
    let cell = |inner: Container| {
        container()
            .width(64.0)
            .height(64.0)
            .child(inner.layout(Flex::row().center()).child(marker()))
    };
    let blue = Color::rgb(0.30, 0.55, 0.95);

    let view = container()
        .background(BACKDROP)
        .padding(12.0)
        .layout(Flex::row().spacing(12.0))
        .child(cell(container().width(64.0).height(64.0).background(blue)))
        .child(cell(
            container().width(128.0).height(128.0).background(blue),
        ))
        .child(cell(
            container()
                .width(128.0)
                .height(128.0)
                .padding(8.0)
                .background(blue),
        ))
        .child(cell(
            container()
                .width(Length::exact(16.0).at_least(64.0))
                .height(Length::exact(16.0).at_least(64.0))
                .background(blue),
        ));

    golden(
        "a_cut_box_centres_its_children_in_what_is_left",
        (316.0, 88.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// Right-to-left labels that start where they should: at the start edge of
/// their own box, which for a right-to-left line is its right edge.
///
/// Every path shapes a text in the width it was laid out in, which is wider than
/// a box that does not fill its column, and cosmic-text starts a right-to-left
/// line at the right edge of that width, past the box; a glyphon buffer was
/// once never narrower than 200 pixels and the quad's was the box widened by a
/// margin, which did the same (#617). Each label here is narrower than 200:
/// hugged by its box, then in a box 150 wide that it does not fill, where it
/// has to sit against the right edge and not the left. Then frosted over bars,
/// upright and turned, whose frost is shaped apart from its letters and has to
/// start where they do; and hugged on a scaled card, which is drawn as a quad.
fn right_to_left_labels() -> Container {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);
    const ARABIC: &str = "\u{633}\u{644}\u{627}\u{645}";
    let hugged = || container().background(INK).child(label(ARABIC, 22.0));
    let frosted = |degrees: f32| {
        frosted_over_bars(
            50.0,
            container().rotate(degrees).child(
                label(ARABIC, 30.0)
                    .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                    .backdrop_blur(8.0)
                    .nowrap(),
            ),
        )
    };
    container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(
            Flex::column()
                .spacing(12.0)
                .cross_alignment(CrossAlignment::Start),
        )
        .child(hugged())
        .child(
            container()
                .width(150.0)
                .background(INK)
                .layout(Flex::column())
                .child(label(ARABIC, 22.0)),
        )
        .child(
            container()
                .layout(Flex::row().spacing(20.0))
                .child(frosted(0.0))
                .child(frosted(15.0)),
        )
        .child(container().padding([6.0, 12.0]).child(hugged().scale(1.4)))
}

/// Right-to-left labels narrower than the width they were laid out in, at
/// scale 1.
#[test]
fn right_to_left_label_starts_in_its_own_box() {
    golden(
        "right_to_left_label_starts_in_its_own_box",
        (380.0, 240.0),
        1.0,
        BACKDROP,
        right_to_left_labels(),
    );
}

/// The same at scale 1.5, where the box the line starts against is taken to
/// physical pixels by a factor that is not a whole number.
#[test]
fn right_to_left_label_starts_in_its_own_box_at_scale_1_5x() {
    golden(
        "right_to_left_label_starts_in_its_own_box_at_scale_1_5x",
        (380.0, 240.0),
        1.5,
        BACKDROP,
        right_to_left_labels(),
    );
}

/// Right-to-left labels cut by `max_lines`, which start at their own box's
/// start edge too.
///
/// A cut text is laid out in the width its column offered, and its box comes
/// back as wide as the line it kept. cosmic-text starts a right-to-left line
/// at the right edge of the width it was laid out in, so without a paint offset
/// the label is drawn at the column's edge and not at its box's (#621). Each
/// label here hugs its box in a column far wider than it: one that fits on its
/// line, one marked with an ellipsis where it was cut, and the same two
/// frosted over bars and on a scaled card, the other two paths a text takes.
fn cut_right_to_left_labels() -> Container {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);
    const ARABIC: &str = "\u{633}\u{644}\u{627}\u{645}";
    const LONG: &str = "\u{633}\u{644}\u{627}\u{645} \u{633}\u{644}\u{627}\u{645} \
                        \u{633}\u{644}\u{627}\u{645} \u{633}\u{644}\u{627}\u{645} \
                        \u{633}\u{644}\u{627}\u{645} \u{633}\u{644}\u{627}\u{645}";
    let one_line = |content: &str| label(content, 22.0).max_lines(1);
    let hugged = |text: Text| container().background(INK).child(text);
    let column = |width: f32| {
        container().width(width).layout(
            Flex::column()
                .spacing(8.0)
                .cross_alignment(CrossAlignment::Start),
        )
    };
    container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::row().spacing(16.0))
        .child(
            column(268.0)
                .child(hugged(one_line(ARABIC)))
                .child(
                    container()
                        .width(160.0)
                        .child(hugged(one_line(LONG).overflow(TextOverflow::Ellipsis))),
                )
                .child(frosted_over_bars(
                    44.0,
                    column(160.0).child(
                        one_line(ARABIC)
                            .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                            .backdrop_blur(8.0),
                    ),
                )),
        )
        .child(
            column(150.0)
                .padding([10.0, 12.0])
                .child(hugged(one_line(ARABIC)).scale(1.3))
                .child(
                    container()
                        .width(110.0)
                        .child(hugged(one_line(LONG).overflow(TextOverflow::Ellipsis)).scale(1.2)),
                ),
        )
}

/// Cut right-to-left labels, at scale 1.
#[test]
fn a_cut_right_to_left_label_starts_in_its_own_box() {
    golden(
        "a_cut_right_to_left_label_starts_in_its_own_box",
        (480.0, 170.0),
        1.0,
        BACKDROP,
        cut_right_to_left_labels(),
    );
}

/// The same at scale 1.5, where a cut line can come back a hair wider than the
/// box it is drawn in.
#[test]
fn a_cut_right_to_left_label_starts_in_its_own_box_at_scale_1_5x() {
    golden(
        "a_cut_right_to_left_label_starts_in_its_own_box_at_scale_1_5x",
        (480.0, 170.0),
        1.5,
        BACKDROP,
        cut_right_to_left_labels(),
    );
}

/// Wrapped texts in a column 120 wide, drawn on the lines they were measured
/// on and inside the box they were measured into.
///
/// Layout breaks a wrapped text at the width it is offered; a renderer that
/// shapes it again in any other width breaks it somewhere else. glyphon was
/// given 200 pixels for a start-aligned text, so a paragraph measured on four
/// lines was drawn on two that ran out of its box, and a right-to-left one
/// started at the right edge of the 200 (#622). One paragraph each way, each
/// hugged by its box so the background is the box, and the right-to-left one
/// again on a scaled card, which is drawn as a quad.
fn wrapped_labels() -> Container {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);
    const ARABIC: &str = "\u{633}\u{644}\u{627}\u{645} \u{633}\u{644}\u{627}\u{645} \
                          \u{633}\u{644}\u{627}\u{645} \u{633}\u{644}\u{627}\u{645} \
                          \u{633}\u{644}\u{627}\u{645}";
    let column = || {
        container().width(120.0).layout(
            Flex::column()
                .spacing(10.0)
                .cross_alignment(CrossAlignment::Start),
        )
    };
    let hugged = |content: &str| container().background(INK).child(label(content, 16.0));
    container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::row().spacing(24.0))
        .child(
            column()
                .child(hugged("one two three four five six seven"))
                .child(hugged(ARABIC)),
        )
        .child(
            column()
                .padding([12.0, 10.0])
                .child(hugged(ARABIC).scale(1.2)),
        )
}

/// Wrapped texts in a narrow column, at scale 1.
#[test]
fn a_wrapped_text_is_drawn_on_the_lines_it_was_measured_on() {
    golden(
        "a_wrapped_text_is_drawn_on_the_lines_it_was_measured_on",
        (320.0, 200.0),
        1.0,
        BACKDROP,
        wrapped_labels(),
    );
}

/// The same at scale 1.5, where the width a line was measured in is taken to
/// physical pixels by a factor that is not a whole number.
#[test]
fn a_wrapped_text_is_drawn_on_the_lines_it_was_measured_on_at_scale_1_5x() {
    golden(
        "a_wrapped_text_is_drawn_on_the_lines_it_was_measured_on_at_scale_1_5x",
        (320.0, 200.0),
        1.5,
        BACKDROP,
        wrapped_labels(),
    );
}

/// Justified texts that wrap, in boxes that hug them, with every glyph inside
/// its box.
///
/// Every path shapes a text in the width it was laid out in, and cosmic-text
/// stretches each line but a paragraph's last across that width. A box that
/// hugged the widest line was narrower than that, so the stretched lines ran
/// past it — a paint offset moves a line, it cannot take back the room put
/// between its words. A justified text that wraps is now as wide as the width
/// it was offered, as Flutter's `TextWidthBasis.parent` and a CSS block have
/// it. Upright, frosted over bars, and on a scaled card, which is drawn as a
/// quad; and one that fits on its line, which still hugs it.
fn justified_labels() -> Container {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);
    const WORDS: &str = "one two three four five six seven eight";
    let justified = |size: f32| label(WORDS, size).align(TextAlign::Justified);
    let column = |width: f32| {
        container().width(width).layout(
            Flex::column()
                .spacing(10.0)
                .cross_alignment(CrossAlignment::Start),
        )
    };
    let hugged = |text: Text| container().background(INK).child(text);
    container()
        .background(BACKDROP)
        .padding(16.0)
        .layout(Flex::row().spacing(24.0))
        .child(
            column(150.0)
                .child(hugged(justified(16.0)))
                .child(hugged(label("fits", 16.0).align(TextAlign::Justified))),
        )
        .child(
            column(160.0)
                .child(frosted_over_bars(
                    96.0,
                    column(150.0).child(
                        justified(18.0)
                            .color(Color::rgba(1.0, 1.0, 1.0, 0.3))
                            .backdrop_blur(8.0),
                    ),
                ))
                .child(
                    column(150.0)
                        .padding([8.0, 10.0])
                        .child(hugged(justified(14.0)).scale(1.15)),
                ),
        )
}

/// Wrapped justified texts in hugging boxes, at scale 1.
#[test]
fn a_justified_text_stays_inside_its_box() {
    golden(
        "a_justified_text_stays_inside_its_box",
        (400.0, 260.0),
        1.0,
        BACKDROP,
        justified_labels(),
    );
}

/// The same at scale 1.5.
#[test]
fn a_justified_text_stays_inside_its_box_at_scale_1_5x() {
    golden(
        "a_justified_text_stays_inside_its_box_at_scale_1_5x",
        (400.0, 260.0),
        1.5,
        BACKDROP,
        justified_labels(),
    );
}

/// Resizing keeps intrinsic geometry and alpha (#603).
#[test]
fn oversized_rasters_keep_their_geometry_and_alpha() {
    let horizontal = ImageSource::Rgba {
        width: 8193,
        height: 3,
        pixels: [255, 0, 0, 128].repeat(8193 * 3).into(),
    };
    let vertical = ImageSource::Rgba {
        width: 3,
        height: 8193,
        pixels: [0, 255, 0, 255].repeat(8193 * 3).into(),
    };
    let boxed = |source, fit| {
        container()
            .width(21.0)
            .height(21.0)
            .overflow(Overflow::Hidden)
            .child(image(source).content_fit(fit))
    };
    golden(
        "oversized_rasters_keep_their_geometry_and_alpha",
        (63.0, 21.0),
        1.0,
        Color::rgb(0.0, 0.0, 1.0),
        container().layout(Flex::row()).children([
            boxed(horizontal.clone(), ContentFit::None),
            boxed(vertical, ContentFit::None),
            boxed(horizontal, ContentFit::Fill),
        ]),
    );
}

/// Strong shrinking retains thin translucent lines between sample centres.
#[test]
fn oversized_raw_rasters_keep_thin_translucent_lines() {
    let pixels: Vec<u8> = (0..40960)
        .flat_map(|x| if x % 5 == 0 { [255, 0, 0, 128] } else { [0; 4] })
        .collect();
    let horizontal = ImageSource::Rgba {
        width: 40960,
        height: 1,
        pixels: pixels.clone().into(),
    };
    let vertical = ImageSource::Rgba {
        width: 1,
        height: 40960,
        pixels: pixels.clone().into(),
    };
    let control = ImageSource::Rgba {
        width: 1,
        height: 1,
        pixels: [255, 0, 0, 26].into(),
    };
    golden(
        "oversized_raw_rasters_keep_thin_translucent_lines",
        (96.0, 32.0),
        1.0,
        Color::rgb(0.0, 0.0, 1.0),
        container()
            .layout(Flex::row())
            .children([horizontal, vertical, control].into_iter().map(|source| {
                container()
                    .width(32.0)
                    .height(32.0)
                    .child(image(source).content_fit(ContentFit::Fill))
            })),
    );
}

/// `assets/make_figures_fixture.py` builds these: "Guido Figures", whose
/// upright digit n is a box 400 + 40n units wide and whose `tnum` makes every
/// digit 600, and an italic face of its own drawn as slanted boxes half as
/// tall — so a picture says which face drew an italic, and a shear of the
/// upright boxes cannot pass for it.
const FIGURES_REGULAR: &[u8] = include_bytes!("assets/GuidoFigures-Regular.ttf");
const FIGURES_ITALIC: &[u8] = include_bytes!("assets/GuidoFigures-Italic.ttf");
const FIGURES: &str = "Guido Figures";
fn tnum() -> FontFeatures {
    FontFeatures::new().enable(b"tnum")
}

/// The figures family, registered on this thread before anything measures.
fn figures(content: &str, size: f32) -> Text {
    guido::load_font(FIGURES_REGULAR.to_vec());
    guido::load_font(FIGURES_ITALIC.to_vec());
    text(content)
        .font_family(FontFamily::name(FIGURES))
        .font_size(size)
        .color(Color::WHITE)
}

/// Only with `tnum` are a "1" and a "0" one advance, read off the layout: a
/// line of ones and a line of zeros hug boxes of one width under `tnum`, and of
/// two widths without it.
#[test]
fn tabular_figures_are_one_width_in_the_layout() {
    let widths = |features: FontFeatures| {
        let harness = common::Harness::laid_out(
            container()
                .layout(Flex::row().spacing(4.0))
                .child(figures("1111", 20.0).font_features(features).nowrap())
                .child(figures("0000", 20.0).font_features(features).nowrap()),
            400.0,
            100.0,
        );
        let children = harness.tree.get_children(harness.root).to_vec();
        let width = |id| harness.tree.cached_size(id).expect("laid out").width;
        (width(children[0]), width(children[1]))
    };
    // Four of 440 units and four of 400, at 20 pixels to the em.
    let (ones, zeros) = widths(FontFeatures::new());
    assert!(
        (ones - 35.2).abs() < 0.01 && (zeros - 32.0).abs() < 0.01,
        "{ones} {zeros}"
    );
    // Four of 600 each.
    let (ones, zeros) = widths(tnum());
    assert!(
        (ones - 48.0).abs() < 0.01 && (zeros - 48.0).abs() < 0.01,
        "{ones} {zeros}"
    );
}

/// Figures without and with `tnum`, each on a box that hugs it: the upright
/// digits are boxes of ten widths, the tabular ones of one. Then the tabular
/// line on a turned card, which the quad shapes apart from glyphon and has to
/// shape with the same features.
#[test]
fn tabular_figures_reach_glyphon_and_the_quad() {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);
    let hugged = |label: Text| container().background(INK).child(label.nowrap());
    let view = container()
        .padding(12.0)
        .layout(
            Flex::column()
                .spacing(10.0)
                .cross_alignment(CrossAlignment::Start),
        )
        .child(hugged(figures("0123456789", 20.0)))
        .child(hugged(figures("0123456789", 20.0).font_features(tnum())))
        .child(
            container()
                .padding(8.0)
                .rotate(6.0)
                .child(hugged(figures("0123456789", 20.0).font_features(tnum()))),
        );
    golden(
        "tabular_figures_reach_glyphon_and_the_quad",
        (180.0, 140.0),
        1.0,
        BACKDROP,
        view,
    );
}

/// An italic in a family with an italic face, beside one in a family without.
///
/// The first row is the figures family upright and then italic: the italic is
/// its own face's short slanted boxes, on a box as tall as that face's line.
/// The second is DejaVu Sans Mono, vendored upright only, upright and then
/// italic — the upright face sheared by the shaper.
#[test]
fn italic_is_a_face_where_there_is_one_and_a_shear_where_there_is_not() {
    const INK: Color = Color::rgb(0.20, 0.30, 0.45);
    let hugged = |label: Text| container().background(INK).child(label.nowrap());
    let row = || {
        container().layout(
            Flex::row()
                .spacing(10.0)
                .cross_alignment(CrossAlignment::Start),
        )
    };
    let view = container()
        .padding(12.0)
        .layout(Flex::column().spacing(10.0))
        .child(
            row()
                .child(hugged(figures("0123", 20.0)))
                .child(hugged(figures("0123", 20.0).italic())),
        )
        .child(
            row()
                .child(hugged(label("Upright", 20.0)))
                .child(hugged(label("Sheared", 20.0).italic())),
        );
    golden(
        "italic_is_a_face_where_there_is_one_and_a_shear_where_there_is_not",
        (240.0, 90.0),
        1.0,
        BACKDROP,
        view,
    );
}

// ---------------------------------------------------------------------------
// Arcs and paths
// ---------------------------------------------------------------------------

/// Whatever a closure draws into a box of a given size — a widget that paints
/// a path, the way an application's own widget would.
struct Drawing {
    size: (f32, f32),
    paint: Box<dyn Fn(&mut guido::renderer::PaintContext)>,
}

impl Widget for Drawing {
    fn layout(
        &mut self,
        _ctx: &mut guido::tree::LayoutCtx,
        constraints: Constraints,
    ) -> guido::layout::Size {
        constraints.constrain(guido::layout::Size::new(self.size.0, self.size.1))
    }

    fn paint(&self, ctx: &mut guido::renderer::PaintContext) {
        (self.paint)(ctx);
    }
}

fn drawing(
    width: f32,
    height: f32,
    paint: impl Fn(&mut guido::renderer::PaintContext) + 'static,
) -> Drawing {
    Drawing {
        size: (width, height),
        paint: Box::new(paint),
    }
}

/// A sparkline's samples, as a polyline across `width` by `height`: steep
/// climbs, a near reversal and a flat run, which is every join a line chart
/// has to make.
fn sparkline(width: f32, height: f32) -> VectorPath {
    const SAMPLES: [f32; 12] = [
        0.30, 0.42, 0.38, 0.90, 0.15, 0.55, 0.52, 0.52, 0.80, 0.10, 0.65, 0.45,
    ];
    let step = width / (SAMPLES.len() - 1) as f32;
    SAMPLES
        .iter()
        .enumerate()
        .fold(VectorPath::new(), |path, (i, v)| {
            let point = (i as f32 * step, height * (1.0 - v));
            if i == 0 {
                path.move_to(point)
            } else {
                path.line_to(point)
            }
        })
}

/// A five-pointed star, its edges crossing in the middle, which is the one
/// shape whose inside the two fill rules disagree on.
fn star(cx: f32, cy: f32, r: f32) -> VectorPath {
    (0..5)
        .fold(VectorPath::new(), |path, i| {
            let angle = (i as f32 * 144.0 - 90.0).to_radians();
            let point = (cx + r * angle.cos(), cy + r * angle.sin());
            if i == 0 {
                path.move_to(point)
            } else {
                path.line_to(point)
            }
        })
        .close()
}

/// Rings at progress 0, a half and 1, each cap, over a track — the same row at
/// every scale it is drawn at. The arc is a distance function in the shape
/// shader, so its ends and its edge are exact at any scale, and progress 0 with
/// round caps draws nothing rather than a dot.
fn arc_rows() -> Container {
    let ring = |progress: f32, cap: Cap| {
        container().padding(6.0).child(
            arc()
                .size(36.0)
                .stroke(5.0)
                .track(Color::WHITE.with_alpha(0.16))
                .color(Color::rgb(0.40, 0.85, 0.50))
                .caps(cap)
                .progress(progress),
        )
    };
    let row = |cap: Cap| {
        container()
            .layout(Flex::row())
            .children([0.0, 0.5, 1.0, 0.85].map(|p| ring(p, cap)))
    };
    container()
        .background(BACKDROP)
        .padding(4.0)
        .layout(Flex::column())
        .child(row(Cap::Round))
        .child(row(Cap::Butt))
        .child(row(Cap::Square))
        // A gauge open at the bottom, running anticlockwise, and a thin arc,
        // so the start, the sign of the sweep and a hairline are drawn too.
        .child(
            container()
                .layout(Flex::row())
                .child(
                    container().padding(6.0).child(
                        arc()
                            .size(36.0)
                            .stroke(4.0)
                            .start(-135.0)
                            .sweep(270.0)
                            .track(Color::WHITE.with_alpha(0.16))
                            .color(Color::rgb(0.95, 0.60, 0.25))
                            .caps(Cap::Round)
                            .progress(0.6),
                    ),
                )
                .child(
                    container().padding(6.0).child(
                        arc()
                            .size(36.0)
                            .stroke(4.0)
                            .sweep(-360.0)
                            .color(Color::rgb(0.45, 0.65, 1.0))
                            .caps(Cap::Round)
                            .progress(0.3),
                    ),
                )
                .child(
                    container().padding(6.0).child(
                        arc()
                            .size(36.0)
                            .stroke(0.6)
                            .color(Color::WHITE)
                            .progress(0.7),
                    ),
                ),
        )
}

#[test]
fn arcs_at_their_progress_and_caps() {
    golden(
        "arcs_at_their_progress_and_caps",
        (200.0, 200.0),
        1.0,
        BACKDROP,
        arc_rows(),
    );
}

#[test]
fn arcs_at_their_progress_and_caps_at_scale_1_5() {
    golden(
        "arcs_at_their_progress_and_caps_at_scale_1_5",
        (200.0, 200.0),
        1.5,
        BACKDROP,
        arc_rows(),
    );
}

/// A sparkline 1.6 pixels wide, opaque and at half alpha, with each join.
///
/// The half-alpha rows are the oracle for doubled joins: a line drawn as
/// segments that overlap at their joints, as instanced SDF segments would be,
/// shows a darker knot at every vertex where two translucent pieces blend
/// twice. lyon's stroke is one band, and the fringe is one ramp around it, so
/// the line has one tone from end to end.
#[test]
fn a_sparkline_has_one_tone_at_every_join() {
    let line = |join: Join, alpha: f32| {
        drawing(150.0, 40.0, move |ctx| {
            let colour = Color::rgb(0.45, 0.80, 1.0).with_alpha(alpha);
            ctx.draw_path(
                &sparkline(150.0, 40.0),
                None,
                Stroke::new(1.6, colour).joins(join),
            );
        })
    };
    let pair = |join: Join| {
        container()
            .layout(Flex::row().spacing(10.0))
            .child(line(join, 1.0))
            .child(line(join, 0.5))
    };
    golden(
        "a_sparkline_has_one_tone_at_every_join",
        (330.0, 160.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .layout(Flex::column().spacing(6.0))
            .child(pair(Join::Miter))
            .child(pair(Join::Round))
            .child(pair(Join::Bevel)),
    );
}

/// Dashed arcs are cut like any path: a three-quarter arc with butt caps and
/// one with round caps, each pattern started part of the way in, an arc
/// swept the other way, and a full ring whose last dash runs into its first.
/// Before dashes reached arcs, each of these drew a solid line.
#[test]
fn a_dashed_arc_is_cut_like_a_path() {
    let teal = Color::rgb(0.40, 0.85, 0.75);
    golden(
        "a_dashed_arc_is_cut_like_a_path",
        (380.0, 100.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .layout(Flex::row().spacing(10.0))
            .child(drawing(80.0, 80.0, move |ctx| {
                let line = Stroke::new(5.0, teal).dashes(&[14.0, 6.0], 4.0);
                ctx.draw_arc((40.0, 40.0), 32.0, -135.0, 270.0, line);
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                let line = Stroke::new(5.0, teal)
                    .caps(Cap::Round)
                    .dashes(&[12.0, 9.0], 4.0);
                ctx.draw_arc((40.0, 40.0), 32.0, -135.0, 270.0, line);
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                let line = Stroke::new(4.0, teal)
                    .caps(Cap::Round)
                    .dashes(&[0.0, 8.0], 0.0);
                ctx.draw_arc((40.0, 40.0), 32.0, 90.0, -200.0, line);
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                let line = Stroke::new(4.0, teal).dashes(&[15.0, 5.0], 7.0);
                ctx.draw_arc((40.0, 40.0), 32.0, 0.0, 360.0, line);
            })),
    );
}

/// A blob of curves, closed.
fn blob() -> VectorPath {
    VectorPath::new()
        .move_to((10.0, 40.0))
        .cubic_to((10.0, 5.0), (60.0, 0.0), (70.0, 30.0))
        .quad_to((85.0, 70.0), (40.0, 70.0))
        .close()
}

/// Closed paths, filled: a star by each rule, curves filled and stroked, and
/// a ring cut by even-odd. Half alpha on the stroke over the fill, so where
/// the stroke's inner half lies over the fill is visible as a band of its own.
#[test]
fn closed_paths_are_filled() {
    let ring = || {
        let square = |path: VectorPath, x: f32, side: f32| {
            path.move_to((x, x))
                .line_to((x + side, x))
                .line_to((x + side, x + side))
                .line_to((x, x + side))
                .close()
        };
        square(square(VectorPath::new(), 5.0, 70.0), 25.0, 30.0)
    };
    let gold = Color::rgb(0.95, 0.75, 0.25);
    golden(
        "closed_paths_are_filled",
        (380.0, 100.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .layout(Flex::row().spacing(10.0))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(&star(40.0, 42.0, 38.0), Fill::color(gold), None);
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(
                    &star(40.0, 42.0, 38.0),
                    Fill::color(gold).rule(FillRule::EvenOdd),
                    None,
                );
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(
                    &blob(),
                    Fill::color(Color::rgb(0.30, 0.55, 0.95)),
                    Stroke::new(4.0, Color::WHITE.with_alpha(0.5)).joins(Join::Round),
                );
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(
                    &ring(),
                    Fill::color(Color::rgb(0.85, 0.35, 0.30)).rule(FillRule::EvenOdd),
                    None,
                );
            })),
    );
}

/// Dashed strokes, each pattern started part of the way in: a polyline with
/// butt caps and miters and the same polyline with round caps and joins,
/// whose dashes keep every corner they turn and are capped only at their
/// ends; a closed blob of curves, whose dash through its start is one dash
/// joined there rather than two capped; a closed square of round dots; and
/// last a polyline given a pattern of no length, which draws it solid.
#[test]
fn dashed_strokes_keep_their_caps_and_joins() {
    let blue = Color::rgb(0.45, 0.80, 1.0);
    let gold = Color::rgb(0.95, 0.75, 0.25);
    golden(
        "dashed_strokes_keep_their_caps_and_joins",
        (470.0, 100.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .layout(Flex::row().spacing(10.0))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(
                    &sparkline(80.0, 80.0),
                    None,
                    Stroke::new(3.0, blue).dashes(&[12.0, 5.0], 3.0),
                );
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(
                    &sparkline(80.0, 80.0),
                    None,
                    Stroke::new(3.0, blue)
                        .caps(Cap::Round)
                        .joins(Join::Round)
                        .dashes(&[12.0, 7.0], 3.0),
                );
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(
                    &blob(),
                    None,
                    Stroke::new(4.0, gold).dashes(&[14.0, 6.0], 5.0),
                );
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                let square = VectorPath::new()
                    .move_to((8.0, 8.0))
                    .line_to((72.0, 8.0))
                    .line_to((72.0, 72.0))
                    .line_to((8.0, 72.0))
                    .close();
                ctx.draw_path(
                    &square,
                    None,
                    Stroke::new(5.0, gold)
                        .caps(Cap::Round)
                        .dashes(&[0.0, 9.0, 6.0, 9.0], 2.0),
                );
            }))
            .child(drawing(80.0, 80.0, move |ctx| {
                ctx.draw_path(
                    &sparkline(80.0, 80.0),
                    None,
                    Stroke::new(3.0, Color::WHITE).dashes(&[0.0, 0.0], 3.0),
                );
            })),
    );
}

/// The same dashes at a fractional scale: the pattern is in logical pixels,
/// as the path is, so the dashes fall where they fell at 1x and only the
/// edges are finer.
#[test]
fn dashed_strokes_keep_their_caps_and_joins_at_scale_1_5() {
    golden(
        "dashed_strokes_keep_their_caps_and_joins_at_scale_1_5",
        (200.0, 100.0),
        1.5,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .layout(Flex::row().spacing(10.0))
            .child(drawing(80.0, 80.0, |ctx| {
                ctx.draw_path(
                    &sparkline(80.0, 80.0),
                    None,
                    Stroke::new(3.0, Color::rgb(0.45, 0.80, 1.0))
                        .caps(Cap::Round)
                        .joins(Join::Round)
                        .dashes(&[12.0, 7.0], 3.0),
                );
            }))
            .child(drawing(80.0, 80.0, |ctx| {
                ctx.draw_path(
                    &blob(),
                    None,
                    Stroke::new(4.0, Color::rgb(0.95, 0.75, 0.25)).dashes(&[14.0, 6.0], 5.0),
                );
            })),
    );
}

/// The same paths at a fractional scale: the fringe is a physical pixel, so a
/// new scale is a new tessellation and the edges are as sharp as at 1x.
#[test]
fn closed_paths_are_filled_at_scale_1_5() {
    golden(
        "closed_paths_are_filled_at_scale_1_5",
        (200.0, 100.0),
        1.5,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .layout(Flex::row().spacing(10.0))
            .child(drawing(80.0, 80.0, |ctx| {
                ctx.draw_path(
                    &star(40.0, 42.0, 38.0),
                    Fill::color(Color::rgb(0.95, 0.75, 0.25)),
                    Stroke::new(1.6, Color::WHITE).joins(Join::Round),
                );
            }))
            .child(drawing(80.0, 80.0, |ctx| {
                ctx.draw_path(
                    &sparkline(80.0, 80.0),
                    None,
                    Stroke::new(1.6, Color::rgb(0.45, 0.80, 1.0).with_alpha(0.5))
                        .joins(Join::Round)
                        .caps(Cap::Round),
                );
            })),
    );
}

/// A stroke turned, and scaled by one and a half, is the mesh it was at rest
/// carried by the transform: the fringe goes with it, with no seam where it
/// meets the inside of the line.
#[test]
fn a_stroke_follows_its_transform() {
    let line = || {
        drawing(120.0, 40.0, |ctx| {
            ctx.draw_path(
                &sparkline(120.0, 40.0),
                None,
                Stroke::new(2.0, Color::rgb(0.45, 0.80, 1.0).with_alpha(0.6))
                    .joins(Join::Round)
                    .caps(Cap::Round),
            );
        })
    };
    golden(
        "a_stroke_follows_its_transform",
        (440.0, 120.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(20.0)
            .layout(Flex::row().spacing(40.0))
            .child(container().child(line()).rotate(20.0))
            .child(container().child(line()).scale(1.5)),
    );
}

/// A path is cut by a rounded clip as a rect would be: a fill larger than the
/// card it sits in, beside a rect the same size in a card the same shape, so
/// the two corners can be compared — and once more in a card that is turned,
/// and once under a clip of its own two pixels inside the card, whose small
/// corners cross the card's large ones: no one rounded rect is the two cut
/// together, so the path is cut by the chain.
#[test]
fn a_path_is_cut_by_a_rounded_clip() {
    let card = || {
        box_of(90.0, 90.0)
            .background(Color::rgb(0.15, 0.20, 0.30))
            .corners(24.0)
            .overflow(Overflow::Hidden)
    };
    let flood = || {
        drawing(90.0, 90.0, |ctx| {
            let square = VectorPath::new()
                .move_to((-30.0, -30.0))
                .line_to((120.0, -30.0))
                .line_to((120.0, 120.0))
                .line_to((-30.0, 120.0))
                .close();
            ctx.draw_path(&square, Fill::color(Color::rgb(0.95, 0.45, 0.25)), None);
        })
    };
    golden(
        "a_path_is_cut_by_a_rounded_clip",
        (440.0, 122.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(16.0)
            .layout(Flex::row().spacing(16.0))
            .child(card().child(swatch(90.0, 90.0, Color::rgb(0.95, 0.45, 0.25))))
            .child(card().child(flood()))
            .child(card().child(flood()).rotate(30.0))
            .child(
                card().padding(2.0).child(
                    container()
                        .width(fill())
                        .height(fill())
                        .corners(Corners::rounded(4.0))
                        .overflow(Overflow::Hidden)
                        .child(flood()),
                ),
            ),
    );
}

/// A dense line at half alpha: a hundred and twenty samples across a hundred
/// and fifty pixels, so its segments are shorter than it is wide and lyon folds
/// the inside of its joins back over itself. Where the folds overlap, the line
/// is drawn twice — what this golden holds is how much of that shows: nine
/// pixels of its several hundred, at the sharpest folds.
#[test]
fn a_dense_translucent_sparkline() {
    golden(
        "a_dense_translucent_sparkline",
        (170.0, 60.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .child(drawing(150.0, 40.0, |ctx| {
                let samples = 120;
                let line = (0..samples).fold(VectorPath::new(), |path, i| {
                    let x = i as f32 * 150.0 / (samples - 1) as f32;
                    let y = 20.0 + 14.0 * (i as f32 * 0.9).sin() * (i as f32 * 0.13).cos();
                    if i == 0 {
                        path.move_to((x, y))
                    } else {
                        path.line_to((x, y))
                    }
                });
                ctx.draw_path(
                    &line,
                    None,
                    Stroke::new(1.6, Color::rgb(0.45, 0.80, 1.0).with_alpha(0.5))
                        .joins(Join::Round),
                );
            })),
    );
}

// ---------------------------------------------------------------------------
// Merged shapes
// ---------------------------------------------------------------------------

/// How close two pills under `merge_children` come before they join.
const MERGE_DISTANCE: f32 = 24.0;
const PILL: Color = Color::rgb(0.95, 0.72, 0.28);

/// A long pill and a round one beside it, `gap` past it — the second carried
/// there by a translation, which is how a bubble leaves its island.
fn pills(long: Container, round: Container, gap: f32) -> Container {
    container()
        .layout(Flex::row())
        .child(long.width(80.0).height(36.0).corners(18.0))
        .child(
            round
                .width(36.0)
                .height(36.0)
                .corners(18.0)
                .translate((gap, 0.0)),
        )
}

/// Two plain pills `gap` apart, merged or not.
fn pill_row(gap: f32, merge: bool) -> Container {
    let row = pills(
        container().background(PILL),
        container().background(PILL),
        gap,
    );
    if merge {
        row.merge_children(MERGE_DISTANCE)
    } else {
        row
    }
}

/// Two pills under `merge_children`, at three gaps: overlapping, they are one
/// shape with no seam; closer than the distance, a concave neck joins them;
/// further apart, they are two shapes. That last row is held to the scene
/// without a merge, pixel for pixel, by the test after this one.
///
/// The overlapping pills' top and bottom edges are one line, and the merged
/// outline stays on it: edges that face the same way are not smoothed, or
/// the outline bulges past both by up to a quarter of the distance (#918).
#[test]
fn merged_pills_at_three_gaps() {
    const NAME: &str = "merged_pills_at_three_gaps";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let pixels = render_with_own_renderer(
        ctx,
        container()
            .padding(20.0)
            .layout(Flex::column().spacing(20.0))
            .children([-12.0, 6.0, 30.0].map(|gap| pill_row(gap, true))),
        (220.0, 188.0),
        1.0,
        BACKDROP,
    );
    // The first row spans x 20..124 and y 20..56.
    let bulge = "the overlapping pills' outline bulges past their edges";
    nothing_drawn_in(&pixels, 20..124, 8..18, bulge);
    nothing_drawn_in(&pixels, 20..124, 58..68, bulge);
    // The second row's pills are 6 px apart, at x 100..106.
    assert_ne!(
        rgba(&pixels, 103, 94),
        rgba(&pixels, 0, 0),
        "pills 6 px apart are not joined by a neck"
    );
    assert_golden(NAME, adapter, pixels);
}

/// Every pixel in `xs` × `ys` is the one at the origin, which every scenario
/// using this leaves as its backdrop; or `what` happened.
fn nothing_drawn_in(pixels: &Pixels, xs: Range<u32>, ys: Range<u32>, what: &str) {
    let drawn: Vec<_> = ys
        .flat_map(|y| xs.clone().map(move |x| (x, y)))
        .filter(|&(x, y)| rgba(pixels, x, y) != rgba(pixels, 0, 0))
        .collect();
    assert!(
        drawn.is_empty(),
        "{what}: {} pixels, first at {:?}, {:?} over {:?}",
        drawn.len(),
        drawn[0],
        rgba(pixels, drawn[0].0, drawn[0].1),
        rgba(pixels, 0, 0)
    );
}

const EDGE: Color = Color::rgb(0.30, 0.55, 0.90);
const CAST: Shadow = Shadow::new((6.0, 10.0), 4.0, 1.0, Color::rgb(0.9, 0.2, 0.2));

/// The neck of [`merged_pills_at_three_gaps`], with a shadow cast to one side
/// and a border: the container's own, along the merged outline, or each
/// pill's.
fn edged_pills(container_border: bool) -> Container {
    let edge = |c: Container| c.border(3.0, EDGE);
    let pill = || container().background(PILL);
    let row = if container_border {
        edge(pills(pill(), pill(), 6.0))
    } else {
        pills(edge(pill()), edge(pill()), 6.0)
    };
    row.merge_children(MERGE_DISTANCE).shadow(CAST)
}

/// `what` in the middle of a box `size` large.
fn centred(what: Container, size: (f32, f32)) -> Container {
    box_of(size.0, size.1)
        .layout(ZStack::new().align(Alignment::CENTER))
        .child(what)
}

/// A merged shape under a scale of 2 is the one a surface at scale 2 draws of
/// it at rest: the neck, the border and the shadow are as much of the shape as
/// the boxes are.
#[test]
fn a_merged_shape_scaled_is_the_shape_at_that_size() {
    const NAME: &str = "a_merged_shape_scaled_is_the_shape_at_that_size";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let (w, h) = (180.0, 90.0);
    for container_border in [true, false] {
        let at_rest = centred(edged_pills(container_border), (w, h));
        let scaled = centred(edged_pills(container_border).scale(2.0), (w * 2.0, h * 2.0));
        let expected = render_with_own_renderer(ctx, at_rest, (w, h), 2.0, BACKDROP);
        let drawn = render_with_own_renderer(ctx, scaled, (w * 2.0, h * 2.0), 1.0, BACKDROP);
        if let Some(report) = differences(NAME, &expected, &drawn) {
            panic!("with the container's border: {container_border}: {report}");
        }
    }
}

/// Merged with nothing, a member is the box it would be alone, its container's
/// border and shadow the box's own — scaled, turned, or both.
///
/// To the antialiasing: the two shaders find the width of a rounded corner's
/// edge differently, so a transform is held to what they differ by at rest.
#[test]
fn a_merged_shape_of_one_is_a_box_under_any_transform() {
    const NAME: &str = "a_merged_shape_of_one_is_a_box_under_any_transform";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let edge = |c: Container| c.border(3.0, EDGE).shadow(CAST);
    let size = (240.0, 200.0);
    let apart = |scale: (f32, f32), turn: f32| {
        let render = |what: Container| {
            let view = centred(what.scale(scale).rotate(turn), size);
            render_with_own_renderer(ctx, view, size, 1.0, BACKDROP)
        };
        let fill = || swatch(80.0, 36.0, PILL).corners(12.0);
        let alone = render(edge(fill()));
        let merged = render(edge(
            container().merge_children(MERGE_DISTANCE).child(fill()),
        ));
        let deltas = alone.data.iter().zip(&merged.data);
        deltas.map(|(a, m)| a.abs_diff(*m)).max().unwrap_or(0)
    };
    let at_rest = apart((1.0, 1.0), 0.0);
    assert!(at_rest < 64, "{at_rest} apart before any transform");
    for (scale, turn) in [
        ((0.5, 0.5), 0.0),
        ((2.0, 2.0), 0.0),
        ((1.0, 1.0), 90.0),
        ((1.5, 1.5), 30.0),
        ((-1.0, 1.0), 0.0),
        ((2.0, 1.0), 0.0),
    ] {
        let worst = apart(scale, turn);
        assert!(
            worst <= at_rest + TOLERANCE,
            "{worst} apart at a scale of {scale:?}, turned {turn}, and {at_rest} at rest"
        );
    }
}

/// Two pills and their neck at rest, half as large, and larger and turned, and
/// beside them a pill scaled alone, whose own border goes with it
/// while the distance stays the container's.
#[test]
fn merged_pills_under_a_transform() {
    const NAME: &str = "merged_pills_under_a_transform";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let cell = |what: Container| centred(what, (200.0, 130.0));
    let bordered = || container().background(PILL).border(2.0, EDGE);
    let view = container()
        .layout(Flex::column())
        .child(
            container()
                .layout(Flex::row())
                .child(cell(edged_pills(true)))
                .child(cell(edged_pills(true).scale(0.5))),
        )
        .child(
            container()
                .layout(Flex::row())
                .child(cell(edged_pills(false).scale(1.3).rotate(25.0)))
                .child(cell(
                    pills(bordered(), bordered().scale(1.5), 14.0).merge_children(MERGE_DISTANCE),
                )),
        );
    let pixels = render_with_own_renderer(ctx, view, (400.0, 260.0), 1.0, BACKDROP);
    assert_golden(NAME, adapter, pixels);
}

/// A 160 × 36 bar, merged at 32 with `member` centred inside it — the case of
/// a details pill going back into the bar it came out of (#918).
fn bar_holding(member: Container) -> Container {
    container()
        .layout(ZStack::new().align(Alignment::CENTER))
        .merge_children(32.0)
        .border(1.5, Color::rgb(0.95, 0.95, 0.95))
        .child(
            container()
                .width(160.0)
                .height(36.0)
                .corners(18.0)
                .background(PILL),
        )
        .child(member.background(Color::rgb(0.30, 0.55, 0.90)))
}

/// `members` in bars stacked 24 px apart, and not a pixel drawn past any bar's
/// top or bottom edge.
fn bars_keep_their_edges(name: &str, members: Vec<Container>) {
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let rows = members.len() as u32;
    let pixels = render_with_own_renderer(
        ctx,
        container()
            .padding(20.0)
            .layout(Flex::column().spacing(24.0))
            .children(members.into_iter().map(bar_holding)),
        (200.0, 40.0 + 36.0 * rows as f32 + 24.0 * (rows - 1) as f32),
        1.0,
        BACKDROP,
    );
    for row in 0..rows {
        let top = 20 + 60 * row;
        let bulge = format!("the member in row {row} bulges its bar's outline");
        nothing_drawn_in(&pixels, 20..180, top - 12..top, &bulge);
        nothing_drawn_in(&pixels, 20..180, top + 36..top + 48, &bulge);
    }
    assert_golden(name, adapter, pixels);
}

/// A pill inside a bar as it shrinks to nothing at the bar's middle: flush
/// with the bar's top and bottom edges, then 9, 15 and 18 px inside them. The
/// bar's outline is the bar's at every height, so the pill's going takes
/// nothing off it. A plain smooth minimum pushed it out by `(k - d)² / 4k`
/// for edges `d` apart — 8 px at the first height, and still 1.5 px at the
/// last.
#[test]
fn a_member_inside_another_leaves_its_edges_where_they_are() {
    bars_keep_their_edges(
        "a_member_inside_another_leaves_its_edges_where_they_are",
        [36.0, 18.0, 6.0, 0.0]
            .map(|height| container().width(64.0).height(height).corners(height / 2.0))
            .into(),
    );
}

/// The same for a member whose corners are a squircle, a bevel and a scoop,
/// flush with the bar's edges. Where a corner meets the edge the two outlines'
/// normals part, as they do in a fillet, so the angle between them alone let
/// the outline rise there — by 2, 3 and 6 px. What tells the two apart is
/// that the member's outline there is inside the bar.
#[test]
fn a_member_of_every_curvature_inside_another_leaves_its_edges_where_they_are() {
    bars_keep_their_edges(
        "a_member_of_every_curvature_inside_another_leaves_its_edges_where_they_are",
        [
            Corners::squircle(12.0),
            Corners::bevel(12.0),
            Corners::scoop(12.0),
        ]
        .map(|corners| container().width(64.0).height(36.0).corners(corners))
        .into(),
    );
}

/// A pill rising 2, 6 and 12 px out of the top of a bar, as a details pill
/// does on its way out of it. The shoulders that join it to the bar stay round,
/// and nothing rises past the pill's own top: a smooth minimum bulged it by up
/// to 7 px, and holding the outline inside the members' sides alone cut that
/// bulge off flat, wider than the pill, with a corner where it met the
/// shoulder.
#[test]
fn a_member_rising_out_of_another_keeps_round_shoulders() {
    const NAME: &str = "a_member_rising_out_of_another_keeps_round_shoulders";
    const RISES: [f32; 3] = [2.0, 6.0, 12.0];
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let pixels = render_with_own_renderer(
        ctx,
        container()
            .padding(20.0)
            .layout(Flex::column().spacing(36.0))
            .children(RISES.map(|rise| {
                bar_holding(
                    container()
                        .width(64.0)
                        .height(36.0)
                        .corners(18.0)
                        .translate((0.0, -rise)),
                )
            })),
        (200.0, 220.0),
        1.0,
        BACKDROP,
    );
    for (row, rise) in RISES.iter().enumerate() {
        let top = 20 + 72 * row as u32 - *rise as u32;
        let bulge = format!("a pill {rise} px out bulges past its own top");
        nothing_drawn_in(&pixels, 20..180, top - 12..top, &bulge);
        // Its top row is its own, x 82 to 118 with the caps' antialiasing:
        // cut flat at the top, it ran to 65 and 135. Two pixels out, the
        // shoulders reach that row themselves.
        if *rise >= 6.0 {
            let flat = format!("a pill {rise} px out is cut flat past its own top");
            nothing_drawn_in(&pixels, 20..79, top..top + 1, &flat);
            nothing_drawn_in(&pixels, 121..180, top..top + 1, &flat);
        }
    }
    assert_golden(NAME, adapter, pixels);
}

/// Two boxes side by side, merged at 24 with their tops and bottoms on one
/// line and a border round them: square ones touching and 3 and 6 px apart,
/// and round-cornered ones touching. The gap between them fills, the line they
/// share stays where it is — a smooth minimum lifted it where their corners
/// meet, by up to 6 px — and the border runs along it across the gap as wide
/// as along either box.
#[test]
fn members_side_by_side_keep_the_line_they_share() {
    const NAME: &str = "members_side_by_side_keep_the_line_they_share";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let pair = |gap: f32, corners: f32| {
        container()
            .layout(Flex::row().spacing(gap))
            .merge_children(24.0)
            .border(2.0, Color::rgb(0.95, 0.95, 0.95))
            .children([0, 1].map(|_| box_of(70.0, 30.0).corners(corners).background(PILL)))
    };
    let pixels = render_with_own_renderer(
        ctx,
        container()
            .padding(20.0)
            .layout(Flex::column().spacing(24.0))
            .child(pair(0.0, 0.0))
            .child(pair(3.0, 0.0))
            .child(pair(6.0, 0.0))
            .child(pair(0.0, 9.0)),
        (186.0, 232.0),
        1.0,
        BACKDROP,
    );
    // Over the pair's own span: a merged square corner antialiases the pixel
    // diagonally out from it, which a box drawn alone does not, on main as
    // here.
    for (row, gap) in [0, 3, 6, 0].into_iter().enumerate() {
        let top = 20 + 54 * row as u32;
        let span = 20..160 + gap;
        let bulge = format!("the pair in row {row} lifts the line it shares");
        nothing_drawn_in(&pixels, span.clone(), top - 12..top, &bulge);
        nothing_drawn_in(&pixels, span, top + 30..top + 42, &bulge);
        // The border runs across the gap as it runs along either box: the
        // same three rows from the top over the gap as over the first box.
        let over_gap = 90 + gap / 2;
        for y in top..top + 3 {
            assert_eq!(
                rgba(&pixels, over_gap, y),
                rgba(&pixels, 55, y),
                "the border over the gap in row {row} differs from the box's at y {y}"
            );
        }
    }
    assert_golden(NAME, adapter, pixels);
}

/// Further apart than the distance, two merged pills are the two pills drawn
/// alone, pixel for pixel: a smooth minimum leaves two distances further apart
/// than its reach as `min` leaves them, and each member is measured in its own
/// space, as a shape drawn alone is.
///
/// Its antialiased edge included. A shape drawn alone used to be drawn over a
/// quad exactly its own box, and lost the outer half of that edge with it,
/// where a merged shape's quad reaches the neck and kept it; every quad now
/// holds the fringe its edge is drawn in (#836).
#[test]
fn merged_pills_apart_are_the_pills_alone() {
    const NAME: &str = "merged_pills_apart_are_the_pills_alone";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let apart = |merge: bool| {
        render_with_own_renderer(
            ctx,
            container().padding(20.0).child(pill_row(30.0, merge)),
            (180.0, 76.0),
            1.0,
            BACKDROP,
        )
    };
    let (merged, alone) = (apart(true), apart(false));
    if let Some(report) = differences(NAME, &alone, &merged) {
        panic!("merged pills apart are not the pills alone: {report}");
    }
}

/// Two members whose borders differ — 1 px of one colour, 2 px of another —
/// and whose fills differ, close enough to join. The border runs along the
/// merged outline and is not drawn where they meet; its width and colour, and
/// the fill, blend from one to the other along the neck.
fn bordered_pills() -> Container {
    container().padding(20.0).child(
        pills(
            container()
                .background(Color::rgb(0.20, 0.35, 0.80))
                .border(1.0, Color::rgb(0.95, 0.95, 0.95)),
            container()
                .background(Color::rgb(0.65, 0.25, 0.60))
                .border(2.0, Color::rgb(0.30, 0.90, 0.70)),
            6.0,
        )
        .merge_children(MERGE_DISTANCE),
    )
}

#[test]
fn merged_borders_blend_along_the_neck() {
    golden(
        "merged_borders_blend_along_the_neck",
        (162.0, 76.0),
        1.0,
        BACKDROP,
        bordered_pills(),
    );
}

/// The same at twice the scale: the distances, the borders and the reach of
/// the smooth minimum are all lengths, and a length scaled twice or not at
/// all is invisible at 1x.
#[test]
fn merged_borders_blend_along_the_neck_at_scale_2x() {
    golden(
        "merged_borders_blend_along_the_neck_at_scale_2x",
        (162.0, 76.0),
        2.0,
        BACKDROP,
        bordered_pills(),
    );
}

/// A member with a gradient does not merge: it is drawn on its own, as it is
/// without `merge_children`, and its neighbour is a merged shape of one. No
/// neck forms between them although they are as close as the bordered pairs.
#[test]
fn a_gradient_member_is_drawn_unmerged() {
    golden(
        "a_gradient_member_is_drawn_unmerged",
        (162.0, 76.0),
        1.0,
        BACKDROP,
        container().padding(20.0).child(
            pills(
                container().gradient(LinearGradient::horizontal(
                    Color::rgb(0.20, 0.35, 0.80),
                    Color::rgb(0.30, 0.90, 0.70),
                )),
                container().background(PILL),
                6.0,
            )
            .merge_children(MERGE_DISTANCE),
        ),
    );
}

/// A member drawn as a layer — it blurs, or fades with a label over its
/// background — is drawn as it is without `merge_children`: its background
/// once, in its layer, blurred or faded with the rest of it. Were it in the
/// merged shape as well, a blurred box would keep the merged shape's sharp
/// edge under its blur, and a box at 0.5 would have its fill laid twice.
///
/// Held against the same row unmerged over every pixel left of the middle of
/// the gap: past it is the plain member's merged shape of one, whose quad keeps
/// the antialiasing row a box drawn alone cuts off, as
/// `merged_pills_apart_are_the_pills_alone` says.
#[test]
fn a_layer_member_draws_as_it_does_unmerged() {
    const NAME: &str = "a_layer_member_draws_as_it_does_unmerged";
    const PAD: f32 = 12.0;
    const BOX: (f32, f32) = (60.0, 40.0);
    const GAP: f32 = 4.0;
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    // Each with the point that shows it plainest: the blurred box's edge, which
    // the merged shape kept sharp, and the faded box's fill, laid twice.
    let inside = (PAD + 1.0) as u32;
    let centre = (PAD + BOX.0 / 2.0) as u32;
    let middle = (PAD + BOX.1 / 2.0) as u32;
    type Layer = fn(Container) -> Container;
    let layered: [(&str, Layer, u32); 2] = [
        ("blurred by 6", |member| member.blur(6.0), inside),
        ("at opacity 0.5", |member| member.opacity(0.5), centre),
    ];
    for (how, layer, at) in layered {
        let row = |merge: bool| {
            let first = swatch(BOX.0, BOX.1, Color::RED)
                .layout(Flex::row().main_alignment(MainAlignment::Center))
                .child(label("Ab", 16.0));
            let row = container()
                .layout(Flex::row().spacing(GAP))
                .child(layer(first))
                .child(swatch(BOX.0, BOX.1, Color::RED));
            let row = if merge { row.merge_children(12.0) } else { row };
            render_with_own_renderer(
                ctx,
                container().padding(PAD).child(row),
                (PAD + BOX.0 + GAP + BOX.0 + PAD, PAD + BOX.1 + PAD),
                1.0,
                Color::BLACK,
            )
        };
        let (merged, alone) = (row(true), row(false));
        let red = |pixels: &Pixels| pixels.data[((middle * pixels.width + at) * 4) as usize];
        assert!(
            red(&merged).abs_diff(red(&alone)) <= 1,
            "the member {how} reads red {} merged and {} unmerged at ({at}, {middle})",
            red(&merged),
            red(&alone)
        );
        let middle_of_gap = (PAD + BOX.0 + GAP / 2.0) as u32;
        for (index, (m, a)) in merged.data.chunks(4).zip(alone.data.chunks(4)).enumerate() {
            let (x, y) = (index as u32 % merged.width, index as u32 / merged.width);
            assert!(
                x >= middle_of_gap || m.iter().zip(a).all(|(p, q)| p.abs_diff(*q) <= 1),
                "the member {how} is {m:?} merged and {a:?} unmerged at ({x}, {y}): \
                 its background is drawn by the merged shape as well as in its layer"
            );
        }
    }
}

/// Two translucent pills that blur what the surface drew beneath them, close
/// enough to join, the round one carried there by a translation. Thin
/// stripes, so a pixel that is not blurred shows an edge a row away.
fn frosted_pills() -> Container {
    let frost = Color::rgba(0.10, 0.10, 0.12, 0.45);
    let frosted = || {
        container()
            .background(frost)
            .backdrop_blur(BackdropBlur::new(8.0).sources(BackdropSources::SURFACE))
    };
    container()
        .width(fill())
        .height(fill())
        .layout(ZStack::new())
        .children([
            stripes(200.0, 13, 6.0).into_any(),
            container()
                .padding([21.0, 20.0])
                .child(pills(frosted(), frosted(), 6.0).merge_children(MERGE_DISTANCE))
                .into_any(),
        ])
}

/// The frost of two merged pills follows the merged outline, neck included,
/// so the fill lands on the same blur along the whole of it. It used to
/// follow each pill's own box: the neck showed the stripes sharp through the
/// fill, and the merged fill was blurred along with what was behind it (#847).
///
/// Before the golden, the neck's own middle column says it: blurred by 8, no
/// two rows beside each other there are as far apart as two stripes are.
#[test]
fn merged_pills_blur_their_neck() {
    const NAME: &str = "merged_pills_blur_their_neck";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let pixels = render_with_own_renderer(ctx, frosted_pills(), (180.0, 78.0), 1.0, BACKDROP);
    // The pills stand at y 21 to 57, and the gap between them at x 100 to 106.
    let (x, centre) = (103, 39);
    let red = |y: u32| pixels.data[((y * pixels.width + x) * 4) as usize];
    let step = (centre - 6..centre + 6)
        .map(|y| red(y).abs_diff(red(y + 1)))
        .max()
        .unwrap();
    assert!(
        step < 24,
        "the neck at x = {x} steps by {step} of 255 from one row to the next: \
         the stripes behind it are sharp, not blurred"
    );
    assert_golden(NAME, adapter, pixels);
}

/// A frosted member stays as translucent merged as it is alone: its blur reads
/// what lies behind the merged shape, never the merged fill (#847).
///
/// The blurs used to run after the merged shape had been drawn, so each one
/// read the merged fill. Over an opaque backdrop that hardly shows — a uniform
/// fill blurred is the same fill — but a bar's surface is transparent, and the
/// compositor shows what is behind it through what the surface leaves
/// uncovered. There the blurred fill was laid over the fill a second time, and
/// a fill at 0.86 came out at 0.98: an island nearly opaque, with only the
/// neck, which had no blur, still translucent.
///
/// So the surface here is transparent, and the alpha it is left with is read
/// at the middle of each member and of the neck: the fill's own, everywhere.
#[test]
fn a_merged_frosted_member_stays_translucent() {
    const NAME: &str = "a_merged_frosted_member_stays_translucent";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    let frosted = || {
        container()
            .background(Color::rgba(0.10, 0.10, 0.12, 0.86))
            .backdrop_blur(8.0)
    };
    let island = container()
        .padding([21.0, 20.0])
        .child(pills(frosted(), frosted(), 6.0).merge_children(MERGE_DISTANCE));
    let pixels = render_with_own_renderer(ctx, island, (180.0, 78.0), 1.0, Color::TRANSPARENT);
    let fill = (0.86f32 * 255.0).round() as u8;
    for (x, what) in [
        (60u32, "the long member"),
        (103, "the neck"),
        (124, "the round member"),
    ] {
        let alpha = pixels.data[((39 * pixels.width + x) * 4 + 3) as usize];
        assert!(
            alpha.abs_diff(fill) <= 2,
            "{what} at x = {x} is left at alpha {alpha} of 255 where its fill is {fill}: \
             its blur read the merged fill and laid it over itself"
        );
    }
}

/// The merging container's shadow is the merged shape's: cast around the
/// neck as well as the members, once, rather than around the container's box
/// or around each member. The round member is turned, which it shows nothing
/// of, but which carries its distance through a placement that is not a
/// translation.
#[test]
fn a_merged_shape_casts_one_shadow() {
    let light = Color::rgb(0.92, 0.92, 0.94);
    golden(
        "a_merged_shape_casts_one_shadow",
        (190.0, 110.0),
        1.0,
        light,
        container().padding(36.0).child(
            container()
                .layout(Flex::row())
                .merge_children(MERGE_DISTANCE)
                .shadow(Shadow::new(
                    (0.0, 6.0),
                    8.0,
                    0.0,
                    Color::BLACK.with_alpha(0.45),
                ))
                .child(swatch(80.0, 36.0, Color::WHITE).corners(18.0))
                .child(
                    swatch(36.0, 36.0, Color::WHITE)
                        .corners(12.0)
                        .rotate(45.0)
                        .translate((8.0, 0.0)),
                ),
        ),
    );
}

/// A merging container that casts two outer shadows casts both from the
/// merged shape — the second drawn as the merged shape again, beneath it, for
/// that shadow alone — and a member's own shadow is drawn beneath the merged
/// shape rather than over it.
#[test]
fn a_merged_shape_casts_every_outer_shadow() {
    let light = Color::rgb(0.92, 0.92, 0.94);
    golden(
        "a_merged_shape_casts_every_outer_shadow",
        (190.0, 110.0),
        1.0,
        light,
        container().padding(36.0).child(
            container()
                .layout(Flex::row())
                .merge_children(MERGE_DISTANCE)
                .shadow([
                    Shadow::new((0.0, 2.0), 2.0, 0.0, Color::BLACK.with_alpha(0.4)),
                    Shadow::new(
                        (10.0, 8.0),
                        6.0,
                        0.0,
                        Color::rgb(0.2, 0.3, 0.9).with_alpha(0.5),
                    ),
                ])
                .child(swatch(80.0, 36.0, Color::WHITE).corners(18.0))
                .child(
                    swatch(36.0, 36.0, Color::WHITE)
                        .corners(18.0)
                        .shadow(Shadow::new(
                            (0.0, -8.0),
                            4.0,
                            0.0,
                            Color::rgb(0.9, 0.2, 0.2),
                        ))
                        .translate((6.0, 0.0)),
                ),
        ),
    );
}

/// A distance of zero is a plain union: two pills that overlap are one shape
/// with no seam, and two that do not overlap are left exactly apart, with no
/// neck however close.
#[test]
fn a_merge_at_distance_zero_is_a_plain_union() {
    golden(
        "a_merge_at_distance_zero_is_a_plain_union",
        (220.0, 132.0),
        1.0,
        BACKDROP,
        container()
            .padding(20.0)
            .layout(Flex::column().spacing(20.0))
            .children([-12.0, 2.0].map(|gap| {
                pills(
                    container().background(PILL),
                    container().background(Color::rgb(0.30, 0.70, 0.90)),
                    gap,
                )
                .merge_children(0.0)
            })),
    );
}

/// A merged shape is drawn in world space, unlike any other instance, and is
/// cut by the clip its container sits under all the same: here a rounded
/// card that hides its overflow, with the bubble half outside it.
#[test]
fn a_merged_shape_is_cut_by_its_clip() {
    golden(
        "a_merged_shape_is_cut_by_its_clip",
        (180.0, 96.0),
        1.0,
        BACKDROP,
        container().padding(10.0).child(
            container()
                .width(130.0)
                .height(76.0)
                .corners(24.0)
                .overflow(Overflow::Hidden)
                .background(Color::rgb(0.20, 0.20, 0.26))
                .padding(20.0)
                .child(pill_row(6.0, true)),
        ),
    );
}

const NECK_BORDER: f32 = 3.0;
const NECK_REACH: f32 = 24.0;
/// Where the panel's sides meet the bar's top, in pixels at scale 1.
const NECK_CORNERS: [(u32, u32); 2] = [(60, 80), (120, 80)];

/// A panel standing on a wider bar, merged: where each of the panel's sides
/// meets the bar's top the two join in a concave fillet, and the border runs
/// round it. Red on black, so a pixel's red is how much of it the border
/// covers.
fn panel_on_bar() -> Container {
    let member = |w: f32, h: f32| {
        container()
            .width(w)
            .height(h)
            .background(Color::rgb(0.0, 0.0, 0.0))
            .border(NECK_BORDER, Color::rgb(1.0, 0.0, 0.0))
    };
    container().padding(20.0).child(
        container()
            .layout(Flex::column())
            .child(member(60.0, 60.0).translate((40.0, 0.0)))
            .child(member(160.0, 40.0))
            .merge_children(NECK_REACH),
    )
}

/// A merged border is as wide through the neck as along a straight edge
/// (#885). The smooth minimum that joins the members is not a distance in the
/// neck: it changes more slowly than one, by √2 where two edges meet at a
/// right angle as they do here, so a band of it `border_width` deep swelled
/// there.
///
/// Measured from the pixels, as the summed coverage across each: down a column
/// through the bar's bottom edge, and out along each fillet's bisector, where
/// a step from one pixel to the next is √2 pixels long.
#[test]
fn a_merged_border_is_as_wide_through_the_neck_as_along_an_edge() {
    const NAME: &str = "a_merged_border_is_as_wide_through_the_neck_as_along_an_edge";
    let Some((ctx, adapter)) = rasterizer(NAME) else {
        return;
    };
    let pixels = render_with_own_renderer(
        ctx,
        panel_on_bar(),
        (200.0, 140.0),
        1.0,
        Color::rgb(0.0, 0.0, 0.0),
    );
    let covered = |x: u32, y: u32| f32::from(red_at(&pixels, x, y)) / 255.0;

    let edge: f32 = (100..140).map(|y| covered(150, y)).sum();
    assert!(
        (edge - NECK_BORDER).abs() < 0.25,
        "the straight edge is the border's own width, got {edge}"
    );
    // Up and away from the panel: leftwards from its left side, rightwards
    // from its right.
    for ((x, y), away) in NECK_CORNERS.into_iter().zip([-1, 1]) {
        let neck = (0..NECK_REACH as i32)
            .map(|i| {
                // The pixel whose centre is `i + ½` out along the bisector.
                let x = x as i32 + if away > 0 { i } else { -1 - i };
                covered(x as u32, y - 1 - i as u32)
            })
            .sum::<f32>()
            * std::f32::consts::SQRT_2;
        assert!(
            (neck - edge).abs() < 0.35,
            "through the neck the border is {neck} px wide, along the edge {edge} px"
        );
    }
    assert_golden(NAME, adapter, pixels);
}

/// A scroller is cut inside its border, as CSS cuts at the padding box: the
/// content, filling every scroller past each edge, leaves the whole border
/// showing, corners included (#764).
///
/// The inner corners are the outer radius less the border, the curvature kept,
/// so each cell asks a different question of that subtraction: a circle, a
/// squircle under a thick border, and a radius smaller than its border, whose
/// inner corner is square. Content cut at the outer edge instead covers the
/// border on every side of all three.
#[test]
fn a_scroller_is_cut_inside_its_border() {
    golden(
        "a_scroller_is_cut_inside_its_border",
        BORDERED_SCROLLERS_SIZE,
        1.0,
        BACKDROP,
        bordered_scrollers(),
    );
}

/// The same three at scale 2, where a border two pixels wide at scale 1 is four
/// and an inset that missed the scale would show as a seam.
#[test]
fn a_scroller_is_cut_inside_its_border_at_scale_2x() {
    golden(
        "a_scroller_is_cut_inside_its_border_at_scale_2x",
        BORDERED_SCROLLERS_SIZE,
        2.0,
        BACKDROP,
        bordered_scrollers(),
    );
}

const BORDERED_SCROLLERS_SIZE: (f32, f32) = (380.0, 140.0);

/// One scene for both scales.
fn bordered_scrollers() -> Container {
    let scroller = |corners: Corners, border: f32| {
        box_of(100.0, 100.0)
            .corners(corners)
            .border(border, Color::WHITE)
            .scroll(Scroll::vertical().visibility(ScrollbarVisibility::Hidden))
            .child(colour_rows(30.0, 2))
    };

    container()
        .background(BACKDROP)
        .padding(20.0)
        .layout(Flex::row().spacing(20.0))
        .child(scroller(Corners::rounded(28.0), 3.0))
        .child(scroller(Corners::squircle(32.0), 8.0))
        .child(scroller(Corners::rounded(4.0), 6.0))
}

/// A card that hides its overflow still casts its shadow: the clip cuts what
/// it holds, not the card itself, as CSS's overflow clip leaves the box's own
/// shadow alone. The card's own clip used to cut its own commands too, and
/// erased the whole shadow (#764).
///
/// Its rows fill it side to side and run past its bottom, so the same picture
/// says the border is not covered either.
#[test]
fn a_card_that_hides_its_overflow_keeps_its_shadow() {
    golden(
        "a_card_that_hides_its_overflow_keeps_its_shadow",
        (170.0, 170.0),
        1.0,
        Color::rgb(0.55, 0.57, 0.62),
        container().padding(25.0).child(
            box_of(110.0, 110.0)
                .corners(24.0)
                .border(3.0, Color::WHITE)
                .background(Color::rgb(0.20, 0.22, 0.30))
                .shadow(Shadow::new(
                    (6.0, 10.0),
                    14.0,
                    0.0,
                    Color::rgba(0.0, 0.0, 0.0, 0.9),
                ))
                .overflow(Overflow::Hidden)
                .child(colour_rows(34.0, 1)),
        ),
    );
}

// ---------------------------------------------------------------------------
// Layers
// ---------------------------------------------------------------------------

/// One pixel of a render, as `[r, g, b, a]`.
fn rgba(pixels: &Pixels, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * pixels.width + x) * 4) as usize;
    [
        pixels.data[i],
        pixels.data[i + 1],
        pixels.data[i + 2],
        pixels.data[i + 3],
    ]
}

/// Whether two pixels are the same within the tolerance the goldens allow.
fn same_pixel(a: [u8; 4], b: [u8; 4]) -> bool {
    (0..4).all(|c| a[c].abs_diff(b[c]) <= TOLERANCE)
}

const CARD_RED: Color = Color::rgb(0.85, 0.20, 0.20);
const TILE_BLUE: Color = Color::rgb(0.15, 0.40, 0.90);

/// A red card holding a blue tile and a label, the tile over the card's
/// background and the label over both — the overlap a fade has to keep.
fn card_with_a_tile() -> Container {
    swatch(120.0, 80.0, CARD_RED)
        .corners(12.0)
        .padding(16.0)
        .layout(Flex::row().spacing(8.0))
        .child(swatch(48.0, 48.0, TILE_BLUE).corners(8.0))
        .child(label("Ag", 22.0))
}

/// The scene the two opacity modes are drawn in: the card at half opacity.
fn faded_card(mode: OpacityMode) -> Container {
    container()
        .padding(20.0)
        .child(card_with_a_tile().opacity(0.5).opacity_mode(mode))
}

/// Under a half opacity the tile shows the card's red through it when every
/// draw fades on its own, and shows only its own blue when the card fades as
/// one picture — which is what CSS draws, and what a cross-fade has to.
///
/// Read off the pixels rather than left to the golden alone: inside the tile
/// the group render is the tile at half over the backdrop, exactly, and the
/// modulated one is not.
#[test]
fn group_opacity_fades_an_overlap_as_one_picture() {
    let name = "group_opacity_fades_an_overlap_as_one_picture";
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let logical = (160.0, 120.0);
    let group =
        render_with_own_renderer(ctx, faded_card(OpacityMode::Auto), logical, 1.0, BACKDROP);
    let each = render_with_own_renderer(
        ctx,
        faded_card(OpacityMode::Modulate),
        logical,
        1.0,
        BACKDROP,
    );
    // The tile without the card under it, at half: what the group must show.
    let alone = render_with_own_renderer(
        ctx,
        container().padding(20.0).child(
            box_of(120.0, 80.0)
                .padding(16.0)
                .layout(Flex::row())
                .child(swatch(48.0, 48.0, TILE_BLUE.with_alpha(0.5)).corners(8.0)),
        ),
        logical,
        1.0,
        BACKDROP,
    );

    // The middle of the tile: card padding 16, tile 48 — well inside both.
    let (x, y) = (20 + 16 + 24, 20 + 16 + 24);
    assert!(
        same_pixel(rgba(&group, x, y), rgba(&alone, x, y)),
        "inside the tile the faded card shows {:?}, where the tile alone at \
         half shows {:?}: the card's red is showing through",
        rgba(&group, x, y),
        rgba(&alone, x, y)
    );
    assert!(
        !same_pixel(rgba(&each, x, y), rgba(&alone, x, y)),
        "modulation is supposed to show the card through the tile, and \
         drew {:?}",
        rgba(&each, x, y)
    );
    // Outside the tile, on the card alone, the two agree: there is only one
    // draw there to fade.
    let (cx, cy) = (20 + 120 - 6, 20 + 40);
    assert!(
        same_pixel(rgba(&group, cx, cy), rgba(&each, cx, cy)),
        "where only the card draws, a group fade and a modulated one are the \
         same picture: {:?} against {:?}",
        rgba(&group, cx, cy),
        rgba(&each, cx, cy)
    );
    assert_golden(name, adapter, group);
}

/// The same at one and a half, where a logical pixel is not a whole number
/// of physical ones and the texture is laid down a fraction of a pixel off the
/// surface's grid — resampled, which is what a layer costs there.
#[test]
fn group_opacity_fades_an_overlap_as_one_picture_at_scale_1_5x() {
    golden(
        "group_opacity_fades_an_overlap_as_one_picture_at_scale_1_5x",
        (160.0, 120.0),
        1.5,
        BACKDROP,
        faded_card(OpacityMode::Auto),
    );
}

/// A control with a fill, a label and an icon, at whatever `fade` does to it —
/// `card_with_a_tile` with an image where its tile is, so the fade reaches all
/// three pipelines a control draws with.
fn control_faded(fade: impl FnOnce(Container) -> Container) -> Container {
    container().padding(20.0).child(fade(
        swatch(160.0, 64.0, CARD_RED)
            .corners(12.0)
            .padding(12.0)
            .layout(Flex::row().spacing(10.0))
            .child(
                box_of(40.0, 40.0).child(image(checkerboard(40, 8)).content_fit(ContentFit::Fill)),
            )
            .child(label("Off", 22.0)),
    ))
}

/// A disabled state that declares an opacity fades the whole control — its
/// fill, its label and its icon — as the same opacity declared on it does, to
/// the pixel: the override is a value for the container's own `opacity`, not a
/// second way of fading.
#[test]
fn a_disabled_opacity_fades_the_control_as_its_own_opacity_does() {
    let name = "a_disabled_opacity_fades_the_control_as_its_own_opacity_does";
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let logical = (200.0, 104.0);
    let disabled = render_with_own_renderer(
        ctx,
        control_faded(|c| c.enabled(false).when_disabled(|s| s.opacity(0.4))),
        logical,
        1.0,
        BACKDROP,
    );
    let declared = render_with_own_renderer(
        ctx,
        control_faded(|c| c.opacity(0.4)),
        logical,
        1.0,
        BACKDROP,
    );
    if let Some(report) = differences(&format!("{name}.declared"), &declared, &disabled) {
        panic!(
            "a disabled opacity of 0.4 is not the control at `opacity(0.4)`: {report} \
             (expected is the declared opacity, actual is the disabled state)"
        );
    }
    assert!(
        disabled.data == declared.data,
        "within tolerance of `opacity(0.4)`, but not the same picture: the two \
         are one value through one path, so not a byte may differ"
    );
    assert_golden(name, adapter, disabled);
}

/// A fade over draws that never overlap is drawn without a layer, and is the
/// picture modulation draws — to the pixel, since it *is* modulation.
///
/// The draw calls in `tests/draw_calls_are_counted.rs` are what say no texture
/// was drawn; this says that what was drawn instead is right.
#[test]
fn an_opacity_over_nothing_that_overlaps_is_drawn_without_a_layer() {
    let name = "an_opacity_over_nothing_that_overlaps_is_drawn_without_a_layer";
    let row = |mode: OpacityMode| {
        container().padding(20.0).child(
            container()
                .layout(Flex::row().spacing(12.0))
                .opacity(0.5)
                .opacity_mode(mode)
                .children([
                    swatch(40.0, 40.0, CARD_RED).corners(8.0).into_any(),
                    swatch(40.0, 40.0, TILE_BLUE).corners(20.0).into_any(),
                    box_of(40.0, 40.0)
                        .child(image(checkerboard(40, 10)).content_fit(ContentFit::Fill))
                        .into_any(),
                ]),
        )
    };
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let logical = (200.0, 80.0);
    let auto = render_with_own_renderer(ctx, row(OpacityMode::Auto), logical, 1.0, BACKDROP);
    let each = render_with_own_renderer(ctx, row(OpacityMode::Modulate), logical, 1.0, BACKDROP);
    if let Some(report) = differences(&format!("{name}.modulated"), &each, &auto) {
        panic!("a fade over nothing that overlaps is not the modulated picture: {report}");
    }
    assert_golden(name, adapter, auto);
}

/// A blur of nothing is still a layer — declaring one is what makes it — and
/// a layer laid down unblurred, at full opacity and on the pixel grid, is the
/// picture drawn without one. Then the same card blurred by eight.
#[test]
fn a_layer_blurred_by_nothing_is_the_scene_without_one() {
    let name = "a_layer_blurred_by_nothing_is_the_scene_without_one";
    let scene = |blur: Option<f32>| {
        let card = card_with_a_tile();
        container().padding(24.0).child(match blur {
            Some(radius) => card.blur(radius),
            None => card,
        })
    };
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let logical = (170.0, 130.0);
    let plain = render_with_own_renderer(ctx, scene(None), logical, 1.0, BACKDROP);
    let nothing = render_with_own_renderer(ctx, scene(Some(0.0)), logical, 1.0, BACKDROP);
    if let Some(report) = differences(&format!("{name}.plain"), &plain, &nothing) {
        panic!("a layer blurred by nothing is not the scene without one: {report}");
    }
    assert_golden(name, adapter, nothing);
    golden(
        "a_layer_blurred_by_eight",
        logical,
        1.0,
        BACKDROP,
        scene(Some(8.0)),
    );
}

/// The blur at twice the scale, where its working texture is shrunk by a
/// different factor for the same logical radius.
#[test]
fn a_layer_blurred_by_eight_at_scale_2x() {
    golden(
        "a_layer_blurred_by_eight_at_scale_2x",
        (170.0, 130.0),
        2.0,
        BACKDROP,
        container()
            .padding(24.0)
            .child(card_with_a_tile().blur(8.0)),
    );
}

/// A layer inside a layer, the inner one drawn first. The outer fades and
/// turns, so its own texture is laid down by a transform; the inner card is
/// blurred, and overlaps a label the outer holds beside it.
#[test]
fn layers_nest_inner_first() {
    let inner = card_with_a_tile().blur(2.0);
    let outer = container()
        .padding(12.0)
        .background(Color::rgb(0.95, 0.85, 0.30))
        .corners(16.0)
        .layout(ZStack::new())
        .child(inner)
        .child(label("over", 18.0).color(Color::BLACK))
        .rotate(8.0)
        .opacity(0.6);
    golden(
        "layers_nest_inner_first",
        (220.0, 160.0),
        1.0,
        BACKDROP,
        container().padding(30.0).child(outer),
    );
}

/// A frost inside a layer frosts what the layer drew beneath it and nothing
/// behind it: the stripes under the panel stay sharp, and the two bars the
/// panel holds are what the glass blurs — CSS's Backdrop Root. A fade alone
/// does not make a layer of a subtree that frosts (see
/// `a_fading_frost_keeps_frosting_what_is_beneath_it`), so the panel declares
/// a blur of nothing, which always does.
#[test]
fn a_backdrop_inside_a_layer_frosts_only_the_layer() {
    let panel = container()
        .width(220.0)
        .height(120.0)
        .layout(ZStack::new())
        .child(
            container()
                .layout(Flex::column().spacing(20.0))
                .padding(20.0)
                .child(swatch(180.0, 14.0, Color::rgb(0.95, 0.85, 0.30)))
                .child(swatch(180.0, 14.0, Color::rgb(0.30, 0.85, 0.40))),
        )
        .child(
            container().padding(40.0).child(
                box_of(140.0, 40.0)
                    .corners(10.0)
                    .background(Color::rgba(1.0, 1.0, 1.0, 0.15))
                    .backdrop_blur(BackdropBlur::new(10.0).sources(BackdropSources::SURFACE)),
            ),
        )
        .blur(0.0)
        .opacity(0.8);
    golden(
        "a_backdrop_inside_a_layer_frosts_only_the_layer",
        (280.0, 160.0),
        1.0,
        BACKDROP,
        container()
            .width(fill())
            .height(fill())
            .layout(ZStack::new())
            .child(stripes(280.0, 10, 16.0))
            .child(container().padding(30.0).child(panel)),
    );
}

/// A card holding a rounded clip whose tile runs past its corner, its own
/// corner cut off by a rounded clip around it — a clip inside the layer, and
/// one outside.
fn clipped_card(declare: impl Fn(Container) -> Container) -> Container {
    let inner = box_of(64.0, 48.0)
        .corners(12.0)
        .overflow(Overflow::Hidden)
        .child(
            swatch(64.0, 48.0, TILE_BLUE)
                .corners(20.0)
                .translate((24.0, 20.0)),
        );
    let card = swatch(120.0, 80.0, CARD_RED)
        .corners(12.0)
        .padding(16.0)
        .child(inner);
    container().padding(24.0).child(
        box_of(130.0, 120.0)
            .corners(30.0)
            .overflow(Overflow::Hidden)
            .child(declare(card)),
    )
}

/// The clips inside a layer cut its content where they would cut it without
/// one, and the clips around it cut the composite: a layer laid down
/// unblurred, at full opacity and on the pixel grid, is the scene without it —
/// the rounded clip inside the card and the one cutting the card's corner off
/// included. At one and at one and a half, where the texture's origin is a
/// different number of physical pixels from the card's own.
///
/// The faded card beside it is the golden.
#[test]
fn clips_inside_a_layer_cut_where_they_cut_without_one() {
    let name = "clips_inside_a_layer_cut_where_they_cut_without_one";
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let logical = (180.0, 170.0);
    for scale in [1.0, 1.5] {
        let plain = render_with_own_renderer(ctx, clipped_card(|c| c), logical, scale, BACKDROP);
        let layered =
            render_with_own_renderer(ctx, clipped_card(|c| c.blur(0.0)), logical, scale, BACKDROP);
        if let Some(report) = differences(&format!("{name}.{scale}x"), &plain, &layered) {
            panic!("at {scale}x, a layer moved what its clips cut: {report}");
        }
    }
    let faded = render_with_own_renderer(
        ctx,
        clipped_card(|c| c.opacity(0.5)),
        logical,
        1.0,
        BACKDROP,
    );
    assert_golden(name, adapter, faded);
}

/// The same clips on the path where the fade needs no texture: the card has
/// no background, so nothing in it overlaps, and its content is put back where
/// it stands with its clips placed again under the ones around it. That is the
/// picture modulation draws, to the pixel.
#[test]
fn clips_inside_a_fade_that_needs_no_layer_cut_as_modulation_does() {
    let name = "clips_inside_a_fade_that_needs_no_layer_cut_as_modulation_does";
    let Some((ctx, _)) = rasterizer(name) else {
        return;
    };
    let scene = |mode: OpacityMode| {
        let inner = box_of(64.0, 48.0)
            .corners(12.0)
            .overflow(Overflow::Hidden)
            .child(
                swatch(64.0, 48.0, TILE_BLUE)
                    .corners(20.0)
                    .translate((24.0, 20.0)),
            );
        container().padding(24.0).child(
            box_of(130.0, 120.0)
                .corners(30.0)
                .overflow(Overflow::Hidden)
                .child(
                    box_of(120.0, 80.0)
                        .padding(16.0)
                        .translate((0.0, 1.5))
                        .opacity(0.5)
                        .opacity_mode(mode)
                        .child(inner),
                ),
        )
    };
    for scale in [1.0, 1.5] {
        let each = render_with_own_renderer(
            ctx,
            scene(OpacityMode::Modulate),
            (180.0, 170.0),
            scale,
            BACKDROP,
        );
        let auto = render_with_own_renderer(
            ctx,
            scene(OpacityMode::Auto),
            (180.0, 170.0),
            scale,
            BACKDROP,
        );
        if let Some(report) = differences(&format!("{name}.{scale}x"), &each, &auto) {
            panic!("at {scale}x, a fade put back without a layer is not modulation: {report}");
        }
    }
}

/// A frosted panel fading is not a layer: its frost keeps frosting what guido
/// drew beneath it in the surface for the whole of the fade, rather than
/// seeing nothing until the fade ends and popping back. It is the picture the
/// per-draw fade gives, to the pixel, at every step of the fade.
#[test]
fn a_fading_frost_keeps_frosting_what_is_beneath_it() {
    let name = "a_fading_frost_keeps_frosting_what_is_beneath_it";
    let scene = |opacity: f32, mode: OpacityMode| {
        let panel = box_of(140.0, 80.0)
            .corners(18.0)
            .background(Color::rgba(1.0, 1.0, 1.0, 0.18))
            .border(1.0, Color::rgba(1.0, 1.0, 1.0, 0.4))
            .backdrop_blur(BackdropBlur::new(12.0).sources(BackdropSources::SURFACE))
            .layout(
                Flex::row()
                    .main_alignment(MainAlignment::Center)
                    .cross_alignment(CrossAlignment::Center),
            )
            .child(label("Frost", 26.0))
            .opacity(opacity)
            .opacity_mode(mode);
        container()
            .width(fill())
            .height(fill())
            .layout(ZStack::new())
            .child(stripes(200.0, 9, 14.0))
            .child(container().padding(30.0).child(panel))
    };
    let Some((ctx, adapter)) = rasterizer(name) else {
        return;
    };
    let logical = (200.0, 140.0);
    for opacity in [0.25, 0.5, 0.75, 0.99] {
        let auto = render_with_own_renderer(
            ctx,
            scene(opacity, OpacityMode::Auto),
            logical,
            1.0,
            BACKDROP,
        );
        let each = render_with_own_renderer(
            ctx,
            scene(opacity, OpacityMode::Modulate),
            logical,
            1.0,
            BACKDROP,
        );
        if let Some(report) = differences(&format!("{name}.{opacity}"), &each, &auto) {
            panic!("at {opacity}, a fading frost is not the per-draw fade: {report}");
        }
    }
    let half = render_with_own_renderer(ctx, scene(0.5, OpacityMode::Auto), logical, 1.0, BACKDROP);
    assert_golden(name, adapter, half);
}

/// A layer standing a fraction of a pixel off the surface's grid draws its
/// content at that fraction, so the texture lands on the grid and the layer is
/// the scene without it — at one and at one and a half.
#[test]
fn a_layer_off_the_pixel_grid_draws_its_content_on_it() {
    let name = "a_layer_off_the_pixel_grid_draws_its_content_on_it";
    let scene = |layered: bool| {
        let card = card_with_a_tile().translate((0.5, 0.25));
        container()
            .padding(24.0)
            .child(if layered { card.blur(0.0) } else { card })
    };
    let Some((ctx, _)) = rasterizer(name) else {
        return;
    };
    for scale in [1.0, 1.5] {
        let plain = render_with_own_renderer(ctx, scene(false), (170.0, 130.0), scale, BACKDROP);
        let layered = render_with_own_renderer(ctx, scene(true), (170.0, 130.0), scale, BACKDROP);
        if let Some(report) = differences(&format!("{name}.{scale}x"), &plain, &layered) {
            panic!("at {scale}x, a layer off the grid is not the scene without it: {report}");
        }
    }
}

/// Paths drawn inside a layer land where they land without one: the path
/// pipeline projects against the texture it is drawn into.
#[test]
fn paths_inside_a_layer_are_drawn_where_they_are_without_one() {
    let name = "paths_inside_a_layer_are_drawn_where_they_are_without_one";
    let scene = |layered: bool| {
        let card =
            swatch(120.0, 100.0, CARD_RED)
                .corners(12.0)
                .child(drawing(100.0, 90.0, |ctx| {
                    ctx.draw_path(&star(50.0, 45.0, 40.0), Fill::color(TILE_BLUE), None)
                }));
        container()
            .padding(24.0)
            .child(if layered { card.blur(0.0) } else { card })
    };
    let Some((ctx, _)) = rasterizer(name) else {
        return;
    };
    for scale in [1.0, 2.0] {
        let plain = render_with_own_renderer(ctx, scene(false), (170.0, 150.0), scale, BACKDROP);
        let layered = render_with_own_renderer(ctx, scene(true), (170.0, 150.0), scale, BACKDROP);
        if let Some(report) = differences(&format!("{name}.{scale}x"), &plain, &layered) {
            panic!("at {scale}x, a path inside a layer moved: {report}");
        }
    }
}

/// Merged shapes drawn inside a layer land where they land without one: the
/// merged-shape pipeline projects against the texture it is drawn into, and
/// reads its members from the same records.
#[test]
fn merged_shapes_inside_a_layer_are_drawn_where_they_are_without_one() {
    let name = "merged_shapes_inside_a_layer_are_drawn_where_they_are_without_one";
    let scene = |layered: bool| {
        let card = swatch(200.0, 76.0, CARD_RED)
            .corners(12.0)
            .padding(20.0)
            .child(pill_row(6.0, true));
        container()
            .padding(24.0)
            .child(if layered { card.blur(0.0) } else { card })
    };
    let Some((ctx, _)) = rasterizer(name) else {
        return;
    };
    for scale in [1.0, 2.0] {
        let plain = render_with_own_renderer(ctx, scene(false), (250.0, 130.0), scale, BACKDROP);
        let layered = render_with_own_renderer(ctx, scene(true), (250.0, 130.0), scale, BACKDROP);
        if let Some(report) = differences(&format!("{name}.{scale}x"), &plain, &layered) {
            panic!("at {scale}x, a merged shape inside a layer moved: {report}");
        }
    }
}

/// Widths of the cells under `frosts_side_by_side_keep_to_their_own_cells`:
/// odd, so their shrunk slots round, and two of two pixels, which shrink to
/// the same working texel.
const SIDE_BY_SIDE: [f32; 9] = [40.0, 13.0, 2.0, 2.0, 22.0, 9.0, 37.0, 55.0, 60.0];

/// A row of cells of their own colours with a white stripe across them, and a
/// row of frosts as wide as the cells over it.
fn cells_under_frosts() -> Container {
    let colours = [
        Color::rgb(0.85, 0.35, 0.30),
        Color::rgb(0.15, 0.45, 0.85),
        Color::rgb(0.30, 0.80, 0.40),
        Color::rgb(0.95, 0.85, 0.30),
    ];
    let cells = container().layout(Flex::row()).children(
        SIDE_BY_SIDE
            .iter()
            .enumerate()
            .map(|(i, &width)| swatch(width, 50.0, colours[i % colours.len()])),
    );
    let stripe = container()
        .layout(Flex::column())
        .child(box_of(240.0, 22.0))
        .child(swatch(240.0, 6.0, Color::WHITE));
    let frosts = container()
        .layout(Flex::row())
        .children(SIDE_BY_SIDE.iter().map(|&width| {
            box_of(width, 50.0)
                .backdrop_blur(BackdropBlur::new(6.0).sources(BackdropSources::SURFACE))
        }));
    container()
        .width(240.0)
        .height(50.0)
        .layout(ZStack::new())
        .children([cells.into_any(), stripe.into_any(), frosts.into_any()])
}

/// Frosts side by side, each over a cell of its own colour, are blurred in
/// one batch: each shrunk into a slot of its own in the working texture
/// beside the others' (#766). Each shows its own cell and the stripe through
/// it and nothing of its neighbours' — a read that ran past its slot would
/// tint its edge with the next cell's colour. The top row frosts the surface,
/// the bottom one a layer's texture, which batches the same way.
#[test]
fn frosts_side_by_side_keep_to_their_own_cells() {
    golden(
        "frosts_side_by_side_keep_to_their_own_cells",
        (240.0, 100.0),
        1.0,
        BACKDROP,
        container()
            .layout(Flex::column())
            .child(cells_under_frosts())
            .child(container().blur(0.0).child(cells_under_frosts())),
    );
}

/// A frost over a frost blurs what the first laid down, not the scene beneath
/// both: the two cannot share a batch, and the second waits for the first.
/// The third reaches two pixels over the second, too few to meet it once both
/// are shrunk, and still waits for it.
#[test]
fn a_frost_over_a_frost_blurs_it_again() {
    let frost = |x: f32, y: f32, width: f32| {
        box_of(width, 50.0)
            .backdrop_blur(BackdropBlur::new(8.0).sources(BackdropSources::SURFACE))
            .translate((x, y))
    };
    golden(
        "a_frost_over_a_frost_blurs_it_again",
        (240.0, 100.0),
        1.0,
        BACKDROP,
        container()
            .width(fill())
            .height(fill())
            .layout(ZStack::new())
            .child(stripes(240.0, 10, 10.0))
            .child(frost(30.0, 20.0, 100.0))
            .child(frost(90.0, 40.0, 100.0))
            .child(frost(188.0, 20.0, 50.0)),
    );
}

/// An outline is a ring outside its box, above what the box holds, following
/// its corners (#767). Four cards ask four things of it: a rounded one with
/// the ring 3 out and a row that runs out from under it, which the ring is
/// drawn over; a square one, whose ring stays square; a squircle whose ring is
/// drawn 6 inside its edge; and one whose ring sits on its edge, with no gap.
#[test]
fn an_outline_is_drawn_outside_its_box() {
    golden(
        "an_outline_is_drawn_outside_its_box",
        OUTLINES_SIZE,
        1.0,
        BACKDROP,
        outlines(),
    );
}

/// The same four at scale 2, where the ring's width and its offset are both
/// doubled, and a ring that missed the scale would sit a pixel off its corner
/// or come out half as wide.
#[test]
fn an_outline_is_drawn_outside_its_box_at_scale_2x() {
    golden(
        "an_outline_is_drawn_outside_its_box_at_scale_2x",
        OUTLINES_SIZE,
        2.0,
        BACKDROP,
        outlines(),
    );
}

const OUTLINES_SIZE: (f32, f32) = (420.0, 120.0);

/// One scene for both scales.
fn outlines() -> Container {
    let card = || box_of(70.0, 70.0).background(Color::rgb(0.25, 0.30, 0.45));
    container()
        .background(BACKDROP)
        .padding(25.0)
        .layout(Flex::row().spacing(30.0))
        .child(
            card()
                .corners(14.0)
                .outline(2.0, Color::WHITE, 3.0)
                .child(swatch(70.0, 20.0, Color::rgb(0.95, 0.45, 0.25)).translate((20.0, 25.0))),
        )
        .child(card().outline(3.0, Color::rgb(0.40, 0.75, 1.0), 4.0))
        .child(
            card()
                .corners(Corners::squircle(20.0))
                .outline(3.0, Color::WHITE, -6.0),
        )
        .child(card().corners(Corners::rounded(35.0)).outline(
            4.0,
            Color::rgb(0.95, 0.80, 0.30),
            0.0,
        ))
}

/// A child out of flow hangs against the outside of its parent's edge, its
/// own point on the parent's (#925): a panel under an island, centred on it
/// and wider than it; a menu under a button, their start edges together; a
/// tip above a field, their end edges together; a badge centred on a card's
/// top end corner. Nothing pushes anything aside, and nothing is translated.
#[test]
fn a_child_hangs_from_its_parents_edge() {
    let hung = |holder: (f32, f32), child: (f32, f32), meet: Alignment, colour: Color| {
        container()
            .layout(ZStack::new())
            .child(swatch(holder.0, holder.1, Color::rgb(0.36, 0.38, 0.46)).corners(6.0))
            .child(
                swatch(child.0, child.1, colour)
                    .corners(4.0)
                    .out_of_flow(true)
                    .align_self(meet),
            )
    };
    let column = |child: Container, top: f32| {
        container()
            .width(120.0)
            .height(fill())
            .padding([top, 0.0, 0.0, 0.0])
            .layout(Flex::column().cross_alignment(CrossAlignment::Center))
            .child(child)
    };
    golden(
        "a_child_hangs_from_its_parents_edge",
        (480.0, 140.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .layout(Flex::row())
            .child(column(
                hung(
                    (60.0, 24.0),
                    (100.0, 70.0),
                    Alignment::BOTTOM_CENTER.to(Alignment::TOP_CENTER),
                    Color::rgb(0.30, 0.55, 0.85),
                ),
                20.0,
            ))
            .child(column(
                hung(
                    (60.0, 24.0),
                    (90.0, 70.0),
                    Alignment::BOTTOM_START.to(Alignment::TOP_START),
                    Color::rgb(0.40, 0.70, 0.45),
                ),
                20.0,
            ))
            .child(column(
                hung(
                    (80.0, 24.0),
                    (50.0, 60.0),
                    Alignment::TOP_END.to(Alignment::BOTTOM_END),
                    Color::rgb(0.95, 0.65, 0.25),
                ),
                90.0,
            ))
            .child(column(
                hung(
                    (60.0, 60.0),
                    (16.0, 16.0),
                    Alignment::TOP_END.to(Alignment::CENTER),
                    Color::rgb(0.90, 0.30, 0.30),
                ),
                40.0,
            )),
    );
}

// ---------------------------------------------------------------------------
// A text's box trimmed to its capitals
// ---------------------------------------------------------------------------

/// A face whose capital is a box exactly as tall as the cap height its `OS/2`
/// table declares, with far more room above it than below — the opposite of
/// DejaVu Sans Mono, which declares no cap height and whose `H` is the only
/// way to know one. `tests/assets/make_caps_fixture.py` builds it.
const CAPS: &[u8] = include_bytes!("assets/GuidoCaps.ttf");
const CAPS_FAMILY: &str = "Guido Caps";

/// One line of capitals centred across a pill `height` tall, its box ending
/// on `edges`: the capitals and the baseline, or `TextEdge::Text` on both
/// sides for the line box.
fn capitals_in_a_pill(family: &'static str, height: f32, edges: (TextEdge, TextEdge)) -> Container {
    container()
        .height(height)
        .padding([0.0, 10.0])
        .layout(Flex::row().cross_alignment(CrossAlignment::Center))
        .child(
            label("HHHH", 20.0)
                .font_family(FontFamily::name(family))
                .nowrap()
                .text_box(edges.0, edges.1),
        )
}

/// The edges of a box trimmed to its capitals, and of one left as its line
/// box.
const TRIMMED: (TextEdge, TextEdge) = (TextEdge::Cap, TextEdge::Alphabetic);
const LINE_BOX: (TextEdge, TextEdge) = (TextEdge::Text, TextEdge::Text);

/// Where the ink in `pixels` starts and ends down the image, in device pixels,
/// read to a fraction: a row's coverage is its brightest pixel, white ink on
/// black, so a top edge that covers a third of its row starts two thirds of
/// the way down it.
fn ink_extent(pixels: &Pixels) -> Option<(f32, f32)> {
    let coverage = |y: u32| {
        (0..pixels.width)
            .map(|x| red_at(pixels, x, y))
            .max()
            .map_or(0.0, |r| f32::from(r) / 255.0)
    };
    let inked: Vec<u32> = (0..pixels.height).filter(|&y| coverage(y) > 0.02).collect();
    let (first, last) = (*inked.first()?, *inked.last()?);
    Some((
        first as f32 + 1.0 - coverage(first),
        last as f32 + coverage(last),
    ))
}

/// A line of capitals trimmed to its cap height and its baseline, centred in a
/// taller box, is centred on its ink — within half a device pixel, at three
/// scales and in two faces whose ascent and descent are far apart (#773).
///
/// Half a pixel is as close as it gets, not a slack: hinted capitals are a
/// whole number of rows tall, and an odd number of them in an even box has no
/// middle row.
///
/// The cap height of the one comes from its `OS/2` table and of the other from
/// the ink of its `H`, so both answers are watched. The same pill left
/// untrimmed is the control: in the face with the tall ascent it sits more
/// than a device pixel low, which is the defect, and which says the
/// measurement can see it.
#[test]
fn capitals_trimmed_to_their_box_are_centred_on_their_ink() {
    const NAME: &str = "capitals_trimmed_to_their_box_are_centred_on_their_ink";
    let Some((ctx, _)) = rasterizer(NAME) else {
        return;
    };
    guido::load_font(CAPS.to_vec());
    const HEIGHT: f32 = 40.0;
    for family in [FONT_FAMILY, CAPS_FAMILY] {
        for scale in [1.0, 1.5, 2.0] {
            let centre_of = |edges| {
                let pixels = render_with_own_renderer(
                    ctx,
                    capitals_in_a_pill(family, HEIGHT, edges),
                    (120.0, HEIGHT),
                    scale,
                    Color::BLACK,
                );
                let (top, bottom) = ink_extent(&pixels).expect("the capitals draw some ink");
                (top + bottom) / 2.0
            };
            let middle = HEIGHT * scale / 2.0;
            let trimmed = centre_of(TRIMMED);
            assert!(
                (trimmed - middle).abs() <= 0.5,
                "{family} at {scale}x: trimmed capitals are centred at {trimmed} \
                 device px, and the box's middle is {middle}"
            );
            if family == CAPS_FAMILY {
                let untrimmed = centre_of(LINE_BOX);
                assert!(
                    untrimmed - middle > 1.0,
                    "{family} at {scale}x: by its line box the capitals sit low, \
                     at {untrimmed} against {middle}, or this test sees nothing"
                );
            }
        }
    }
}

/// Pills with a square beside their label, as a button with an icon is drawn:
/// in each face, the label as its line box centres it, and below it the label
/// trimmed to its capitals and its baseline, which lines up with the square.
#[test]
fn capitals_trimmed_to_their_box_line_up_with_an_icon_at_scale_2x() {
    let pill = |family: &'static str, edges: (TextEdge, TextEdge)| {
        container()
            .height(30.0)
            .corners(15.0)
            .padding([0.0, 14.0])
            .background(Color::rgb(0.22, 0.26, 0.38))
            .layout(
                Flex::row()
                    .spacing(8.0)
                    .cross_alignment(CrossAlignment::Center),
            )
            .child(swatch(14.0, 14.0, Color::rgb(0.95, 0.65, 0.25)))
            .child(
                label("HxH p", 16.0)
                    .font_family(FontFamily::name(family))
                    .nowrap()
                    .text_box(edges.0, edges.1),
            )
    };
    let column = |family: &'static str| {
        container()
            .layout(Flex::column().spacing(12.0))
            .child(pill(family, LINE_BOX))
            .child(pill(family, TRIMMED))
    };
    guido::load_font(CAPS.to_vec());
    golden(
        "capitals_trimmed_to_their_box_line_up_with_an_icon_at_scale_2x",
        (300.0, 96.0),
        2.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(12.0)
            .layout(Flex::row().spacing(24.0))
            .child(column(FONT_FAMILY))
            .child(column(CAPS_FAMILY)),
    );
}

/// An island at three widths of the shrink from one view to the next, each
/// holding the same content at its natural size (#782), centred: the rounded
/// clip uncovers and covers it, and the label stays on its one line. Last, the
/// narrowest island again with content that is not natural, which is squeezed
/// to the island instead — the difference is what `natural()` is for.
#[test]
fn a_natural_child_is_cut_by_its_rounded_parent() {
    let island = |width: f32, length: Length| {
        container()
            .width(width)
            .height(48.0)
            .corners(24.0)
            .overflow(Overflow::Hidden)
            .background(Color::rgb(0.36, 0.38, 0.46))
            .layout(ZStack::new().align(Alignment::CENTER))
            .child(
                container()
                    .width(length)
                    .height(36.0)
                    .padding([0.0, 12.0])
                    .corners(8.0)
                    .background(Color::rgb(0.22, 0.30, 0.52))
                    .layout(
                        Flex::row()
                            .spacing(8.0)
                            .cross_alignment(CrossAlignment::Center),
                    )
                    .child(swatch(16.0, 16.0, Color::rgb(0.95, 0.65, 0.25)))
                    .child(label("Now playing", 16.0)),
            )
    };
    golden(
        "a_natural_child_is_cut_by_its_rounded_parent",
        (564.0, 72.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(12.0)
            .layout(Flex::row().spacing(16.0))
            .child(island(200.0, natural()))
            .child(island(130.0, natural()))
            .child(island(80.0, natural()))
            .child(island(80.0, Length::default())),
    );
}

/// A frame of eight bars, each the same colour whatever it is written in: the
/// samples differ with `colour`, and what is drawn must not (#1008).
///
/// Its rows are longer than what they hold, as a decoder's are, and the bytes
/// past the end are a colour of their own that must not show.
#[cfg(all(feature = "video", feature = "testing"))]
fn bars(colour: guido::testing::VideoColour) -> guido::testing::VideoFrame {
    use guido::testing::{VideoFrame, VideoMatrix};
    const BARS: [[f32; 3]; 8] = [
        [1.0, 1.0, 1.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 1.0],
        [0.0, 1.0, 0.0],
        [1.0, 0.0, 1.0],
        [1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.2, 0.2, 0.2],
    ];
    let (kr, kb) = match colour.matrix {
        VideoMatrix::Bt601 => (0.299, 0.114),
        VideoMatrix::Bt709 => (0.2126, 0.0722),
        VideoMatrix::Bt2020 => (0.2627, 0.0593),
    };
    let samples = BARS.map(|[r, g, b]| {
        let y = kr * r + (1.0 - kr - kb) * g + kb * b;
        let (u, v) = ((b - y) / (2.0 - 2.0 * kb), (r - y) / (2.0 - 2.0 * kr));
        let (black, luma, chroma) = if colour.full_range {
            (0.0, 255.0, 255.0)
        } else {
            (16.0, 219.0, 224.0)
        };
        [black + luma * y, 128.0 + chroma * u, 128.0 + chroma * v]
            .map(|sample: f32| sample.round().clamp(0.0, 255.0) as u8)
    });
    let (width, height, stride) = (64, 24, 80);
    let row = |each: &dyn Fn(usize) -> Vec<u8>| {
        let mut row: Vec<u8> = (0..8).flat_map(each).collect();
        row.resize(stride as usize, 255);
        row
    };
    VideoFrame::nv12(
        (width, height),
        colour,
        Default::default(),
        (
            row(&|bar| vec![samples[bar][0]; 8]).repeat(height as usize),
            stride,
        ),
        (
            row(&|bar| samples[bar][1..].repeat(4)).repeat(height as usize / 2),
            stride,
        ),
    )
}

/// The same eight bars, in each way of saying a colour a file may use.
#[test]
#[cfg(all(feature = "video", feature = "testing"))]
fn a_video_is_drawn_in_its_own_colours() {
    use guido::testing::{VideoColour, VideoMatrix, video_frames};
    let rows = [VideoMatrix::Bt601, VideoMatrix::Bt709]
        .into_iter()
        .flat_map(|matrix| [false, true].map(|full_range| VideoColour { matrix, full_range }))
        .map(|colour| {
            box_of(128.0, 24.0)
                .child(video_frames(Some(bars(colour))).content_fit(ContentFit::Fill))
        });
    golden(
        "a_video_is_drawn_in_its_own_colours",
        (148.0, 146.0),
        1.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(10.0)
            .layout(Flex::column().spacing(10.0))
            .children(rows),
    );
}

/// A video is cut, turned, faded and fitted as an image is: covering a rounded
/// card, contained in a turned one, and faded under a label as one picture.
#[test]
#[cfg(all(feature = "video", feature = "testing"))]
fn a_video_is_cut_and_faded_as_an_image_is() {
    use guido::testing::{VideoColour, VideoMatrix, video_frames};
    let clip = || {
        video_frames(Some(bars(VideoColour {
            matrix: VideoMatrix::Bt709,
            full_range: false,
        })))
    };
    let card = || {
        box_of(60.0, 60.0)
            .background(Color::rgb(0.25, 0.25, 0.3))
            .corners(16.0)
            .overflow(Overflow::Hidden)
    };
    golden(
        "a_video_is_cut_and_faded_as_an_image_is",
        (240.0, 90.0),
        2.0,
        BACKDROP,
        container()
            .background(BACKDROP)
            .padding(15.0)
            .layout(Flex::row().spacing(15.0))
            .child(card().child(clip().content_fit(ContentFit::Cover)))
            .child(card().rotate(20.0).child(clip()))
            .child(
                card()
                    .opacity(0.5)
                    .layout(ZStack::new())
                    .child(clip().content_fit(ContentFit::Cover))
                    .child(swatch(30.0, 30.0, Color::WHITE)),
            ),
    );
}
