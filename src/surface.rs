//! Multi-surface support for Guido applications.
//!
//! This module provides types for creating and managing multiple Wayland layer shell
//! surfaces within a single Guido application. Each surface has its own widget tree
//! but all surfaces share the same reactive signals and app state.
//!
//! # Static Surface Definition (at startup)
//!
//! ```no_run
//! # use guido::prelude::*;
//! # let status_bar_widget = || text("bar");
//! App::new().run(|app| {
//!     app.add_surface(
//!         SurfaceConfig::new()
//!             .height(32)
//!             .anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT)
//!             .layer(Layer::Top)
//!             .namespace("status-bar"),
//!         move || status_bar_widget()
//!     );
//! });
//! ```
//!
//! # Dynamic Surface Creation (at runtime)
//!
//! ```no_run
//! # use guido::prelude::*;
//! # let popup_widget = || text("popup");
//! // In an event handler or anywhere in widget code:
//! let handle = spawn_surface(
//!     SurfaceConfig::new()
//!         .width(300)
//!         .height(200)
//!         .layer(Layer::Overlay),
//!     move || popup_widget()
//! );
//!
//! // Later, to close the surface:
//! handle.close();
//! ```

use std::sync::atomic::{AtomicU64, Ordering};

use crate::app_state::with_app_state;
use crate::layout::Size;
use crate::outputs::OutputId;
use crate::platform::{Anchor, KeyboardInteractivity, Layer};
use crate::reactive::GlobalSignal;
use crate::reactive::Trigger;
use crate::widgets::{Color, Rect, Widget};

/// Unique identifier for each surface in the application.
///
/// Ids come from one counter that only goes up, so a larger id was handed out
/// later. [`raw`](SurfaceId::raw) is how to ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SurfaceId(u64);

impl SurfaceId {
    /// Create a new unique surface ID.
    pub fn next() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        SurfaceId(COUNTER.fetch_add(1, Ordering::Relaxed))
    }

    /// The counter value behind the id.
    ///
    /// Useful for logging, and load-bearing in one place: `descendants_bottom_up`
    /// sorts popups by it, a larger value meaning a later surface.
    pub fn raw(&self) -> u64 {
        self.0
    }
}

/// Configuration for a layer shell surface.
///
/// Use the builder pattern to configure surface properties:
///
/// ```no_run
/// # use guido::prelude::*;
/// SurfaceConfig::new()
///     .width(300)
///     .height(200)
///     .anchor(Anchor::TOP | Anchor::RIGHT)
///     .layer(Layer::Overlay)
///     .keyboard_interactivity(KeyboardInteractivity::Exclusive)
///     .namespace("my-popup")
///     .background_color(Color::rgb(0.2, 0.2, 0.3));
/// ```
#[derive(Clone)]
pub struct SurfaceConfig {
    /// Width of the surface (fixed pixels or content-following).
    pub width: SurfaceExtent,
    /// Height of the surface (fixed pixels or content-following).
    pub height: SurfaceExtent,
    /// Anchor edges for the surface position.
    pub anchor: Anchor,
    /// Layer shell layer (background, bottom, top, overlay).
    pub layer: Layer,
    /// Keyboard interactivity mode.
    pub keyboard_interactivity: KeyboardInteractivity,
    /// Namespace identifier for the surface.
    pub namespace: String,
    /// Background color for the surface.
    pub background_color: Color,
    /// Screen-space reservation policy (see [`ExclusiveZone`]).
    pub exclusive_zone: ExclusiveZone,
    /// The edge the reservation applies to, where the anchor alone does not
    /// say (see [`SurfaceConfig::exclusive_edge`]).
    pub exclusive_edge: Option<Edge>,
    /// Margins from the anchored screen edges.
    pub margin: Margin,
    /// Output (monitor) to show the surface on. None lets the compositor choose.
    pub output: Option<OutputId>,
    /// Input region in logical surface coordinates. `None` means the whole
    /// surface accepts input; `Some(rects)` limits input to those rectangles
    /// (an empty list makes the surface fully click-through).
    pub input_region: Option<Vec<Rect>>,
    /// How much of the surface its buffer covers (see [`BufferExtent`]).
    pub buffer: BufferExtent,
    /// How many of the compositor's pixels one of this surface's is (see
    /// [`SurfaceConfig::zoom`]).
    pub zoom: f32,
}

/// Margins from the anchored screen edges, in logical pixels.
///
/// The shorthands a [`Padding`](crate::widgets::Padding) takes, in the same
/// order — one value for every edge, `[vertical, horizontal]`, or the full
/// `[top, right, bottom, left]` — but **whole pixels only**: `i32`, `u32` and
/// arrays of them. `margin(8.0)` does not compile where `padding(8.0)` does,
/// because `zwlr_layer_surface_v1::set_margin` is defined in integers and a
/// fractional margin has nothing to round to that the compositor would honour.
///
/// ```no_run
/// # use guido::prelude::*;
/// SurfaceConfig::new().margin(8);                   // all four edges
/// SurfaceConfig::new().margin([0, 12]);             // none top/bottom, 12 aside
/// SurfaceConfig::new().margin([8, 12, 0, 12]);      // top, right, bottom, left
/// ```
///
/// Negative values are allowed: layer-shell reads them as pushing the surface
/// past its anchored edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Margin {
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub left: i32,
}

impl Margin {
    /// The same margin on every edge.
    pub fn all(value: i32) -> Self {
        Self {
            top: value,
            right: value,
            bottom: value,
            left: value,
        }
    }

    /// The same margin, every edge multiplied by `zoom`.
    fn at_zoom(self, zoom: f32) -> Self {
        Self {
            top: zoomed_offset(self.top, zoom),
            right: zoomed_offset(self.right, zoom),
            bottom: zoomed_offset(self.bottom, zoom),
            left: zoomed_offset(self.left, zoom),
        }
    }

    pub(crate) fn is_zero(self) -> bool {
        self == Self::default()
    }
}

impl From<i32> for Margin {
    fn from(v: i32) -> Self {
        Margin::all(v)
    }
}

impl From<u32> for Margin {
    fn from(v: u32) -> Self {
        Margin::all(v as i32)
    }
}

/// `[vertical, horizontal]` — CSS-style 2-value shorthand.
impl From<[i32; 2]> for Margin {
    fn from(v: [i32; 2]) -> Self {
        Margin {
            top: v[0],
            right: v[1],
            bottom: v[0],
            left: v[1],
        }
    }
}

/// `[top, right, bottom, left]` — CSS-style 4-value shorthand.
impl From<[i32; 4]> for Margin {
    fn from(v: [i32; 4]) -> Self {
        Margin {
            top: v[0],
            right: v[1],
            bottom: v[2],
            left: v[3],
        }
    }
}

/// `[vertical, horizontal]`, unsigned. A bare `[0, 12]` infers as `[i32; 2]`
/// and needs neither of these, which is why the pair was missing while the doc
/// said "arrays of them" — it takes a `[u32; 2]` named somewhere else to notice.
impl From<[u32; 2]> for Margin {
    fn from(v: [u32; 2]) -> Self {
        Margin::from([v[0] as i32, v[1] as i32])
    }
}

/// `[top, right, bottom, left]`, unsigned.
impl From<[u32; 4]> for Margin {
    fn from(v: [u32; 4]) -> Self {
        Margin::from([v[0] as i32, v[1] as i32, v[2] as i32, v[3] as i32])
    }
}

/// Per-axis sizing for layer surfaces.
///
/// `Fixed` is a size in logical pixels (plain integers convert into it).
/// `Content` follows the content's natural size on that axis — the
/// [`content()`] constructor reads like [`fill()`](crate::layout::fill)
/// and friends:
///
/// ```no_run
/// # use guido::prelude::*;
/// SurfaceConfig::new()
///     .width(360)             // fixed
///     .height(content());     // follows the toast stack
/// ```
///
/// Content semantics, designed to stay footgun-free:
/// - Resizing is asynchronous (one compositor round trip per change) and
///   happens on CONTENT changes, not per animation frame: the natural
///   size is measured against animation **targets**, so an animated
///   growth resizes once up front and the animation plays inside the
///   final-size surface. A shrink waits instead, until no layout animation
///   in the surface is still in flight — a close, or a keyed row's
///   collapsing exit — and then resizes once, so nothing still on its way
///   down is cut off.
/// - It measures layout, not paint: what `translate` moves or what overflows
///   its parent on purpose is not part of the natural size.
/// - A `Content` axis is measured with no maximum, then held under the
///   output's size: a root that fills the surface measures at its content,
///   as `fill()` does on a scroller's axis, and an axis that comes out past
///   the cap is measured again at it.
/// - On an axis anchored to both screen edges the compositor owns the
///   size; `Content` there is ignored with a warning at creation.
/// - An exclusive zone of [`ExclusiveZone::Auto`] follows content
///   resizes; every other policy never moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceExtent {
    /// Fixed size in logical pixels.
    Fixed(u32),
    /// Follow the content's natural size on this axis.
    Content,
}

/// Which axes the compositor owns, from the anchor: an axis pinned to both of
/// its screen edges is stretched to fit and the surface's request for it is
/// ignored.
///
/// Returns `(width, height)`.
pub(crate) fn compositor_owned_axes(anchor: Anchor) -> (bool, bool) {
    (
        anchor.contains(Anchor::LEFT) && anchor.contains(Anchor::RIGHT),
        anchor.contains(Anchor::TOP) && anchor.contains(Anchor::BOTTOM),
    )
}

/// Warn about a `content()` axis the compositor owns, which can never take
/// effect. For the creation path, where the *other* axis is usually just the
/// default nobody chose — a bar declares its height and leaves the width alone —
/// so a warning about a `Fixed` one there would be noise.
pub(crate) fn warn_content_on_stretched_axis(id: SurfaceId, config: &SurfaceConfig) {
    let (stretch_w, stretch_h) = compositor_owned_axes(config.anchor);
    if (stretch_w && config.width.is_content()) || (stretch_h && config.height.is_content()) {
        log::warn!(
            "Surface {id:?}: content() sizing on an axis anchored to both screen \
             edges is compositor-owned and will be ignored"
        );
    }
}

/// The same for a size asked for at runtime, where every value is one the caller
/// chose — so a `Fixed` one being discarded is worth saying too. Silently
/// dropping a number somebody passed is the failure mode this exists for.
pub(crate) fn warn_size_request_on_stretched_axis(id: SurfaceId, config: &SurfaceConfig) {
    let (stretch_w, stretch_h) = compositor_owned_axes(config.anchor);
    for (stretched, extent, axis) in [
        (stretch_w, config.width, "width"),
        (stretch_h, config.height, "height"),
    ] {
        if !stretched {
            continue;
        }
        match extent {
            SurfaceExtent::Content => log::warn!(
                "Surface {id:?}: content() {axis} on an axis anchored to both \
                 screen edges is compositor-owned and will be ignored"
            ),
            SurfaceExtent::Fixed(v) => log::warn!(
                "Surface {id:?}: {axis} of {v} on an axis anchored to both screen \
                 edges is compositor-owned and will be ignored"
            ),
        }
    }
}

/// The size an axis is currently asking for: its own, if it has one, and the
/// size the compositor has confirmed while a content axis waits to be measured.
///
/// Before the first configure there is no confirmed size, and the placeholder is
/// what creation asks for too — the content-measure pass runs on the first
/// frames of a surface either way, so 1px is a value it is leaving, not one it
/// can be stuck at.
pub(crate) fn requested_extent(extent: SurfaceExtent, live: Option<u32>) -> u32 {
    match extent {
        SurfaceExtent::Fixed(v) => v,
        SurfaceExtent::Content => live.unwrap_or_else(|| extent.initial()),
    }
}

/// What a resize asks the compositor for, and whether the surface has to be
/// re-measured before that answer is right.
///
/// A content axis has no size of its own yet — `SurfaceExtent::initial()` is
/// 1px — so asking for it directly collapses the surface, and nothing brings it
/// back: the content-measure pass runs only for a surface that had layout
/// activity, and a bare `set_size` produces none. So a content axis holds the
/// confirmed size and asks for a layout, which is what brings the measure round.
pub(crate) fn resize_request(config: &SurfaceConfig, live: Option<(u32, u32)>) -> (u32, u32, bool) {
    let (width, height) = honour_owned_axes(
        config.anchor,
        requested_extent(config.width, live.map(|(w, _)| w)),
        requested_extent(config.height, live.map(|(_, h)| h)),
    );
    (width, height, needs_content_measure(config))
}

/// The axes the content-measure pass holds still while it measures the others:
/// `None` for a content axis, which is what it measures.
///
/// A fixed axis is held at the value it was given, not at `confirmed`: a
/// `set_size` earlier in the same pass has just asked for that value and the
/// compositor has not confirmed it yet, so holding the confirmed size would ask
/// for the old one last. An axis the compositor owns has no value of ours, and
/// is held at what the compositor says.
pub(crate) fn measure_pins(
    config: &SurfaceConfig,
    confirmed: (u32, u32),
) -> (Option<u32>, Option<u32>) {
    let (owned_w, owned_h) = compositor_owned_axes(config.anchor);
    let pin = |extent: SurfaceExtent, owned: bool, confirmed: u32| match extent {
        SurfaceExtent::Content => None,
        SurfaceExtent::Fixed(_) if owned => Some(confirmed),
        SurfaceExtent::Fixed(v) => Some(v),
    };
    (
        pin(config.width, owned_w, confirmed.0),
        pin(config.height, owned_h, confirmed.1),
    )
}

/// What a surface declares the moment it is created.
///
/// One function because there are two callers and they must not disagree — the
/// layer surface being built for a compositor, and a surface being driven
/// without one.
pub(crate) struct InitialDeclaration {
    /// The size to ask for, with the axes the compositor owns zeroed. Through
    /// the same rule a runtime resize uses, so creation and re-anchoring cannot
    /// differ about which axes those are.
    pub asked: (u32, u32),
    /// The size the surface believes it has before any configure has arrived,
    /// which is what a reservation resolves against. Through `requested_extent`
    /// rather than `SurfaceExtent::initial()`, which agrees today only because
    /// the former falls back to it.
    pub believed: (u32, u32),
    /// The screen space to reserve, resolved against `believed`.
    pub reservation: Reservation,
    /// The margins from the anchored edges.
    pub margin: Margin,
    /// The input region to apply, or `None` where the surface declared none
    /// and takes input everywhere. Here rather than read from the config at
    /// each platform, so "applied at birth only when one was declared" is one
    /// rule rather than two copies of it.
    pub input_region: Option<Vec<Rect>>,
}

/// Takes the config as the application wrote it, zoom and all, where everything
/// else here that reads one takes it [in the compositor's
/// pixels](SurfaceConfig::in_compositor_pixels).
pub(crate) fn initial_declaration(config: &SurfaceConfig) -> InitialDeclaration {
    let config = &config.in_compositor_pixels();
    let (ask_w, ask_h, _) = resize_request(config, None);
    let believed = (
        requested_extent(config.width, None),
        requested_extent(config.height, None),
    );
    InitialDeclaration {
        asked: (ask_w, ask_h),
        believed,
        reservation: reservation(config, believed.0, believed.1),
        margin: config.margin,
        input_region: config.input_region.clone(),
    }
}

/// Whether this surface has a `content()` axis worth measuring.
///
/// A content axis the compositor owns is not one: the measure runs, and
/// [`honour_owned_axes`] throws the answer away. A bar declared
/// `width(content()).anchor(TOP | LEFT | RIGHT)` measured its content and
/// discarded it on every resize, every re-anchoring, and — until this was the
/// gate on the frame loop's measure pass too — on **every frame with any layout
/// activity at all**, since the width it measured could never equal the screen
/// width it had been given.
pub(crate) fn needs_content_measure(config: &SurfaceConfig) -> bool {
    let (owns_w, owns_h) = compositor_owned_axes(config.anchor);
    (config.width.is_content() && !owns_w) || (config.height.is_content() && !owns_h)
}

/// The size a content-sized surface asks for, from what its content measured:
/// a layer surface or a popup, on its content axes.
///
/// The measure reads where animations are going, so a growth is asked for at
/// once and plays inside the size it ends at. A shrink waits: while the measure
/// read something still in flight, each content axis keeps the size it last
/// asked for if that is larger, and the smaller size is asked for on the first
/// frame the content has settled. Asked for any earlier, it cuts off a close, or
/// a row's collapsing exit, in the close's first frame (#893). An axis the
/// measure was pinned on is the pin, whatever is in flight.
pub(crate) fn held_while_in_flight(
    measured: (u32, u32),
    asked: (u32, u32),
    pins: (Option<u32>, Option<u32>),
    in_flight: bool,
) -> (u32, u32) {
    let hold = |measured: u32, asked: u32, pin: Option<u32>| {
        if in_flight && pin.is_none() {
            measured.max(asked)
        } else {
            measured
        }
    };
    (
        hold(measured.0, asked.0, pins.0),
        hold(measured.1, asked.1, pins.1),
    )
}

/// Zero the axes the compositor owns, whatever size was going to be asked for.
///
/// Zero on such an axis is how layer-shell says "you decide", and it is not
/// optional: `zwlr_layer_surface_v1::set_size` makes omitting a dimension
/// *without* opposite-edge anchoring a protocol error, and sending a number
/// *with* it hands back an axis that is not ours. The anchor decides, so every
/// path that sends a size comes through here — creation, a runtime resize, a
/// re-anchoring, and the content-measure pass.
pub(crate) fn honour_owned_axes(anchor: Anchor, width: u32, height: u32) -> (u32, u32) {
    let (stretch_w, stretch_h) = compositor_owned_axes(anchor);
    (
        if stretch_w { 0 } else { width },
        if stretch_h { 0 } else { height },
    )
}

/// The buffer a logical size is drawn into at `scale`, in physical pixels.
///
/// **Rounded halfway away from zero**, which fractional-scale-v1 requires of
/// the buffer a viewport declares a destination for, and which swaybg — a layer
/// shell client, so the same shell guido uses — spells `(size * numerator +
/// 60) / 120` and calls round half up in a comment beside it. `f64::round` is
/// that rule for a positive product, and the multiply is in `f64` so a scale
/// that is not a binary fraction cannot land the product on the wrong side of a
/// half at 4K.
///
/// Nothing else: a scale is floored to 1 by [`adopted_scale`] before a surface
/// ever holds one, so that every reader of it gets the same number rather than
/// the buffer path alone.
pub(crate) fn buffer_size((width, height): (u32, u32), scale: f32) -> (u32, u32) {
    let scale = f64::from(scale);
    (
        (f64::from(width) * scale).round() as u32,
        (f64::from(height) * scale).round() as u32,
    )
}

/// The scale a surface takes from a compositor that has just named one, and
/// whether that moved it from `held`, the scale it had.
///
/// **The floor is here** rather than at the buffer arithmetic, so the
/// invariant is "a surface's scale is never below 1" rather than "the one path
/// that happens to floor it" — the renderer and the damage rectangles read the
/// same number. A scale below 1 asks for a buffer smaller than the surface,
/// which is a decision nobody has taken here; zero asks for no buffer at all.
///
/// A compositor naming the scale the surface already holds — the 1 it
/// started at included — moves nothing.
///
/// A free function, and not a method on the surface state, because that state
/// holds a `wl_surface` and a shell role and so cannot be built by a test —
/// which is the whole of what is worth checking here.
pub(crate) fn adopted_scale(held: f32, named: f32) -> (f32, bool) {
    let named = named.max(1.0);
    (named, held != named)
}

/// Where one surface stands with the compositor's `wl_surface.frame`
/// callbacks, and what the loop decides from that: whether a frame now would
/// only queue behind one not yet shown, and whether the surface still repaints
/// in full regardless.
///
/// One definition for both platforms. The Wayland surface and the recorder
/// that stands in for it each hold one and tell it the same two things — a
/// frame committed, a callback come back — so the decision the loop takes from
/// it cannot drift between the compositor and the test.
///
/// A surface stops being forced at its own first present, not at the
/// compositor's first callback or its first word on the scale. Neither of
/// those is promised: a surface whose output is off hears no callback, and
/// sctk reports a scale only when it differs from the 1 it assumed, so a
/// compositor without fractional scaling at scale 1 never names one. Waiting
/// on either repainted such a surface in full at frame rate for good. Nothing
/// is lost by not waiting: once a frame is out there is a callback to pace
/// against, and a scale that arrives later is a scale change, which opens the
/// gate and repaints in full by itself.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FramePacing {
    /// A callback rode the last commit and has not come back.
    callback_pending: bool,
    /// A frame has gone out at least once.
    presented: bool,
}

impl FramePacing {
    /// A frame went out with a callback armed on its commit.
    pub(crate) fn committed(&mut self) {
        self.callback_pending = true;
        self.presented = true;
    }

    /// The callback came back: the compositor has shown the last frame.
    pub(crate) fn callback_done(&mut self) {
        self.callback_pending = false;
    }

    /// Whether a frame now would only queue behind one the compositor has not
    /// shown — so this surface's queued work waits for the callback.
    pub(crate) fn callback_pending(self) -> bool {
        self.callback_pending
    }

    /// Whether this surface bypasses the pacing gate and repaints in full:
    /// it has nothing on screen to pace against yet.
    pub(crate) fn forced(self) -> bool {
        !self.presented
    }
}

impl SurfaceExtent {
    /// The same extent, a fixed one multiplied by `zoom`.
    fn at_zoom(self, zoom: f32) -> Self {
        match self {
            SurfaceExtent::Fixed(v) => SurfaceExtent::Fixed(zoomed(v, zoom)),
            SurfaceExtent::Content => SurfaceExtent::Content,
        }
    }

    /// The initial protocol size (`Content` starts at 1px until the first
    /// measure lands).
    pub(crate) fn initial(self) -> u32 {
        match self {
            SurfaceExtent::Fixed(v) => v,
            SurfaceExtent::Content => 1,
        }
    }

    pub(crate) fn is_content(self) -> bool {
        matches!(self, SurfaceExtent::Content)
    }

    /// The pin a measure holds this axis at, or `None` to measure it.
    pub(crate) fn fixed(self) -> Option<u32> {
        match self {
            SurfaceExtent::Fixed(v) => Some(v),
            SurfaceExtent::Content => None,
        }
    }
}

impl From<u32> for SurfaceExtent {
    fn from(v: u32) -> Self {
        SurfaceExtent::Fixed(v)
    }
}

impl From<i32> for SurfaceExtent {
    fn from(v: i32) -> Self {
        SurfaceExtent::Fixed(v.max(0) as u32)
    }
}

/// A [`SurfaceExtent`] that follows the content's natural size.
pub fn content() -> SurfaceExtent {
    SurfaceExtent::Content
}

/// How much of a surface its buffer covers: what is drawn and held in memory,
/// as against the space the surface takes.
///
/// The two are the same for nearly every surface. They part for one the
/// compositor stretches over the screen so that it never has to ask for a
/// size — a bar that opens a panel above itself, and catches a click anywhere
/// to close it — and that draws in only a strip of it. Its buffer, the
/// swapchain behind it and every offscreen target are the screen's size with
/// [`BufferExtent::Surface`], and the size of the strip with
/// [`BufferExtent::Content`]:
///
/// ```no_run
/// # use guido::prelude::*;
/// SurfaceConfig::new()
///     .anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT)
///     .exclusive_zone(52)
///     .exclusive_edge(Edge::Bottom)
///     .background_color(Color::TRANSPARENT)
///     .buffer(BufferExtent::Content);
/// ```
///
/// Layout does not change: the root is laid out at the surface's size, the
/// input region and the blur region are the surface's, in its coordinates,
/// and popups open from it. What changes is where the pixels go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BufferExtent {
    /// The buffer is the whole surface.
    #[default]
    Surface,
    /// The buffer covers what the surface draws: the box round everything
    /// painted, with its shadows and blur, and where a running animation is
    /// taking it. It grows as soon as the content is going to need more, and
    /// shrinks once the content has settled, as a [`content()`] size does.
    ///
    /// The background colour is drawn inside that box only, so this is for a
    /// surface with a transparent one. A compositor without
    /// `wl_subcompositor`, `wp_viewporter` or `wl_shm` gets the whole surface
    /// instead, which draws the same and costs the memory this saves.
    Content,
}

/// Screen-space reservation for layer surfaces, mapping the layer-shell
/// exclusive-zone semantics to intent. Reserving is **opt-in**: the
/// default is [`ExclusiveZone::None`] — a bar declares its reservation
/// explicitly:
///
/// ```no_run
/// # use guido::prelude::*;
/// SurfaceConfig::new().exclusive_zone(ExclusiveZone::Auto);   // a bar reserving itself
/// SurfaceConfig::new().exclusive_zone(34);                    // fixed reservation
/// SurfaceConfig::new().exclusive_zone(ExclusiveZone::None);   // reserve nothing (toasts, OSD)
/// SurfaceConfig::new().exclusive_zone(ExclusiveZone::Ignore); // overlap panels too
/// ```
///
/// Whatever the policy, the compositor adds the margin on the anchored edge on
/// top of the zone: wlroots and smithay both reserve `zone + margin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusiveZone {
    /// Reserve the surface's own extent on the anchored axis, plus the
    /// margin facing away from the anchor (gtk-layer-shell's "auto exclusive
    /// zone"): the height of a top/bottom bar, the width of a left/right dock —
    /// the axis follows from the anchor, it is never a choice. Content-sized
    /// surfaces keep the reservation in sync when they resize. Per the
    /// layer-shell spec a zone is only meaningful anchored to one edge
    /// (plus optionally both perpendicular ones); on other anchors this
    /// resolves to no reservation, unless the zone names its edge with
    /// [`SurfaceConfig::exclusive_edge`], whose axis it then follows.
    Auto,
    /// Reserve this many logical pixels.
    Fixed(u32),
    /// Reserve nothing; the surface is moved by other surfaces' zones.
    None,
    /// Reserve nothing and ignore other surfaces' zones (the surface may
    /// overlap panels; protocol value -1).
    Ignore,
}

impl ExclusiveZone {
    /// Protocol value. [`Auto`](ExclusiveZone::Auto) resolves against the
    /// surface extent on the anchored axis plus the margin facing away from the
    /// anchor.
    pub(crate) fn resolve(self, anchor: Anchor, margin: Margin, width: u32, height: u32) -> i32 {
        match self {
            ExclusiveZone::Auto => match Self::follow_axis(anchor) {
                Some(FollowAxis::Height) => {
                    let inner_margin = if anchor.contains(Anchor::TOP) {
                        margin.bottom
                    } else {
                        margin.top
                    };
                    height as i32 + inner_margin
                }
                Some(FollowAxis::Width) => {
                    let inner_margin = if anchor.contains(Anchor::LEFT) {
                        margin.right
                    } else {
                        margin.left
                    };
                    width as i32 + inner_margin
                }
                None => {
                    log::warn!(
                        "ExclusiveZone::Auto on a corner/full anchor has no \
                         meaningful axis (layer-shell spec); reserving nothing"
                    );
                    0
                }
            },
            ExclusiveZone::Fixed(z) => z as i32,
            ExclusiveZone::None => 0,
            ExclusiveZone::Ignore => -1,
        }
    }

    /// The axis an `Auto` reservation tracks, from the anchor — the
    /// layer-shell rule: a zone is meaningful anchored to one edge, or
    /// one edge plus both perpendicular ones.
    pub(crate) fn follow_axis(anchor: Anchor) -> Option<FollowAxis> {
        let vertical_edge = anchor.contains(Anchor::TOP) != anchor.contains(Anchor::BOTTOM);
        let horizontal_edge = anchor.contains(Anchor::LEFT) != anchor.contains(Anchor::RIGHT);
        match (vertical_edge, horizontal_edge) {
            (true, false) => Some(FollowAxis::Height),
            (false, true) => Some(FollowAxis::Width),
            // Corner (one edge of each axis) or no meaningful anchor
            _ => None,
        }
    }
}

/// An edge of the output, as [`SurfaceConfig::exclusive_edge`] names the one a
/// reservation applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    /// The top edge.
    Top,
    /// The bottom edge.
    Bottom,
    /// The left edge.
    Left,
    /// The right edge.
    Right,
}

impl Edge {
    /// Whether `anchor` holds this edge and the one opposite it, so that the
    /// compositor sets the surface's extent across them.
    fn is_stretched_by(self, anchor: Anchor) -> bool {
        let (stretched_w, stretched_h) = compositor_owned_axes(anchor);
        match self {
            Edge::Top | Edge::Bottom => stretched_h,
            Edge::Left | Edge::Right => stretched_w,
        }
    }

    /// The anchor of this edge alone.
    pub fn anchor(self) -> Anchor {
        match self {
            Edge::Top => Anchor::TOP,
            Edge::Bottom => Anchor::BOTTOM,
            Edge::Left => Anchor::LEFT,
            Edge::Right => Anchor::RIGHT,
        }
    }
}

/// What a layer surface asks the compositor to keep for it: the zone, and the
/// edge it applies to where one was named and the surface is anchored to it.
/// The two are one request in effect, so they are resolved and sent together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reservation {
    pub zone: i32,
    pub edge: Option<Edge>,
}

/// The reservation `config` makes at this size. An edge the surface is not
/// anchored to is left out, as the compositor would end the connection over
/// it; [`warn_unanchored_exclusive_edge`] says so where the config is set.
///
/// With an edge, the zone is what it would be anchored to that edge alone,
/// unless it is `Auto` on an axis the anchor stretches: the extent there is the
/// screen's, not the surface's to reserve.
pub(crate) fn reservation(config: &SurfaceConfig, width: u32, height: u32) -> Reservation {
    let edge = config
        .exclusive_edge
        .filter(|edge| config.anchor.contains(edge.anchor()));
    let zone = match edge {
        Some(edge)
            if config.exclusive_zone == ExclusiveZone::Auto
                && edge.is_stretched_by(config.anchor) =>
        {
            0
        }
        _ => config.exclusive_zone.resolve(
            edge.map_or(config.anchor, Edge::anchor),
            config.margin,
            width,
            height,
        ),
    };
    Reservation { zone, edge }
}

/// Warn about an exclusive edge that will not be sent, or a zone it leaves
/// with nothing to reserve. Where the config is set, not where it is resolved,
/// which is every resize of a content surface.
pub(crate) fn warn_unanchored_exclusive_edge(id: SurfaceId, config: &SurfaceConfig) {
    let Some(edge) = config.exclusive_edge else {
        return;
    };
    if !config.anchor.contains(edge.anchor()) {
        log::warn!(
            "Surface {id:?}: exclusive edge {edge:?} is not one it is anchored to \
             ({:?}); not sending it",
            config.anchor
        );
    } else if config.exclusive_zone == ExclusiveZone::Auto && edge.is_stretched_by(config.anchor) {
        log::warn!(
            "Surface {id:?}: ExclusiveZone::Auto along {edge:?}, on an axis the \
             compositor stretches, has no extent of its own; reserving nothing"
        );
    }
}

/// The axis an [`ExclusiveZone::Auto`] reservation tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FollowAxis {
    Width,
    Height,
}

impl From<u32> for ExclusiveZone {
    fn from(z: u32) -> Self {
        ExclusiveZone::Fixed(z)
    }
}

impl Default for SurfaceConfig {
    fn default() -> Self {
        Self {
            width: SurfaceExtent::Fixed(400),
            height: SurfaceExtent::Fixed(300),
            anchor: Anchor::empty(),
            layer: Layer::Top,
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
            namespace: "guido-surface".to_string(),
            background_color: Color::rgb(0.1, 0.1, 0.15),
            exclusive_zone: ExclusiveZone::None,
            exclusive_edge: None,
            margin: Margin::default(),
            output: None,
            input_region: None,
            buffer: BufferExtent::Surface,
            zoom: 1.0,
        }
    }
}

impl SurfaceConfig {
    /// Create a new surface configuration with default values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the width of the surface.
    pub fn width(mut self, width: impl Into<SurfaceExtent>) -> Self {
        self.width = width.into();
        self
    }

    /// Set the height of the surface.
    pub fn height(mut self, height: impl Into<SurfaceExtent>) -> Self {
        self.height = height.into();
        self
    }

    /// Set the anchor edges for the surface.
    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;
        self
    }

    /// Set the layer shell layer.
    pub fn layer(mut self, layer: Layer) -> Self {
        self.layer = layer;
        self
    }

    /// Set the namespace identifier for the surface.
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// Set the background color for the surface.
    pub fn background_color(mut self, color: Color) -> Self {
        self.background_color = color;
        self
    }

    /// Set the screen space the surface reserves (see [`ExclusiveZone`]).
    pub fn exclusive_zone(mut self, zone: impl Into<ExclusiveZone>) -> Self {
        self.exclusive_zone = zone.into();
        self
    }

    /// Name the edge the reservation applies to.
    ///
    /// The anchor says it for a surface against one edge. Anchored to both
    /// edges of an axis it says nothing, and a positive zone counts for
    /// nothing either, so a bar the compositor stretches over the whole
    /// screen names its edge to keep its zone:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// SurfaceConfig::new()
    ///     .anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT)
    ///     .exclusive_zone(52)
    ///     .exclusive_edge(Edge::Bottom);
    /// ```
    ///
    /// The surface is then as large as the compositor allows from its first
    /// configure, and the 52 pixels come off the bottom for every other
    /// surface and window.
    ///
    /// The edge has to be one the surface is anchored to; one it is not is
    /// never sent, as the compositor would end the connection over it. It
    /// takes wlr-layer-shell version 5, and on a compositor with an older one
    /// it is not sent either and the zone is what the anchor makes of it.
    /// [`ExclusiveZone::Auto`] follows the edge's axis, so on a stretched one
    /// it reserves nothing: give the zone in pixels there.
    pub fn exclusive_edge(mut self, edge: Edge) -> Self {
        self.exclusive_edge = Some(edge);
        self
    }

    /// Say how much of the surface its buffer covers (see [`BufferExtent`]).
    pub fn buffer(mut self, buffer: BufferExtent) -> Self {
        self.buffer = buffer;
        self
    }

    /// Draw the surface larger or smaller than it says it is: every length in
    /// it is multiplied by `zoom`, on top of the scale of the monitor.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// SurfaceConfig::new().height(32).exclusive_zone(32).zoom(1.5);
    /// ```
    ///
    /// The whole surface is in its own pixels: the widgets, and this config —
    /// the size, the margin, the exclusive zone and the input region. The bar
    /// above is 48 of the monitor's logical pixels high and reserves 48. An
    /// axis the compositor sizes is laid out in what fits: 1280 at a zoom of
    /// two thirds is 1920. [`outputs()`](crate::outputs::outputs) stays in the
    /// monitor's pixels, and a popup takes the zoom its parent has when it is
    /// made.
    ///
    /// It is the scale the surface is drawn at, as a monitor's is, so a text is
    /// as sharp and a frame costs what it would without one. To animate a size
    /// use [`Container::scale`](crate::widgets::Container::scale): a change of
    /// zoom lays the surface out and shapes its texts again.
    ///
    /// A zoom that is not a positive number is ignored, with a warning.
    /// [`SurfaceHandle::set_zoom`] changes it at runtime.
    pub fn zoom(mut self, zoom: f32) -> Self {
        if let Some(zoom) = checked_zoom(zoom) {
            self.zoom = zoom;
        }
        self
    }

    /// This config with its lengths in the compositor's pixels, which is what
    /// the compositor is asked in, and so at a zoom of 1: converted twice, it is
    /// the same.
    pub(crate) fn in_compositor_pixels(&self) -> Self {
        let zoom = self.zoom;
        let mut asked = self.clone();
        asked.zoom = 1.0;
        asked.width = self.width.at_zoom(zoom);
        asked.height = self.height.at_zoom(zoom);
        asked.margin = self.margin.at_zoom(zoom);
        if let ExclusiveZone::Fixed(zone) = self.exclusive_zone {
            asked.exclusive_zone = ExclusiveZone::Fixed(zoomed(zone, zoom));
        }
        for rect in asked.input_region.iter_mut().flatten() {
            *rect = rect.scaled(zoom);
        }
        asked
    }

    /// Set the keyboard interactivity mode.
    ///
    /// - `KeyboardInteractivity::None`: Surface never receives keyboard focus.
    /// - `KeyboardInteractivity::OnDemand`: Surface receives focus when clicked (default).
    /// - `KeyboardInteractivity::Exclusive`: Surface grabs keyboard focus exclusively.
    pub fn keyboard_interactivity(mut self, mode: KeyboardInteractivity) -> Self {
        self.keyboard_interactivity = mode;
        self
    }

    /// Set the margins from the anchored screen edges, applied at creation.
    ///
    /// Use [`SurfaceHandle::set_margin`] to change them at runtime.
    pub fn margin(mut self, margin: impl Into<Margin>) -> Self {
        self.margin = margin.into();
        self
    }

    /// Pin the surface to a specific output (monitor).
    ///
    /// Get output ids from the reactive [`crate::outputs::outputs`] list. If
    /// the output is disconnected before the surface is created, the
    /// compositor chooses one instead. The output cannot be changed after
    /// creation (a layer surface is bound to its output for its lifetime).
    pub fn output(mut self, output: OutputId) -> Self {
        self.output = Some(output);
        self
    }

    /// Limit pointer/touch input to the given rectangles (logical surface
    /// coordinates). Everything outside them lets clicks pass through to
    /// whatever is below. An empty list makes the surface fully
    /// click-through.
    ///
    /// Use `SurfaceHandle::set_input_region` to change it at runtime.
    pub fn input_region(mut self, rects: impl Into<Vec<Rect>>) -> Self {
        self.input_region = Some(rects.into());
        self
    }

    /// Make the whole surface click-through: pointer and touch input passes
    /// to whatever is below. Shorthand for `input_region([])`.
    pub fn click_through(mut self) -> Self {
        self.input_region = Some(Vec::new());
        self
    }
}

/// A length of the application's, in the compositor's pixels at `zoom`.
///
/// One that is there stays there: a zero is layer-shell's "you decide", which a
/// small length at a small zoom does not mean.
fn zoomed(length: u32, zoom: f32) -> u32 {
    let asked = (length as f32 * zoom).round() as u32;
    asked.max(length.min(1))
}

/// A length that may be negative, or nothing, in the same.
fn zoomed_offset(offset: i32, zoom: f32) -> i32 {
    (offset as f32 * zoom).round() as i32
}

/// What a surface the compositor makes `size` is laid out at, under `zoom`.
///
/// To the 64th of a pixel, as browsers lay out: 20 over a zoom of two thirds is
/// 29.999998 in `f32`, and a text 30 wide would wrap in it.
pub(crate) fn layout_size((width, height): (u32, u32), zoom: f32) -> Size {
    Size::new(
        layout_length(width as f32, zoom),
        layout_length(height as f32, zoom),
    )
}

/// One length of [`layout_size`]'s, or a measure's maximum.
pub(crate) fn layout_length(length: f32, zoom: f32) -> f32 {
    crate::region::to_a_64th(length / zoom)
}

/// The fewest of the compositor's pixels that hold `length` of a layout's
/// under `zoom`: what they are laid out at is no shorter.
pub(crate) fn pixels_holding(length: f32, zoom: f32) -> u32 {
    let least = (length * zoom).floor() as u32;
    (least..least.saturating_add(2))
        .find(|&pixels| layout_length(pixels as f32, zoom) >= length)
        .unwrap_or_else(|| least.saturating_add(2))
}

/// `zoom` where a surface can be drawn at it, which takes a positive number.
fn checked_zoom(zoom: f32) -> Option<f32> {
    let usable = zoom.is_finite() && zoom > 0.0;
    if !usable {
        log::warn!("A surface cannot be drawn at a zoom of {zoom}; ignoring it");
    }
    usable.then_some(zoom)
}

/// Which point of the anchor rectangle a popup attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopupAnchor {
    /// Center of the anchor rect.
    #[default]
    None,
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    BottomLeft,
    TopRight,
    BottomRight,
}

/// Which direction a popup grows from its anchor point.
///
/// `Bottom` means "downwards" (typical menu under a bar button).
pub type PopupGravity = PopupAnchor;

/// Configuration for an xdg popup anchored to a parent surface.
///
/// The compositor positions the popup relative to `anchor_rect` (parent
/// surface coordinates) and adjusts it to stay on screen (flip/slide).
///
/// ```no_run
/// # use guido::prelude::*;
/// # let bar_surface_id = SurfaceId::next();
/// # let button_rect = Rect::new(0.0, 0.0, 10.0, 10.0);
/// # let menu_widget = || text("menu");
/// spawn_popup(
///     bar_surface_id,
///     PopupConfig::new()
///         .width(250)
///         .anchor_rect(button_rect)
///         .anchor(PopupAnchor::Bottom)
///         .gravity(PopupGravity::Bottom)
///         .grab(),
///     move || menu_widget(),
/// );
/// ```
#[derive(Clone)]
pub struct PopupConfig {
    /// Popup width in logical pixels, or [`SurfaceExtent::Content`] (the
    /// default) to size it to its content.
    pub width: SurfaceExtent,
    /// Popup height in logical pixels, or [`SurfaceExtent::Content`] (the
    /// default) to size it to its content.
    ///
    /// A content axis is measured as a content-sized layer surface's is, before
    /// the popup is created: the width with no maximum, held under the
    /// output's size, then the height for that width. A maximum is the
    /// content's to give — `width(natural().at_most(300))` — and text wraps
    /// there. The popup is repositioned when its content's size changes
    /// (submenus expanding, a label growing) — at once when it grows, and once
    /// the content has settled when it shrinks, so a close is not cut off in
    /// its first frame. Content using `fill()` on a content axis sizes to what
    /// it holds, as on a scroller's axis.
    pub height: SurfaceExtent,
    /// Rectangle the popup anchors to, in parent surface coordinates.
    pub anchor_rect: Rect,
    /// The widget the popup anchors to, where it is drawn when the popup is
    /// made; [`anchor_rect`](Self::anchor_rect) when it is not on the parent
    /// surface.
    pub anchor_widget: Option<crate::widget_ref::WidgetRef>,
    /// Which point of the anchor rect to attach to.
    pub anchor: PopupAnchor,
    /// Which direction the popup grows.
    pub gravity: PopupGravity,
    /// Extra offset from the anchor point.
    pub offset: (i32, i32),
    /// Take an input grab: clicking outside dismisses the popup (menu
    /// semantics). The compositor reports the dismissal reactively — see
    /// [`PopupHandle::dismissed`].
    pub grab: bool,
    /// Background color of the popup surface.
    pub background_color: Color,
}

impl Default for PopupConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl PopupConfig {
    /// Create a popup configuration that sizes to its content on both axes;
    /// [`width`](Self::width) and [`height`](Self::height) pin them instead.
    pub fn new() -> Self {
        Self {
            width: SurfaceExtent::Content,
            height: SurfaceExtent::Content,
            anchor_rect: Rect::new(0.0, 0.0, 1.0, 1.0),
            anchor_widget: None,
            anchor: PopupAnchor::Bottom,
            gravity: PopupGravity::Bottom,
            offset: (0, 0),
            grab: false,
            background_color: Color::TRANSPARENT,
        }
    }

    /// Set the popup width: logical pixels, or [`content()`] to size it to
    /// its content.
    pub fn width(mut self, width: impl Into<SurfaceExtent>) -> Self {
        self.width = width.into();
        self
    }

    /// Set the popup height: logical pixels, or [`content()`] to size it to
    /// its content.
    pub fn height(mut self, height: impl Into<SurfaceExtent>) -> Self {
        self.height = height.into();
        self
    }

    /// Put this config's lengths, which are the parent's, in the compositor's
    /// pixels under the parent's `zoom`.
    pub(crate) fn at_zoom(&mut self, zoom: f32) {
        self.width = self.width.at_zoom(zoom);
        self.height = self.height.at_zoom(zoom);
        self.anchor_rect = self.anchor_rect.scaled(zoom);
        let (x, y) = self.offset;
        self.offset = (zoomed_offset(x, zoom), zoomed_offset(y, zoom));
    }

    /// The axes a measure holds, and `None` for those it measures.
    pub(crate) fn pins(&self) -> (Option<u32>, Option<u32>) {
        (self.width.fixed(), self.height.fixed())
    }

    /// [`pins`](Self::pins) for a popup that follows its content on some
    /// axis, and `None` for one pinned on both, which has nothing to follow.
    pub(crate) fn content_pins(&self) -> Option<(Option<u32>, Option<u32>)> {
        Some(self.pins()).filter(|(w, h)| w.is_none() || h.is_none())
    }

    /// Set the rectangle the popup anchors to (parent surface coordinates).
    /// Typically a widget's bounds from a [`crate::widget_ref::WidgetRef`].
    pub fn anchor_rect(mut self, rect: Rect) -> Self {
        self.anchor_rect = rect;
        self
    }

    /// Anchor the popup to a widget: to where it is drawn on the parent
    /// surface when the popup is made, scrolled and transformed as it is
    /// then. Taken from the tree by the loop that makes the popup, so the
    /// ref needs no bounds of its own — make it
    /// [`untracked`](crate::widget_ref::create_untracked_widget_ref) and no frame
    /// pays for it.
    ///
    /// A widget that is not laid out on the parent surface, or a ref attached
    /// to nothing, leaves [`anchor_rect`](Self::anchor_rect) in charge.
    pub fn anchor_widget(mut self, widget: crate::widget_ref::WidgetRef) -> Self {
        self.anchor_widget = Some(widget);
        self
    }

    /// Put where [`anchor_widget`](Self::anchor_widget) is drawn on the
    /// surface rooted at `parent` in [`anchor_rect`](Self::anchor_rect).
    ///
    /// `rezoomed` is the zoom the parent is laid out at over the one it is
    /// about to have: the widget is drawn at the first, and what is in this
    /// config is in pixels of the second.
    pub(crate) fn resolve_anchor(
        &mut self,
        tree: &crate::tree::Tree,
        parent: crate::tree::WidgetId,
        rezoomed: f32,
    ) {
        let Some(widget) = self.anchor_widget.and_then(|anchor| anchor.widget()) else {
            return;
        };
        if tree.surface_root_of(widget) != Some(parent) {
            log::warn!("A popup's anchor widget is not on its parent surface");
            return;
        }
        // Read as the refs read it: where it is now, subscribing to nothing.
        let drawn = crate::reactive::diagnostics::snapshot_zone(|| {
            tree.get_surface_relative_bounds(widget)
        });
        if let Some(drawn) = drawn {
            self.anchor_rect = drawn.scaled(rezoomed);
        }
    }

    /// Set which point of the anchor rect the popup attaches to.
    pub fn anchor(mut self, anchor: PopupAnchor) -> Self {
        self.anchor = anchor;
        self
    }

    /// Set which direction the popup grows.
    pub fn gravity(mut self, gravity: PopupGravity) -> Self {
        self.gravity = gravity;
        self
    }

    /// Set an extra offset from the anchor point.
    pub fn offset(mut self, x: i32, y: i32) -> Self {
        self.offset = (x, y);
        self
    }

    /// Take an input grab: clicking outside dismisses the popup.
    pub fn grab(mut self) -> Self {
        self.grab = true;
        self
    }

    /// Set the background color of the popup surface.
    pub fn background_color(mut self, color: Color) -> Self {
        self.background_color = color;
        self
    }
}

/// Handle to a surface for controlling it from widget code.
///
/// The handle can be cloned and shared between callbacks. It allows
/// closing the surface and changing its properties.
///
/// Every surface's scope declares its own handle — one added with
/// [`App::add_surface`](crate::App::add_surface), one from [`spawn_surface`],
/// a popup from [`spawn_popup`] (its own, not its parent's), and a lock cover
/// from [`lock_session`](crate::session_lock::lock_session) — so a tree finds
/// the surface it is in with
/// [`expect_context`](crate::reactive::expect_context). Read it in the factory
/// body, where the scope is current, and capture it into the handlers:
///
/// ```no_run
/// # use guido::prelude::*;
/// App::new().run(|app| {
///     app.add_surface(SurfaceConfig::new().width(300).height(32), || {
///         let surface = expect_context::<SurfaceHandle>();
///         container()
///             .on_click(move || surface.set_size(300, 200))
///             .child(text("Click to grow"))
///     });
/// });
/// ```
#[derive(Clone)]
pub struct SurfaceHandle {
    id: SurfaceId,
}

impl SurfaceHandle {
    /// Close this surface (removes from screen, destroys widget tree).
    ///
    /// The surface goes on the loop's next pass, but its widgets take no
    /// further input from the moment this is called: a key press or a click
    /// already queued behind the one that closed it is not delivered.
    ///
    /// A lock cover from [`lock_session`](crate::session_lock::lock_session)
    /// is the exception: it lasts as long as the lock, so closing one does
    /// nothing but log a warning, and
    /// [`unlock_session`](crate::session_lock::unlock_session) is the way
    /// out. Leaving an output uncovered, or ending the application while the
    /// session is still locked, is what closing it would otherwise do.
    pub fn close(&self) {
        if crate::session_lock::is_lock_cover(self.id) {
            log::warn!(
                "close() on lock cover {:?} ignored: a cover lasts as long as the lock, call unlock_session() to end it",
                self.id
            );
            return;
        }
        push_surface_command(SurfaceCommand::Close(self.id));
    }

    /// Get the surface ID.
    pub fn id(&self) -> SurfaceId {
        self.id
    }

    /// Set the layer shell layer for this surface.
    ///
    /// Changes take effect immediately. Use `Layer::Overlay` to appear above
    /// other windows, `Layer::Top` for normal status bars, etc.
    pub fn set_layer(&self, layer: Layer) {
        push_surface_command(SurfaceCommand::SetLayer { id: self.id, layer });
    }

    /// Set the keyboard interactivity mode for this surface.
    ///
    /// - `KeyboardInteractivity::None`: Surface never receives keyboard focus.
    /// - `KeyboardInteractivity::OnDemand`: Surface receives focus when clicked.
    /// - `KeyboardInteractivity::Exclusive`: Surface grabs keyboard focus exclusively.
    pub fn set_keyboard_interactivity(&self, mode: KeyboardInteractivity) {
        push_surface_command(SurfaceCommand::SetKeyboardInteractivity { id: self.id, mode });
    }

    /// Set the anchor edges for this surface.
    ///
    /// Anchor determines which screen edges the surface attaches to.
    /// For example, `Anchor::TOP | Anchor::LEFT | Anchor::RIGHT` creates a
    /// top bar that spans the width of the screen.
    pub fn set_anchor(&self, anchor: Anchor) {
        push_surface_command(SurfaceCommand::SetAnchor {
            id: self.id,
            anchor,
        });
    }

    /// Set the size of this surface, in the same vocabulary
    /// [`SurfaceConfig::width`] takes — so an axis can be handed back to
    /// [`content()`] at runtime, not only pinned to a number.
    ///
    /// Note: when anchored to both edges on an axis (e.g. LEFT and RIGHT),
    /// the compositor may override that dimension.
    pub fn set_size(&self, width: impl Into<SurfaceExtent>, height: impl Into<SurfaceExtent>) {
        push_surface_command(SurfaceCommand::SetSize {
            id: self.id,
            width: width.into(),
            height: height.into(),
        });
    }

    /// Set the screen-space reservation for this surface, in the same
    /// vocabulary [`SurfaceConfig::exclusive_zone`] takes.
    ///
    /// [`ExclusiveZone::Auto`] keeps following the surface's extent from here
    /// on, exactly as it would had it been declared at creation.
    pub fn set_exclusive_zone(&self, zone: impl Into<ExclusiveZone>) {
        push_surface_command(SurfaceCommand::SetExclusiveZone {
            id: self.id,
            zone: zone.into(),
        });
    }

    /// Set the edge the reservation applies to, as
    /// [`SurfaceConfig::exclusive_edge`] does, or `None` for the one the anchor
    /// gives. Sent in the same commit as the zone.
    pub fn set_exclusive_edge(&self, edge: Option<Edge>) {
        push_surface_command(SurfaceCommand::SetExclusiveEdge { id: self.id, edge });
    }

    /// Set the margins from the anchored screen edges, in the same vocabulary
    /// [`SurfaceConfig::margin`] takes.
    pub fn set_margin(&self, margin: impl Into<Margin>) {
        push_surface_command(SurfaceCommand::SetMargin {
            id: self.id,
            margin: margin.into(),
        });
    }

    /// Set the zoom of this surface, as [`SurfaceConfig::zoom`] does: it is
    /// laid out again and drawn at it on the next frame, and what the config
    /// asked for — size, margin, exclusive zone, input region — is asked for
    /// again at the new one. A popup already open keeps the zoom it has; zoomed
    /// through its own handle, it keeps the box its fixed lengths gave it.
    pub fn set_zoom(&self, zoom: f32) {
        if let Some(zoom) = checked_zoom(zoom) {
            push_surface_command(SurfaceCommand::SetZoom { id: self.id, zoom });
        }
    }

    /// Set the input region for this surface.
    ///
    /// `None` restores the default (the whole surface accepts input).
    /// `Some(rects)` limits pointer/touch input to those rectangles in
    /// logical surface coordinates — everything outside them lets clicks
    /// pass through to whatever is below. `Some(vec![])` makes the surface
    /// fully click-through.
    pub fn set_input_region(&self, rects: Option<Vec<Rect>>) {
        push_surface_command(SurfaceCommand::SetInputRegion { id: self.id, rects });
    }
}

/// Commands for dynamic surface creation/destruction and property modification.
#[allow(clippy::type_complexity)]
pub(crate) enum SurfaceCommand {
    /// Create a new surface with the given configuration and widget factory.
    Create {
        id: SurfaceId,
        config: SurfaceConfig,
        widget_fn: Box<dyn FnOnce() -> Box<dyn Widget>>,
    },
    /// Close and destroy a surface by ID.
    Close(SurfaceId),
    /// Set the layer shell layer for a surface.
    SetLayer { id: SurfaceId, layer: Layer },
    /// Set the keyboard interactivity mode for a surface.
    SetKeyboardInteractivity {
        id: SurfaceId,
        mode: KeyboardInteractivity,
    },
    /// Set the anchor edges for a surface.
    SetAnchor { id: SurfaceId, anchor: Anchor },
    /// Set the size of a surface.
    SetSize {
        id: SurfaceId,
        width: SurfaceExtent,
        height: SurfaceExtent,
    },
    /// Set the screen-space reservation for a surface. Resolved to a protocol
    /// value by the loop, which is where the anchor and the current extent are.
    SetExclusiveZone { id: SurfaceId, zone: ExclusiveZone },
    /// Set the edge a surface's reservation applies to.
    SetExclusiveEdge { id: SurfaceId, edge: Option<Edge> },
    /// Set the margin for a surface.
    SetMargin { id: SurfaceId, margin: Margin },
    /// Set the zoom of a surface.
    SetZoom { id: SurfaceId, zoom: f32 },
    /// Set the input region for a surface.
    SetInputRegion {
        id: SurfaceId,
        rects: Option<Vec<Rect>>,
    },
    /// Create an xdg popup anchored to a parent surface.
    CreatePopup {
        id: SurfaceId,
        parent: SurfaceId,
        config: PopupConfig,
        widget_fn: Box<dyn FnOnce() -> Box<dyn Widget>>,
    },
}

/// Push a surface command to the application's queue, waking the loop that
/// will carry it out.
pub(crate) fn push_surface_command(cmd: SurfaceCommand) {
    with_app_state(|app| app.surface_commands.push(cmd));
}

/// Drain all pending surface commands. Called by the main event loop.
pub(crate) fn drain_surface_commands() -> Vec<SurfaceCommand> {
    with_app_state(|app| app.surface_commands.drain())
}

/// The surfaces a close is queued for and not yet carried out.
pub(crate) fn closes_requested() -> Vec<SurfaceId> {
    with_app_state(|app| {
        app.surface_commands.peek(|queued| {
            queued
                .iter()
                .filter_map(|cmd| match cmd {
                    SurfaceCommand::Close(id) => Some(*id),
                    _ => None,
                })
                .collect()
        })
    })
}

/// Spawn a new surface at runtime.
///
/// This function can be called from anywhere in widget code (e.g., event handlers)
/// to create a new layer shell surface dynamically.
///
/// The widget factory closure creates the root widget for the surface.
///
/// # Arguments
///
/// * `config` - Configuration for the new surface
/// * `widget_fn` - Factory function that creates the root widget for the surface
///
/// # Returns
///
/// A `SurfaceHandle` that can be used to close the surface later.
///
/// # Example
///
/// ```no_run
/// # use guido::prelude::*;
/// let handle = spawn_surface(
///     SurfaceConfig::new()
///         .width(300)
///         .height(200)
///         .layer(Layer::Overlay),
///     || {
///         container()
///             .background(Color::rgb(0.2, 0.2, 0.3))
///             .child(text("Popup content"))
///     }
/// );
///
/// // Later, to close:
/// handle.close();
/// ```
pub fn spawn_surface<W, F>(config: SurfaceConfig, widget_fn: F) -> SurfaceHandle
where
    W: Widget + 'static,
    F: FnOnce() -> W + 'static,
{
    let id = SurfaceId::next();

    push_surface_command(SurfaceCommand::Create {
        id,
        config,
        widget_fn: Box::new(move || Box::new(widget_fn())),
    });

    SurfaceHandle { id }
}

/// Handle to a spawned popup.
///
/// Popups close either programmatically ([`PopupHandle::close`]) or by the
/// compositor (grab + outside click, parent gone): watch that reactively
/// via [`PopupHandle::dismissed`].
#[derive(Clone, Copy)]
pub struct PopupHandle {
    id: SurfaceId,
}

impl PopupHandle {
    /// The popup's surface ID.
    pub fn id(&self) -> SurfaceId {
        self.id
    }

    /// Close the popup programmatically.
    ///
    /// Dismissal is announced when the loop closes it, not here: closing walks
    /// the popup's descendants first, so a submenu is reported gone before the
    /// menu it hangs from — the order the compositor's own dismissal gives.
    ///
    /// Input stops sooner: from the moment this is called, the popup and every
    /// popup hanging from it take none of what is still queued for them, so a
    /// second click on a menu item that closed the menu picks nothing.
    pub fn close(&self) {
        push_surface_command(SurfaceCommand::Close(self.id));
    }

    /// Whether the popup has been dismissed (tracked read — reactive inside
    /// tracked closures). True after `close()` or a compositor dismissal
    /// (click outside a grabbed popup, parent closed).
    ///
    /// Safe to read after the popup is gone — including from a submenu whose
    /// parent was dismissed by the same click.
    pub fn dismissed(&self) -> bool {
        let live = with_app_state(|app| app.live_popups.borrow().contains(&self.id));
        if live {
            // Tracked only while there is still something to wait for. One
            // notifier serves every popup, so a watcher that stayed subscribed
            // after its own popup was gone would be woken by every dismissal
            // that followed — and applications create these watchers in the
            // click that opens the popup, where the owner is the root, so they
            // accumulate for the life of the `App`. Reading a popup that is
            // already gone subscribes to nothing: the answer can never change
            // again.
            popup_dismissal().track();
        }
        !live
    }
}

/// The notifier that makes reading the registry reactive. It belongs to the
/// application, not to whichever popup happened to be opened first.
static POPUP_DISMISSAL: GlobalSignal<()> = GlobalSignal::new(|| ());

fn popup_dismissal() -> Trigger {
    Trigger::from_signal(POPUP_DISMISSAL.get())
}

/// Mark a popup dismissed (called by the platform layer on popup_done, and
/// on close). Removes the registry entry and notifies every watcher.
pub(crate) fn mark_popup_dismissed(id: SurfaceId) {
    let was_open = with_app_state(|app| app.live_popups.borrow_mut().remove(&id));
    if was_open {
        popup_dismissal().notify();
    }
}

/// Spawn an xdg popup anchored to a parent surface.
///
/// The compositor positions the popup relative to `config.anchor_rect`
/// (parent surface coordinates), keeps it on screen (flip/slide at screen
/// edges), and — with [`PopupConfig::grab`] — dismisses it when the user
/// clicks outside: real menu semantics, no fullscreen overlay needed.
///
/// The popup renders its own widget tree and shares the reactive state
/// with the rest of the app, like any surface — including its own
/// [`SurfaceHandle`], not its parent's.
///
/// # Example
///
/// ```no_run
/// # use guido::prelude::*;
/// # let button_ref = create_widget_ref();
/// # let bar_id = SurfaceId::next();
/// # let menu_open = create_signal(true);
/// # let menu_widget = || text("menu");
/// let button_rect = button_ref.rect().get();
/// let popup = spawn_popup(
///     bar_id,
///     PopupConfig::new()
///         .width(250)
///         .anchor_rect(button_rect)
///         .grab(),
///     move || menu_widget(),
/// );
/// // Reactively observe dismissal (e.g. reset the open/closed state):
/// create_effect(move || {
///     if popup.dismissed() {
///         menu_open.set(false);
///     }
/// });
/// ```
pub fn spawn_popup<W, F>(parent: SurfaceId, config: PopupConfig, widget_fn: F) -> PopupHandle
where
    W: Widget + 'static,
    F: FnOnce() -> W + 'static,
{
    let id = SurfaceId::next();
    with_app_state(|app| app.live_popups.borrow_mut().insert(id));

    push_surface_command(SurfaceCommand::CreatePopup {
        id,
        parent,
        config,
        widget_fn: Box::new(move || Box::new(widget_fn())),
    });

    PopupHandle { id }
}

/// Get a handle to control an existing surface by its id.
///
/// This can be used to modify surfaces added via `add_surface()` or `spawn_surface()`.
/// The handle allows changing surface properties like layer, keyboard interactivity,
/// anchor, size, exclusive zone, and margin.
///
/// A surface's own tree does not need the id: its scope already declares the
/// handle, read with `expect_context::<SurfaceHandle>()` — see
/// [`SurfaceHandle`]. This is for reaching a surface from outside it.
///
/// # Example
///
/// ```no_run
/// # use guido::prelude::*;
/// # let config = SurfaceConfig::new();
/// App::new().run(|app| {
///     let status_bar_id = app.add_surface(config, || text("Status bar"));
///
///     // A panel whose button promotes a bar it does not belong to.
///     app.add_surface(SurfaceConfig::new().width(200).height(80), move || {
///         container()
///             .on_click(move || surface_handle(status_bar_id).set_layer(Layer::Overlay))
///             .child(text("Promote the bar"))
///     });
/// });
/// ```
pub fn surface_handle(id: SurfaceId) -> SurfaceHandle {
    SurfaceHandle { id }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed axis is held at its own value, an owned one at what the
    /// compositor confirmed, and a content axis is left to the measure.
    #[test]
    fn a_measure_holds_fixed_axes_at_their_value_and_owned_ones_at_the_compositors() {
        let confirmed = (300, 32);
        let free = SurfaceConfig::new().width(content()).height(48);
        assert_eq!(measure_pins(&free, confirmed), (None, Some(48)));

        let stretched = SurfaceConfig::new()
            .width(200)
            .height(content())
            .anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT);
        assert_eq!(measure_pins(&stretched, confirmed), (Some(300), None));
    }

    /// Under any zoom a content axis asks for pixels that hold its content, and
    /// for none it does not need: one too few wraps a line, one too many is a
    /// gap a pixel wide.
    #[test]
    fn the_pixels_asked_for_hold_the_content_and_no_more() {
        for zoom in [0.3, 2.0 / 3.0, 1.0, 1.1, 1.25, 1.5, 2.0, 3.0] {
            for quarter in 1..4000 {
                let length = quarter as f32 * 0.25;
                let pixels = pixels_holding(length, zoom);
                let laid_out = |pixels: u32| layout_length(pixels as f32, zoom);
                assert!(laid_out(pixels) >= length, "{length} at {zoom}");
                assert!(laid_out(pixels - 1) < length, "{length} at {zoom}");
            }
        }
        assert_eq!(pixels_holding(30.2, 1.0), 31, "rounded up as ever");
    }

    /// A popup's config is in its parent's pixels, its offset with the rest.
    #[test]
    fn a_popups_lengths_follow_its_parents_zoom() {
        let mut config = PopupConfig::new()
            .width(100)
            .anchor_rect(Rect::new(1.0, 2.0, 3.0, 4.0))
            .offset(-4, 6);
        config.at_zoom(1.5);
        assert_eq!(config.pins(), (Some(150), None));
        assert_eq!(config.anchor_rect, Rect::new(1.5, 3.0, 4.5, 6.0));
        assert_eq!(config.offset, (-6, 9));
    }

    /// Zero is layer-shell's "you decide", so a length only shrinks to it when
    /// it was one.
    #[test]
    fn a_small_length_at_a_small_zoom_is_still_one() {
        let asked = SurfaceConfig::new()
            .width(0)
            .height(1)
            .zoom(0.25)
            .in_compositor_pixels();
        assert_eq!(asked.width, SurfaceExtent::Fixed(0));
        assert_eq!(asked.height, SurfaceExtent::Fixed(1));
    }

    /// While the content is in flight a content axis asks for no less than it
    /// did, and grows at once; settled, it asks for what it measured. A pinned
    /// axis is the pin either way, so a fixed height lowered mid-animation is
    /// asked for when it is set.
    #[test]
    fn a_content_axis_shrinks_once_settled_and_grows_at_once() {
        let content = (None, None);
        assert_eq!(
            held_while_in_flight((200, 24), (200, 80), content, true),
            (200, 80)
        );
        assert_eq!(
            held_while_in_flight((240, 80), (200, 24), content, true),
            (240, 80)
        );
        assert_eq!(
            held_while_in_flight((200, 24), (200, 80), content, false),
            (200, 24)
        );

        let pinned = (Some(200), Some(24));
        assert_eq!(
            held_while_in_flight((200, 24), (300, 80), pinned, true),
            (200, 24)
        );
    }

    /// The doc promises "the same shorthands a `Padding` takes, in the same
    /// order". The two types are written out separately — one holds i32 for the
    /// protocol, the other f32 for layout — so the promise is only worth
    /// anything if something checks it. This does, edge by edge, over every
    /// shorthand and a set of inputs where confusing two edges shows up:
    /// asymmetric, and non-zero everywhere.
    #[test]
    fn a_margin_converts_exactly_as_a_padding_does() {
        let same = |m: Margin, p: crate::widgets::Padding, what: &str| {
            assert_eq!(m.top as f32, p.top, "{what}: top");
            assert_eq!(m.right as f32, p.right, "{what}: right");
            assert_eq!(m.bottom as f32, p.bottom, "{what}: bottom");
            assert_eq!(m.left as f32, p.left, "{what}: left");
        };

        same(
            Margin::from(8),
            crate::widgets::Padding::from(8),
            "one value",
        );
        same(
            Margin::all(8),
            crate::widgets::Padding::all(8.0),
            "all(), the named form",
        );
        same(
            Margin::from([4, 12]),
            crate::widgets::Padding::from([4, 12]),
            "[vertical, horizontal]",
        );
        same(
            Margin::from([1, 2, 3, 4]),
            crate::widgets::Padding::from([1, 2, 3, 4]),
            "[top, right, bottom, left]",
        );

        // And spelled out once, so a shared mistake in both types would still
        // be caught: CSS order, clockwise from the top.
        assert_eq!(
            Margin::from([1, 2, 3, 4]),
            Margin {
                top: 1,
                right: 2,
                bottom: 3,
                left: 4
            }
        );
        assert_eq!(
            Margin::from([4, 12]),
            Margin {
                top: 4,
                right: 12,
                bottom: 4,
                left: 12
            }
        );
    }

    /// The anchored edge's margin is the compositor's to add, so `Auto` counts
    /// only the one facing away.
    #[test]
    fn an_auto_zone_adds_the_margin_facing_away_from_its_anchor() {
        let margin = Margin::from([6, 20, 9, 30]);
        let top = ExclusiveZone::Auto.resolve(Anchor::TOP, margin, 800, 32);
        assert_eq!(top, 32 + 9, "a top bar counts its bottom margin");

        let bottom = ExclusiveZone::Auto.resolve(Anchor::BOTTOM, margin, 800, 32);
        assert_eq!(bottom, 32 + 6, "a bottom bar counts its top margin");

        let left = ExclusiveZone::Auto.resolve(Anchor::LEFT, margin, 48, 600);
        assert_eq!(left, 48 + 20, "a left dock counts its right margin");

        let right = ExclusiveZone::Auto.resolve(Anchor::RIGHT, margin, 48, 600);
        assert_eq!(right, 48 + 30, "a right dock counts its left margin");

        let full_width = ExclusiveZone::Auto.resolve(
            Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            margin,
            800,
            32,
        );
        assert_eq!(
            full_width,
            32 + 9,
            "and a full-width bar the same as a top one"
        );
    }

    /// A corner anchor names one edge of each axis, so neither axis is the one
    /// the reservation follows and `Auto` reserves nothing — the layer-shell
    /// spec has no answer for it either.
    ///
    /// It is worth pinning because it is a premise elsewhere: the dock fixtures
    /// that watch the deferral guard in `publish_reservation` are anchored
    /// `LEFT | TOP | BOTTOM` rather than `TOP | LEFT` precisely so that their
    /// assertions do not hold for this reason instead of the intended one.
    #[test]
    fn a_corner_or_full_anchor_has_no_axis_to_follow_and_reserves_nothing() {
        let margin = Margin::all(10);
        assert_eq!(
            ExclusiveZone::Auto.resolve(Anchor::TOP | Anchor::LEFT, margin, 48, 600),
            0
        );
        assert_eq!(
            ExclusiveZone::Auto.resolve(
                Anchor::TOP | Anchor::LEFT | Anchor::RIGHT | Anchor::BOTTOM,
                margin,
                48,
                600
            ),
            0,
            "and so does a surface pinned to all four"
        );
    }

    /// The other policies are numbers, and never consult anything.
    #[test]
    fn the_other_zone_policies_ignore_the_surface() {
        let m = Margin::all(10);
        assert_eq!(ExclusiveZone::None.resolve(Anchor::TOP, m, 800, 32), 0);
        assert_eq!(ExclusiveZone::Ignore.resolve(Anchor::TOP, m, 800, 32), -1);
        assert_eq!(
            ExclusiveZone::from(34u32).resolve(Anchor::TOP, m, 800, 32),
            34
        );
    }

    /// A clean slate: a root owner for the effects, no popups left over from
    /// another test on this thread, and the command queue drained of the
    /// `CreatePopup`s these tests push and nobody consumes.
    fn fresh() {
        crate::reactive::owner::create_root_owner();
        crate::app_state::reset();
    }

    fn popup() -> PopupHandle {
        spawn_popup(SurfaceId::next(), PopupConfig::new().width(120), || {
            crate::widgets::container()
        })
    }

    /// A `PopupHandle` is `Copy` and outlives its popup by design, so every
    /// read through it has to survive the scope that opened it. For a nested
    /// popup that scope *is* the parent popup — the click that opens the child
    /// is dispatched to a widget living inside the parent, and one outside
    /// click dismisses both. A dismissal announced through something owned by
    /// that scope is announced to nobody.
    #[test]
    fn a_popup_reports_its_dismissal_after_the_scope_that_opened_it_is_gone() {
        fresh();
        let (child, parent_scope) = crate::reactive::owner::with_owner(|| {
            let child = popup();
            // The parent popup is also the first thing to watch its child.
            assert!(!child.dismissed());
            child
        });
        crate::reactive::owner::dispose_owner_now(parent_scope);

        assert!(!child.dismissed(), "a live popup is not dismissed");
        mark_popup_dismissed(child.id());
        assert!(child.dismissed(), "and its death is still readable");
    }

    /// Dismissal is the one thing an application watches a popup for, and it
    /// watches it reactively — closing the menu means resetting the state that
    /// opened it.
    #[test]
    fn watching_a_popup_reacts_to_its_dismissal() {
        fresh();
        let popup = popup();
        let seen = std::rc::Rc::new(std::cell::Cell::new(false));
        let observer = seen.clone();
        crate::reactive::create_effect(move || observer.set(popup.dismissed()));
        assert!(!seen.get(), "the effect ran once, on a live popup");

        mark_popup_dismissed(popup.id());
        assert!(seen.get(), "the effect re-ran when the popup was dismissed");
    }

    /// One popup's death says nothing about another's.
    #[test]
    fn a_dismissal_speaks_only_for_the_popup_it_names() {
        fresh();
        let (first, second) = (popup(), popup());

        mark_popup_dismissed(first.id());
        assert!(first.dismissed());
        assert!(!second.dismissed(), "the other popup is still open");
    }

    /// One notifier serves every popup, and applications create their watchers
    /// in the click that opens one — where the owner is the root, so the
    /// watcher lives as long as the `App`. If a watcher stayed subscribed after
    /// its own popup was gone, opening and closing a menu five hundred times
    /// would leave five hundred of them to re-run on the next dismissal.
    #[test]
    fn a_watcher_stops_being_woken_once_its_own_popup_is_gone() {
        fresh();
        let (watched, other) = (popup(), popup());
        let runs = std::rc::Rc::new(std::cell::Cell::new(0));
        let counter = runs.clone();
        crate::reactive::create_effect(move || {
            watched.dismissed();
            counter.set(counter.get() + 1);
        });
        assert_eq!(runs.get(), 1, "the initial run");

        mark_popup_dismissed(watched.id());
        assert_eq!(runs.get(), 2, "woken for its own popup");

        mark_popup_dismissed(other.id());
        assert_eq!(
            runs.get(),
            2,
            "and not for anybody else's, once its own answer can no longer change"
        );
    }

    /// `close()` hands the popup to the loop rather than declaring it gone on
    /// the spot: closing walks the descendants first, so a submenu is reported
    /// gone before the menu it hangs from — the order the compositor's own
    /// dismissal gives. Declaring it here would report them the other way
    /// round, and only for this one path.
    #[test]
    fn closing_leaves_the_announcement_to_the_close_that_follows() {
        fresh();
        let popup = popup();
        popup.close();

        assert!(!popup.dismissed(), "still open until the loop closes it");
        let queued = drain_surface_commands();
        assert!(
            queued
                .iter()
                .any(|c| matches!(c, SurfaceCommand::Close(id) if *id == popup.id())),
            "and the close is queued"
        );
    }

    /// A surface never holds a scale below 1, and a scale it already holds is
    /// not a change.
    ///
    /// The floor used to live inside `buffer_size`, where only the buffer got
    /// it; the renderer and the damage rectangles read the same number and did
    /// not.
    #[test]
    fn a_scale_is_floored_at_one_and_a_repeat_of_it_is_not_a_change() {
        assert_eq!(adopted_scale(1.0, 1.5), (1.5, true));
        assert_eq!(adopted_scale(1.5, 1.5), (1.5, false));
        assert_eq!(adopted_scale(1.5, 2.0), (2.0, true));

        // The 1 a surface starts at, confirmed, tells it nothing new.
        assert_eq!(adopted_scale(1.0, 1.0), (1.0, false));

        // Below 1 is floored, and the floor is what the repeat compares
        // against — so 0.5 twice is one change, not two.
        assert_eq!(adopted_scale(2.0, 0.5), (1.0, true));
        assert_eq!(adopted_scale(1.0, 0.5), (1.0, false));
    }

    /// The buffer is the logical size times the scale, rounded halfway away
    /// from zero — and the two casts this replaced are both wrong at 1.5.
    ///
    /// The scale reached the render target through `scale_factor as u32`,
    /// which is 1 for every scale below 2: a 2560x33 bar on a 1.5-scaled
    /// output drew 2560x33 pixels and the compositor stretched them over
    /// 3840x50. Rounding the product instead, but with a cast, still loses the
    /// half pixel the protocol rounds up — and half a pixel short of the
    /// destination a viewport declares is `wp_viewport: error 2`, which is
    /// fatal.
    #[test]
    fn a_buffer_is_the_logical_size_scaled_and_rounded_half_away_from_zero() {
        // 2560 x 33 at 1.5 is 3840 x 49.5, and the half goes up.
        assert_eq!(buffer_size((2560, 33), 1.5), (3840, 50));

        // Held against both casts this replaced, so that a `buffer_size` that
        // went back to either of them fails here rather than passing the line
        // above by accident. Truncating the scale gives the bar's own size, at
        // 1:1; truncating the product gives half a pixel short.
        let truncated_scale = 1.5_f32 as u32;
        assert_ne!(
            (2560 * truncated_scale, 33 * truncated_scale),
            buffer_size((2560, 33), 1.5)
        );
        assert_ne!(
            ((2560.0 * 1.5) as u32, (33.0 * 1.5) as u32),
            buffer_size((2560, 33), 1.5)
        );

        // The session lock surface from the report, which asked for 5120x2880
        // on a 3840x2160 screen.
        assert_eq!(buffer_size((3840, 2160), 1.5), (5760, 3240));

        // Integer scales are unmoved — what every compositor without the
        // protocol still gets.
        assert_eq!(buffer_size((2560, 32), 1.0), (2560, 32));
        assert_eq!(buffer_size((2560, 32), 2.0), (5120, 64));

        // A scale that is not a binary fraction: 125/120 of 2560 is
        // 2666.66..., and 1.0416666 in f32 is not that number.
        assert_eq!(buffer_size((2560, 33), 125.0 / 120.0), (2667, 34));
    }
}
