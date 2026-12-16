//! Container widget and related functionality.

mod anim_bridge;
mod animated_properties;
pub(in crate::widgets::container) use animated_properties::{AnimKind, AnimSlot, ContainerAnims};
mod animations;
mod box_model;
mod interaction;
mod ripple;
mod scrollable;
mod style;

#[cfg(test)]
mod characterization;

use animations::instant_transition;
pub use animations::{AdvanceResult, AnimationState, get_animated_value};
use interaction::{HitContext, untransform_point};
pub use ripple::{MAX_LIVE_RIPPLES, Ripple, RippleState};
use style::Decoration;

use std::borrow::Cow;
use std::cell::Cell;
use std::rc::Rc;

use crate::animation::{Animatable, IntoAnimated, Motion};
use crate::backdrop::BackdropBlur;
use crate::jobs::{JobRequest, JobType, RequiredJob, request_job};
use crate::layout::{Alignment, Axis, Constraints, Flex, Layout, Length, Size};
use crate::pivot::Pivot;
use crate::reactive::invalidation::is_detached;
use crate::reactive::{
    CursorIcon, Handler, IntoHandler, IntoSignal, Prop, RwSignal, create_derived, create_signal,
    with_signal_tracking,
};
use crate::renderer::{GradientDir, MergeChildren, OpacityMode, PaintContext, Shadow, Shadows};
use crate::transform::{Scale, Transform, Translate};
use crate::tree::{LayoutCtx, Tree, WidgetId};
use crate::widget_ref::{WidgetRef, register_widget_ref};

use super::children::ChildrenSource;
use super::control::Control;
use super::into_child::{IntoChild, IntoChildren};
use super::paint_children::{ChildPaintOptions, paint_children};
use super::scroll::{Scroll, ScrollAxis, ScrollState, ScrollbarMetrics, ScrollbarVisibility};
use super::state_layer::{
    Moves, PressedLayer, RippleConfig, StateStyle, StateWhen, Stateful, resolve_background,
};
use super::widget::{
    Color, Event, EventResponse, Key, LayoutHints, Modifiers, MouseButton, Outsets, Padding,
    Placement, Point, Rect, ScrollSource, Widget,
};

/// Handler for click events, as [`IntoHandler`] hands every handler over: a
/// closure, or a signal saying which callback runs now.
pub type ClickCallback = Handler<()>;

/// Callback for a key-down: the key, the modifiers held with it, and whether
/// a held key produced it rather than a press. Answers whether it took the key.
pub type KeyCallback = Rc<dyn Fn(Key, Modifiers, bool) -> EventResponse>;
/// Callback for a key-up: the key, and the modifiers held as it was released.
/// Answers whether it took the key.
pub type KeyUpCallback = Rc<dyn Fn(Key, Modifiers) -> EventResponse>;
/// Callback for hover events (bool = is_hovered)
pub type HoverCallback = Rc<dyn Fn(bool)>;
/// Callback for scroll events (delta_x, delta_y, source)
pub type ScrollCallback = Rc<dyn Fn(f32, f32, ScrollSource)>;
/// Callback for pointer move events (x, y in container-local coords)
pub type PointerMoveCallback = Rc<dyn Fn(f32, f32)>;
/// Callback for mouse down events (x, y in container-local coords)
pub type MouseDownCallback = Rc<dyn Fn(f32, f32)>;
/// Callback for a press heard on its way down (x, y in container-local coords,
/// and the button), answering whether it took the press
pub type MouseDownCaptureCallback = Rc<dyn Fn(f32, f32, MouseButton) -> EventResponse>;
/// Callback for mouse up events (x, y in container-local coords)
pub type MouseUpCallback = Rc<dyn Fn(f32, f32)>;

/// Gradient direction for linear gradients
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientDirection {
    /// Left to right
    Horizontal,
    /// Top to bottom
    Vertical,
    /// Top-left to bottom-right
    Diagonal,
    /// Top-right to bottom-left
    DiagonalReverse,
}

impl From<GradientDirection> for GradientDir {
    fn from(direction: GradientDirection) -> Self {
        match direction {
            GradientDirection::Horizontal => GradientDir::Horizontal,
            GradientDirection::Vertical => GradientDir::Vertical,
            GradientDirection::Diagonal => GradientDir::Diagonal,
            GradientDirection::DiagonalReverse => GradientDir::DiagonalReverse,
        }
    }
}

/// Linear gradient definition
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinearGradient {
    pub start_color: Color,
    pub end_color: Color,
    pub direction: GradientDirection,
}

impl LinearGradient {
    pub fn new(start: Color, end: Color, direction: GradientDirection) -> Self {
        Self {
            start_color: start,
            end_color: end,
            direction,
        }
    }

    pub fn horizontal(start: Color, end: Color) -> Self {
        Self::new(start, end, GradientDirection::Horizontal)
    }

    pub fn vertical(start: Color, end: Color) -> Self {
        Self::new(start, end, GradientDirection::Vertical)
    }

    /// Top-left to bottom-right.
    pub fn diagonal(start: Color, end: Color) -> Self {
        Self::new(start, end, GradientDirection::Diagonal)
    }
}

/// Border definition
#[derive(Debug, Clone, Copy)]
pub struct Border {
    pub width: f32,
    pub color: Color,
}

impl Border {
    pub fn new(width: impl crate::layout::IntoF32, color: Color) -> Self {
        Self {
            width: width.into_f32(),
            color,
        }
    }
}

/// Overflow behavior for container content
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Overflow {
    /// Content is not clipped and may overflow the container bounds
    #[default]
    Visible,
    /// Content is clipped inside the container's border, as CSS clips at the
    /// padding box: the border, the background and the shadow are not cut,
    /// and the children cannot paint over the border.
    Hidden,
}

/// What the renderer applies to a container's subtree as a whole: the three
/// transform components, the point they act about, the opacity and how it
/// applies, and the blur. Boxed and absent by default, like `anims` and
/// `interaction`.
///
/// Five property fields on every container in every tree, and the
/// overwhelming majority declare none — so they live behind a pointer, and a
/// container that declares none of them does not follow it. The grouping is
/// the one Compose's `graphicsLayer` and Core Animation's `CALayer` make: each
/// is a property of the layer a subtree is drawn as, not of anything drawn in
/// it.
#[derive(Default)]
pub(super) struct LayerProps {
    pub(super) translate: Prop<Translate>,
    pub(super) rotate: Prop<f32>,
    pub(super) scale: Prop<Scale>,
    pub(super) pivot: Prop<Pivot>,
    pub(super) opacity: Prop<f32>,
    /// How a move layout gives this container is played, if it slides there
    /// rather than jumping. The slide itself is the tree's — see
    /// `Tree::set_origin`.
    pub(super) position: Option<crate::animation::TransitionSource<crate::transform::Translate>>,
    pub(super) opacity_mode: Prop<OpacityMode>,
    pub(super) blur: Prop<f32>,
}

/// The decorations a container rarely has. Boxed and absent by default, for
/// the reason [`LayerProps`] above is.
///
/// What earns a place here is being **both large and rarely declared**. A
/// `LinearGradient` is two colours and a direction and a `Shadow` is an offset,
/// a blur, a spread and a colour — 36 bytes each, and since #450 a property
/// field holds its value inline, so `Prop::Unset` occupies all 36 whether
/// anything was declared or not. `backdrop_blur` is as rare and fails the other
/// half at 12 bytes, so it stays where it is. `merge_children` is small and
/// rarer than either, and lives here because `Container` has no room left for
/// a field of any size. The outline's three halves are here for the same
/// reason: a focus ring is declared on a control or two per screen, and so are
/// `align_self` and `out_of_flow`, which a badge or an overlay declares.
#[derive(Default)]
pub(super) struct DecorationProps {
    pub(super) gradient: Prop<Option<LinearGradient>>,
    pub(super) shadow: Prop<Shadows>,
    pub(super) merge_children: Prop<f32>,
    pub(super) outline_width: Prop<f32>,
    pub(super) outline_color: Prop<Color>,
    pub(super) outline_offset: Prop<f32>,
    pub(super) align_self: Prop<Alignment>,
    pub(super) out_of_flow: Prop<bool>,
}

bitflags::bitflags! {
    /// What the pointer is doing to this container.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub(crate) struct InteractionFlags: u8 {
        const HOVERED = 1;
        const PRESSED = 2;
    }
}

/// Interaction state (callbacks, hover/press tracking, state styles, ripple).
/// Only allocated when `.on_click()`, `.when_hovered()`, `.when_pressed()`, etc. are called.
pub(super) struct InteractionState {
    pub(super) on_click: Option<ClickCallback>,
    pub(super) on_double_click: Option<ClickCallback>,
    pub(super) on_right_click: Option<ClickCallback>,
    pub(super) on_middle_click: Option<ClickCallback>,
    pub(super) on_key_down: Option<KeyCallback>,
    pub(super) on_key_up: Option<KeyUpCallback>,
    pub(super) on_key_down_capture: Option<KeyCallback>,
    pub(super) on_key_up_capture: Option<KeyUpCallback>,
    pub(super) on_hover: Option<HoverCallback>,
    pub(super) on_scroll: Option<ScrollCallback>,
    pub(super) on_pointer_move: Option<PointerMoveCallback>,
    pub(super) on_mouse_down: Option<MouseDownCallback>,
    pub(super) on_mouse_down_capture: Option<MouseDownCaptureCallback>,
    pub(super) on_mouse_up: Option<MouseUpCallback>,
    /// A press the widget that owns this container takes on its behalf and
    /// hands down for the pressed look — a scrollbar handle's, whose drag
    /// the scroller runs. Taken there is taken here, so its ripple plays.
    pub(super) press_taken_by_owner: bool,
    /// Which press of a run the press held now was — its
    /// [`count`](Event::MouseDown::count) — so the release knows whether it
    /// ends a double click.
    pub(super) press_count: u32,
    /// Whether Tab stops here, and a press inside takes the focus.
    pub(super) focusable: bool,
    /// Hover and press, behind a signal so that *resolving a state layer
    /// subscribes to them*.
    ///
    /// This is the whole point. The container's own paint subscribes, as
    /// before — but so does any descendant text whose colour resolves through
    /// this container, and that is what a plain `bool` plus a hand-written
    /// `request_job(id, Paint)` could never do: it marked one widget, and the
    /// text's cached paint node was reused with the old colour still in it.
    ///
    /// Read with `get_untracked` from event handling, where the value drives
    /// *behaviour* (drag capture, ripple) and a subscription would be noise;
    /// with `get` from style resolution, where the subscription is the point.
    pub(super) flags: RwSignal<InteractionFlags>,
    /// State layers in declaration order. Resolution walks it backwards, so
    /// the last one declared wins wherever two of them speak about the same
    /// property — CSS's rule at equal specificity, and the only one that lets
    /// a caller decide that an error outranks the focus.
    pub(super) states: Vec<(StateWhen, StateStyle)>,
    /// Which of `translate`, `rotate` and `scale` the declared layers override
    /// between them.
    ///
    /// Decided when the layer is pushed, because that is when it is knowable —
    /// a layer either names the property or it does not, and no signal is
    /// involved. Kept rather than rescanned because it gates the identity fast
    /// path in `animated_transform`, which runs on every paint and every
    /// coalesced pointer move: a button with hover, focus and pressed layers
    /// would otherwise walk three `StateStyle`s to be told nothing turns.
    ///
    /// Three answers rather than one, because that fast path is per component:
    /// `when_pressed(|s| s.scale(0.98))` is the commonest state layer there is,
    /// and a single bit would have made it pay for a translate and a rotate
    /// nothing declares.
    pub(super) declares_transform: Moves,
    /// What this container was declared with, and — once the tree has been in
    /// hand — what that means with the enclosing control's answer folded in.
    ///
    /// Two fields because they answer two questions. `declared_enabled` is
    /// what gates events: dispatch is one recursive walk, so a container that
    /// returns before asking its children *is* the propagation, and reading
    /// the folded answer there would be asking the same ancestors twice.
    /// `enabled` is what a style resolves against, and that question has to be
    /// answerable with no tree — from inside a `create_derived` closure — so
    /// the ancestry is folded once, at registration, into a signal.
    pub(super) declared_enabled: Prop<bool>,
    pub(super) enabled: Prop<bool>,
    /// The pointer's shape over this container — see
    /// [`cursor`](Container::cursor).
    pub(super) cursor: Prop<CursorIcon>,
    pub(super) ripple: RippleState,
}

impl Default for InteractionState {
    fn default() -> Self {
        Self {
            on_click: None,
            on_double_click: None,
            on_right_click: None,
            on_middle_click: None,
            on_key_down: None,
            on_key_up: None,
            on_key_down_capture: None,
            on_key_up_capture: None,
            on_hover: None,
            on_scroll: None,
            on_pointer_move: None,
            on_mouse_down: None,
            on_mouse_down_capture: None,
            on_mouse_up: None,
            press_taken_by_owner: false,
            press_count: 0,
            focusable: false,
            flags: create_signal(InteractionFlags::empty()),
            states: Vec::new(),
            declares_transform: Moves::default(),
            declared_enabled: Prop::Unset,
            enabled: Prop::Unset,
            cursor: Prop::Unset,
            ripple: RippleState::new(),
        }
    }
}

impl InteractionState {
    /// Whether any key listener is declared, in either phase.
    fn listens_for_keys(&self) -> bool {
        self.on_key_down.is_some()
            || self.on_key_up.is_some()
            || self.on_key_down_capture.is_some()
            || self.on_key_up_capture.is_some()
    }

    /// The raw flag, untracked and **ungated by `enabled`** — unlike
    /// [`Control::is_hovered`], which is what a style asks. Event handling can
    /// use it because it never reaches a disabled container: the gate at the
    /// top of `Container::event` returned long before.
    pub(super) fn is_hovered(&self) -> bool {
        self.flags
            .get_untracked()
            .contains(InteractionFlags::HOVERED)
    }

    pub(super) fn is_pressed(&self) -> bool {
        self.flags
            .get_untracked()
            .contains(InteractionFlags::PRESSED)
    }

    /// Set a flag, writing only on a real change so an unchanged pointer move
    /// does not wake every subscriber.
    pub(super) fn set_flag(&self, flag: InteractionFlags, on: bool) {
        let current = self.flags.get_untracked();
        let next = if on { current | flag } else { current - flag };
        if next != current {
            self.flags.set(next);
        }
    }

    /// Whether any state layer is declared at all.
    ///
    /// Gates the subscription in style resolution: a container with only an
    /// `on_click` has nothing to resolve, and must not start repainting on
    /// every hover just because the flags became reactive.
    pub(super) fn has_any_state(&self) -> bool {
        !self.states.is_empty()
    }

    /// The four click handlers that are declared.
    fn click_handlers(&self) -> impl Iterator<Item = &ClickCallback> {
        [
            &self.on_click,
            &self.on_double_click,
            &self.on_right_click,
            &self.on_middle_click,
        ]
        .into_iter()
        .flatten()
    }

    /// Whether a left press is this container's, which is the press a ripple
    /// plays for: it runs a down handler on it, claims it, or the widget that
    /// owns it took the press for it.
    pub(super) fn takes_press(&self) -> bool {
        self.press_taken_by_owner || self.on_mouse_down.is_some() || self.claims_press()
    }

    /// Whether a left press is claimed even without a down handler, so the
    /// matching release reaches what it would run.
    pub(super) fn claims_press(&self) -> bool {
        self.on_mouse_up.is_some()
            || [&self.on_click, &self.on_double_click]
                .into_iter()
                .flatten()
                .any(ClickCallback::has_callback)
    }

    /// Whether a layer with this trigger is declared, without reading any
    /// signal — the gate event handling uses before asking for a repaint.
    pub(super) fn declares(&self, when: impl Fn(&StateWhen) -> bool) -> bool {
        self.states.iter().any(|(w, _)| when(w))
    }

    /// The ripple a pressed layer declares, if one does.
    ///
    /// By value: the caller advances `self.ripple` while holding it, and a
    /// borrow of the whole `InteractionState` would stand in the way of a
    /// borrow of one of its fields.
    pub(super) fn ripple_config(&self) -> Option<RippleConfig> {
        self.states.iter().rev().find_map(|(_, s)| s.ripple)
    }

    /// This container as the interaction unit it is, which is what resolves its
    /// own state layers.
    ///
    /// A container asks [`Control::is_active`] exactly as a `Text` below it
    /// does, so the two cannot come to disagree about the unit they share.
    pub(super) fn as_control(&self, id: WidgetId) -> Control {
        Control::new(id, self.flags, self.enabled)
    }
}

/// Scroll state and configuration, boxed to avoid bloating Container.
/// Only allocated when `.scroll()` is called.
pub(super) struct ScrollData {
    /// What the application declared. Holds the signals and the two styling
    /// closures; nothing reads it per frame except to resolve the metrics.
    pub(super) scroll: Scroll,
    /// The declared measurements, resolved under this pass's layout tracking.
    /// The track and handle rects are arithmetic and read this, not signals.
    pub(super) metrics: ScrollbarMetrics,
    /// What `visibility` said when layout last read it.
    pub(super) scrollbar_visibility: ScrollbarVisibility,
    /// What `fill_viewport` said when layout last read it.
    pub(super) fill_viewport: bool,
    pub(super) scroll_state: ScrollState,
    pub(super) v_scrollbar_track_id: Option<WidgetId>,
    pub(super) v_scrollbar_handle_id: Option<WidgetId>,
    pub(super) v_scrollbar_scale_anim: Option<AnimationState<f32>>,
    pub(super) h_scrollbar_track_id: Option<WidgetId>,
    pub(super) h_scrollbar_handle_id: Option<WidgetId>,
    pub(super) h_scrollbar_scale_anim: Option<AnimationState<f32>>,
}

impl ScrollData {
    /// Built from the declaration and nothing else — there is no default axis
    /// to invent, because a `Scroll` always names one.
    ///
    /// The resolved fields start at their own defaults and are overwritten by
    /// `resolve_scroll` at the top of the first layout, before anything reads
    /// them.
    fn new(scroll: Scroll) -> Self {
        Self {
            scroll,
            metrics: ScrollbarMetrics::default(),
            scrollbar_visibility: ScrollbarVisibility::Always,
            fill_viewport: false,
            scroll_state: ScrollState::default(),
            v_scrollbar_track_id: None,
            v_scrollbar_handle_id: None,
            v_scrollbar_scale_anim: None,
            h_scrollbar_track_id: None,
            h_scrollbar_handle_id: None,
            h_scrollbar_scale_anim: None,
        }
    }
}

pub struct Container {
    // Layout and children
    pub(super) layout: Box<dyn Layout>,
    pub(super) children_source: ChildrenSource,

    // Styling properties
    pub(super) padding: Prop<Padding>,
    pub(super) background: Prop<Color>,
    pub(super) corners: Prop<crate::widgets::Corners>,
    pub(super) border_width: Prop<f32>,
    pub(super) border_color: Prop<Color>,
    pub(super) width: Prop<Length>,
    pub(super) height: Prop<Length>,
    pub(super) overflow: Prop<Overflow>,
    /// What `overflow` resolved to in the last layout or paint.
    ///
    /// Event dispatch needs the value the *drawn* frame used, not the current
    /// one: it tests against `hit.bounds`, which come from the last layout, and
    /// a clip that disagreed with the box it is clipping would answer for a
    /// point the geometry says nothing about. The tracked reads that do
    /// subscribe write here on their way past.
    ///
    /// It is also cheaper than re-reading a closure-backed signal for every
    /// container under the pointer on every coalesced `MouseMove` — but only
    /// one such read of several on that path, so that is a bonus rather than
    /// the reason.
    pub(super) overflow_resolved: Cell<Overflow>,
    /// How far past its own bounds the last layout sized this container's
    /// damage rect to reach, side by side — the outsets of the deepest shadow
    /// it can cast.
    ///
    /// Written by `layout` and read by `animated_shadow`, so the shadow that is
    /// drawn and the rect that is repainted are the *same number* rather than
    /// two computations of it. They were two, and they disagreed: paint asked
    /// [`max_shadow_extent`](style) again, which reads the shadow signal at its
    /// current value, so a card animating from a deep shadow to none was clamped
    /// to the nothing it had not reached yet and the shadow vanished in one
    /// frame while the animation went on running.
    pub(super) shadow_reach: Cell<Outsets>,
    pub(super) visible: Prop<bool>,
    pub(super) layer: Option<Box<LayerProps>>,
    pub(super) decoration: Option<Box<DecorationProps>>,

    // Interaction state (callbacks, hover/press, state styles, ripple)
    // Only allocated when interaction features are used
    pub(super) interaction: Option<Box<InteractionState>>,

    // Widget ref for reactive bounds tracking
    pub(super) widget_ref: Option<WidgetRef>,

    // Backdrop blur: this surface's own content, the compositor's, or both.
    pub(super) backdrop_blur: Prop<BackdropBlur>,
    /// Whether pointer and touch input reaches this container's area, said to
    /// the compositor rather than to the hit test — see
    /// [`takes_input`](Container::takes_input).
    pub(super) takes_input: Prop<bool>,

    /// Declared with `control()`. A container is an interaction unit for other
    /// reasons too — see `is_control` — so this is only the explicit half.
    pub(super) declared_control: bool,

    // Animation state, boxed: ~2.4KB that a container declaring no motion
    // never allocates.
    pub(super) anims: Option<Box<ContainerAnims>>,

    // Scroll configuration
    pub(super) scroll_axis: ScrollAxis,
    pub(super) scroll_data: Option<Box<ScrollData>>,

    /// The axis the last layout left the children ordered along, if any.
    ///
    /// `paint` narrows the children to a cull rect with a binary search, and a
    /// binary search needs a partitioned slice. Which axis partitions them —
    /// and whether any does — is a property of what the layout *did*, not of
    /// what the container was declared with: a `Flex::row()` under a vertical
    /// scroller orders its children along x, and a layout free to put them
    /// anywhere orders them along neither.
    ///
    /// So it is measured once per layout, where the walk over the children is
    /// already happening and is off the frame path, rather than asked of
    /// `Layout` at every paint.
    pub(super) children_sorted_along: Option<Axis>,
}

/// What [`Container::placed`] answers.
struct Placed {
    transform: Transform,
    pivot: Pivot,
    scroll: (f32, f32),
}

impl Container {
    pub fn new() -> Self {
        let children_source = ChildrenSource::default();
        Self {
            layout: Box::new(Flex::column()),
            children_source,
            padding: Prop::Unset,
            background: Prop::Unset,
            corners: Prop::Unset,
            border_width: Prop::Unset,
            border_color: Prop::Unset,
            width: Prop::Unset,
            height: Prop::Unset,
            overflow: Prop::Unset,
            overflow_resolved: Cell::new(Overflow::Visible),
            shadow_reach: Cell::new(Outsets::ZERO),
            visible: Prop::Unset,
            layer: None,
            decoration: None,
            interaction: None,
            widget_ref: None,
            backdrop_blur: Prop::Unset,
            takes_input: Prop::Unset,
            declared_control: false,
            anims: None,
            scroll_axis: ScrollAxis::None,
            scroll_data: None,
            children_sorted_along: None,
        }
    }

    /// Where a transform can carry what this container draws, published for
    /// whoever is about to decide whether to paint it.
    ///
    /// Read inside this widget's own *Paint* scope, which both callers of
    /// `refresh_paint_bounds` open around it. The transform components belong
    /// to paint, and subscribing *layout* to them would make
    /// `.translate(move || ..)` reflow on every write — which is why the scope
    /// is the Paint one and not whichever happens to be open.
    ///
    /// The schedule still carries the ordinary case: the same write queues a
    /// Paint job, and `refresh_paint_bounds` runs from it before this frame
    /// paints. The subscription is for the case the schedule cannot reach — a
    /// widget culled before it ever painted, whose paint never ran to read
    /// anything (#319).
    fn publish_paint_reach(&self, tree: &mut Tree, id: WidgetId, bounds: Rect) {
        let shadow_extent = self.shadow_reach.get();
        // Only this container's own half. What its children add is
        // `children_outset`, which the tree keeps for it — gathered upward as
        // they publish, and re-measured whenever this container lays out. That
        // split is what lets this run from a Paint job without walking
        // anything.
        // A blur spreads in the container's own space, as a shadow does, so
        // its reach is carried by the transform with the shadow's. The blur
        // reaches as far on every side; the shadow each its own.
        // The outline stands outside the box beside the shadow, uniformly,
        // and the blur spreads whichever reaches further — and, since the
        // layer holds what the children draw too, their overhang, which the
        // tree spreads by the same reach.
        let blur = self.max_blur_reach();
        let extent = shadow_extent.max(Outsets::all(self.max_outline_reach())) + Outsets::all(blur);
        // A slide carries the whole box by its offset, after everything else,
        // and only toward where it is drawn: a box drawn above its place
        // reaches further up and no further either side. The transform and
        // the slide draw the children with the box, so both carry their
        // overhang too, blurred first, as the layer is composited — and
        // whatever a child repaints, which is carried through where they
        // draw the box now.
        let (dx, dy) = self.position_offset(tree, id);
        let toward = bounds.offset(dx, dy).outset_beyond(bounds);
        let reach = self.max_transform_reach(bounds, extent).slid(toward);
        let carry = crate::tree::Carry {
            spread: blur,
            // Asked only of a box that can be drawn elsewhere, so a plain
            // one subscribes to nothing more than it did.
            drawn: if self.moving_components().any() || (dx, dy) != (0.0, 0.0) {
                self.placement(tree, id).own
            } else {
                Transform::IDENTITY
            },
            // Every scroll asks for a Paint job, which republishes it here
            // before the frame paints.
            scroll: self.scroll_offset(),
            ..reach.carry
        };
        tree.set_own_paint_reach_and_carry(id, reach.painted, carry);
        // A merged shape changes within five quarters of the distance of a
        // member that moves — the smooth minimum acts only where the two
        // distances are within its reach of each other, and takes a quarter of
        // it off — and casts this container's shadow around all of it.
        tree.set_merge_reach(
            id,
            self.merge_distance(id)
                .map(|distance| distance * 1.25 + shadow_extent.widest()),
        );
    }

    /// Resolve the declared scroll measurements for this pass.
    ///
    /// At the top of `layout`, inside the Layout scope the call opened, because
    /// the gutter these describe comes out of the content box before anything is
    /// measured
    /// — so a width written to a signal has to re-run this container's layout,
    /// not merely repaint it. The geometry below reads the resolved numbers:
    /// a track rect is arithmetic, and arithmetic should not be reading signals
    /// halfway through.
    fn resolve_scroll(&mut self) {
        let Some(data) = self.scroll_data.as_mut() else {
            return;
        };
        let scroll = &data.scroll;
        let defaults = ScrollbarMetrics::default();
        let width = scroll.width.get_or(defaults.width);
        data.metrics = ScrollbarMetrics {
            width,
            hover_width: scroll
                .hover_width
                .get_or(width * defaults.hover_width / defaults.width),
            margin: scroll.margin.get_or(defaults.margin),
            min_handle_size: scroll.min_handle_size.get_or(defaults.min_handle_size),
            reserve_gutter: scroll.reserve_gutter.get_or(defaults.reserve_gutter),
        };
        data.scrollbar_visibility = scroll.visibility.get_or(ScrollbarVisibility::Always);
        data.fill_viewport = scroll.fill_viewport.get_or(false);
    }

    /// Where this container draws itself and its children against where it
    /// was laid out: its own transform, the pivot that turns about, and the
    /// scroll offset it moves its children by.
    ///
    /// Paint, the hit test and [`Widget::placement`] all read the three through
    /// here, so what a widget ref reports, where a click lands and what is
    /// drawn cannot disagree about where this container is. `bounds` is the
    /// laid-out box a relative translate is a fraction of.
    ///
    /// A slide to where layout moved it is part of the transform, applied
    /// last, so it carries the box as a translate does.
    fn placed(&self, tree: &Tree, id: WidgetId, bounds: Rect) -> Placed {
        let (dx, dy) = self.position_offset(tree, id);
        Placed {
            transform: self.animated_transform(id, bounds).translated(dx, dy),
            pivot: self.resolved_pivot(id),
            scroll: self.scroll_offset(),
        }
    }

    /// How far this container has scrolled its content; nothing for one that
    /// does not scroll.
    fn scroll_offset(&self) -> (f32, f32) {
        if self.scroll_axis == ScrollAxis::None {
            return (0.0, 0.0);
        }
        let state = &self.scroll_data().scroll_state;
        (state.offset_x, state.offset_y)
    }

    /// Whether this container slides to where layout moves it.
    fn slides(&self) -> bool {
        self.layer.as_deref().is_some_and(|l| l.position.is_some())
    }

    /// How far from where layout put it this container is drawn, while it
    /// slides there. Asked of the tree only by a container that slides.
    fn position_offset(&self, tree: &Tree, id: WidgetId) -> (f32, f32) {
        if self.slides() {
            tree.position_offset(id)
        } else {
            (0.0, 0.0)
        }
    }

    /// Get scroll data (panics if not scrollable — only call when scroll_axis != None)
    fn scroll_data(&self) -> &ScrollData {
        self.scroll_data.as_deref().expect("scroll_data not set")
    }

    /// Get mutable scroll data (panics if not scrollable)
    fn scroll_mut(&mut self) -> &mut ScrollData {
        self.scroll_data
            .as_deref_mut()
            .expect("scroll_data not set")
    }

    /// Get or create the layer properties.
    fn layer_mut(&mut self) -> &mut LayerProps {
        self.layer.get_or_insert_with(Box::default)
    }

    /// Get or create the decoration group.
    fn decoration_mut(&mut self) -> &mut DecorationProps {
        self.decoration.get_or_insert_with(Box::default)
    }

    pub(super) fn gradient_prop(&self) -> Prop<Option<LinearGradient>> {
        self.decoration
            .as_deref()
            .map_or(Prop::Unset, |d| d.gradient)
    }

    pub(super) fn shadow_prop(&self) -> Prop<Shadows> {
        self.decoration.as_deref().map_or(Prop::Unset, |d| d.shadow)
    }

    pub(super) fn outline_width_prop(&self) -> Prop<f32> {
        self.decoration
            .as_deref()
            .map_or(Prop::Unset, |d| d.outline_width)
    }

    pub(super) fn outline_color_prop(&self) -> Prop<Color> {
        self.decoration
            .as_deref()
            .map_or(Prop::Unset, |d| d.outline_color)
    }

    pub(super) fn outline_offset_prop(&self) -> Prop<f32> {
        self.decoration
            .as_deref()
            .map_or(Prop::Unset, |d| d.outline_offset)
    }

    pub(super) fn align_self_prop(&self) -> Prop<Alignment> {
        self.decoration
            .as_deref()
            .map_or(Prop::Unset, |d| d.align_self)
    }

    pub(super) fn out_of_flow_prop(&self) -> Prop<bool> {
        self.decoration
            .as_deref()
            .map_or(Prop::Unset, |d| d.out_of_flow)
    }

    pub(super) fn merge_children_prop(&self) -> Prop<f32> {
        self.decoration
            .as_deref()
            .map_or(Prop::Unset, |d| d.merge_children)
    }

    pub(super) fn translate_prop(&self) -> Prop<Translate> {
        self.layer.as_deref().map_or(Prop::Unset, |t| t.translate)
    }

    pub(super) fn rotate_prop(&self) -> Prop<f32> {
        self.layer.as_deref().map_or(Prop::Unset, |t| t.rotate)
    }

    pub(super) fn scale_prop(&self) -> Prop<Scale> {
        self.layer.as_deref().map_or(Prop::Unset, |t| t.scale)
    }

    pub(super) fn pivot_prop(&self) -> Prop<Pivot> {
        self.layer.as_deref().map_or(Prop::Unset, |t| t.pivot)
    }

    pub(super) fn opacity_prop(&self) -> Prop<f32> {
        self.layer.as_deref().map_or(Prop::Unset, |t| t.opacity)
    }

    pub(super) fn opacity_mode_prop(&self) -> Prop<OpacityMode> {
        self.layer
            .as_deref()
            .map_or(Prop::Unset, |t| t.opacity_mode)
    }

    pub(super) fn blur_prop(&self) -> Prop<f32> {
        self.layer.as_deref().map_or(Prop::Unset, |t| t.blur)
    }

    /// Mark this container's press as taken by the widget that owns it: see
    /// `InteractionState::press_taken_by_owner`.
    pub(super) fn press_taken_by_owner(mut self) -> Self {
        self.interact_mut().press_taken_by_owner = true;
        self
    }

    /// Get or create interaction state
    fn interact_mut(&mut self) -> &mut InteractionState {
        self.interaction.get_or_insert_with(Box::default)
    }

    /// A `None` handler leaves the container without interaction state rather
    /// than allocating some to hold nothing.
    fn set_click_handler<M>(
        mut self,
        callback: impl IntoHandler<(), M>,
        slot: fn(&mut InteractionState) -> &mut Option<ClickCallback>,
    ) -> Self {
        let handler = callback.into_handler();
        if handler.is_some() || self.interaction.is_some() {
            *slot(self.interact_mut()) = handler;
        }
        self
    }

    /// Set the layout strategy for this container
    pub fn layout(mut self, layout: impl Layout + 'static) -> Self {
        self.layout = Box::new(layout);
        self
    }

    /// Add a single child: a widget value, an `Option` of one, or a closure
    /// returning either for reactive content.
    ///
    /// ```
    /// # use guido::prelude::*;
    /// # let admin = true;
    /// # let count = create_signal(0i32);
    /// container().child(text("always"));
    /// container().child(admin.then(|| text("sometimes")));  // absent when None
    /// container().child(move || (count.get() > 0).then(|| text("badge")));
    /// ```
    pub fn child<M>(mut self, child: impl IntoChild<M>) -> Self {
        child.add_to_container(&mut self.children_source);
        self
    }

    /// Add multiple children (static or dynamic)
    pub fn children<M>(mut self, children: impl IntoChildren<M>) -> Self {
        children.add_to_container(&mut self.children_source);
        self
    }

    /// Set padding in logical pixels.
    ///
    /// Accepts multiple formats via `From` conversions:
    /// - `padding(8.0)` or `padding(8)` — uniform on all sides
    /// - `padding([8.0, 16.0])` — `[vertical, horizontal]` (CSS 2-value shorthand)
    /// - `padding([1.0, 2.0, 3.0, 4.0])` — `[top, right, bottom, left]` (CSS 4-value)
    /// - `padding(Padding::all(8.0).with_top(20.0))` — builder pattern
    /// - `padding(signal)` or `padding(move || ...)` — reactive
    /// - `padding(8.0.transition(200.0))` — eased instead of jumped to
    pub fn padding<M>(mut self, value: impl IntoAnimated<Padding, M>) -> Self {
        self.padding = animated_properties::declare::padding(&mut self.anims, value);
        self
    }

    /// Set the background fill color.
    ///
    /// Supports RGBA transparency. Use [`Color::TRANSPARENT`] for no background.
    /// Accepts static values or reactive signals/closures.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # struct Theme { surface: Color }
    /// # let theme = Theme { surface: Color::rgb(0.12, 0.12, 0.16) };
    /// # let flash = || Keyframes::new(200.0).at(0.0, Color::BLACK).at(0.5, Color::WHITE).at(1.0, Color::BLACK);
    /// # let errors = create_signal(0u32);
    /// container().background(Color::rgb(0.2, 0.2, 0.3));
    /// container().background(Color::rgba(0.0, 0.0, 0.0, 0.5));  // 50% transparent black
    /// container().background(theme.surface.transition(200.0));  // eased
    /// container().background(theme.surface.timeline(flash().played_by(errors)));
    /// ```
    pub fn background<M>(mut self, color: impl IntoAnimated<Color, M>) -> Self {
        self.background = animated_properties::declare::background(&mut self.anims, color);
        self
    }

    // -----------------------------------------------------------------------
    // Shape
    // -----------------------------------------------------------------------

    /// The shape of the corners: how far they are rounded, and how.
    ///
    /// A bare size means rounded corners: one value for all four,
    /// `[top, bottom]` for the two pairs, or `[top-left, top-right,
    /// bottom-right, bottom-left]` clockwise as CSS writes it. A constructor
    /// names another shape:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// container().corners(8.0);
    /// container().corners([16.0, 0.0]);
    /// container().corners(Corners::squircle(12.0));
    /// container().corners(Corners::bevel([16.0, 0.0]));
    /// ```
    ///
    /// The shape reaches everything: the box, its border and shadow, the blur
    /// behind it, the clip its children are cut to, and the region that
    /// answers a click.
    ///
    /// A shape that eases carries its own timing —
    /// `corners(8.0.transition(250.0))`. A transition that crosses zero
    /// curvature changes family in one frame: below zero a corner is concave,
    /// and the formula that draws it (and the one that answers a click) is a
    /// different one. Within a family it is continuous.
    pub fn corners<M>(mut self, corners: impl IntoAnimated<crate::widgets::Corners, M>) -> Self {
        self.corners = animated_properties::declare::corners(&mut self.anims, corners);
        self
    }

    /// Blur what is already behind this container.
    ///
    /// Both backdrops are filtered: what this surface has already drawn, and
    /// what the compositor composites below it where the surface is
    /// translucent. Pair it with a translucent
    /// [`background()`](Self::background) so the result shows through.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .corners(16.0)
    ///     .backdrop_blur(32.0)
    ///     .background(Color::rgba(0.1, 0.1, 0.15, 0.6));
    /// ```
    ///
    /// Restrict it with [`BackdropSources`](crate::backdrop::BackdropSources) when
    /// only one side should soften.
    /// The compositor side needs `ext-background-effect-v1` — check
    /// [`compositor_effects()`](crate::compositor::compositor_effects) — and
    /// carries no radius of its own; the compositor picks one.
    ///
    /// See [`crate::backdrop`] for why both are filtered rather than one
    /// being chosen.
    /// A radius of `0.0` is "no blur", so a blur can be switched off by the
    /// same signal that switches it on — the shape
    /// [`Text::backdrop_blur`](crate::widgets::Text::backdrop_blur) already has.
    /// That is the radius saying so, so it holds wherever the surface is a
    /// source. A blur restricted to the compositor has no radius of its own to
    /// say it with, and asks for its region on its sources alone; switch that
    /// one off with [`BackdropSources::empty`](crate::backdrop::BackdropSources::empty).
    ///
    /// Children of a container that [merges](Self::merge_children) them, all
    /// blurring alike, are blurred as one shape, neck included.
    pub fn backdrop_blur<M>(mut self, blur: impl IntoSignal<BackdropBlur, M>) -> Self {
        self.backdrop_blur = blur.into_prop();
        self
    }

    /// Whether pointer and touch input reaches this container's area at all.
    ///
    /// This is not the hit test. It is what the *compositor* is told, so
    /// `takes_input(false)` does not merely stop this container answering: the
    /// click goes to whatever is behind the surface, a terminal or the desktop.
    /// A container that should refuse input without giving it away is
    /// [`enabled(false)`](Self::enabled), which is a state and keeps blocking
    /// what is underneath.
    ///
    /// The surface says the baseline and a container says the exception. A
    /// surface takes input everywhere unless it declares
    /// [`click_through`](crate::surface::SurfaceConfig::click_through), so:
    ///
    /// ```
    /// # use guido::prelude::*;
    /// // an island in a surface that lets everything else past
    /// container().takes_input(true).corners(20.0);
    ///
    /// // a hole in a bar, where the desktop gets the click
    /// container().takes_input(false).width(200.0);
    /// ```
    ///
    /// **What is declared is this container's own shape, and nothing else.**
    /// Children are covered because they are drawn inside it, not because the
    /// declaration reaches them — so a child that draws *outside* it, which
    /// `overflow(Visible)` allows, is outside the region too:
    ///
    /// ```
    /// # use guido::prelude::*;
    /// # let do_thing = || {};
    /// container()
    ///     .takes_input(true)
    ///     .width(100.0)
    ///     .height(30.0)
    ///     // Drawn 40px below the parent, so outside what it declared: on a
    ///     // click-through surface this handler never runs, because the
    ///     // compositor sends that click to whatever is behind.
    ///     .child(container().translate((0.0, 40.0)).on_click(do_thing));
    /// ```
    ///
    /// It is the container's shape rather than its subtree because a region is
    /// sent to the compositor as rectangles: one declaration is one shape, and
    /// a declaration every descendant inherited would be a shape per painting
    /// widget, every frame the region moves.
    ///
    /// A descendant declaring the opposite is a smaller area declared later, so
    /// an island inside a hole needs no rule of its own.
    ///
    /// The region follows the shape on screen — its corners, its transform, its
    /// clip — because it is read off the frame that was drawn, and it is gone
    /// the moment the container stops painting.
    pub fn takes_input<M>(mut self, takes: impl IntoSignal<bool, M>) -> Self {
        self.takes_input = takes.into_prop();
        self
    }

    /// The shape the pointer takes over this container.
    ///
    /// Resolved from the point after every pointer event: the innermost
    /// widget under it that declares a cursor wins, and with none the pointer
    /// is the arrow. So a clickable row says `Pointer` once, and a field
    /// inside it still shows its I-beam over itself — or whatever its own
    /// [`cursor`](crate::widgets::TextInput::cursor) says — and hands the
    /// row's shape back the moment the pointer leaves it:
    ///
    /// ```
    /// # use guido::prelude::*;
    /// # let open = || {};
    /// # let query = create_signal(String::new());
    /// container()
    ///     .cursor(CursorIcon::Pointer)
    ///     .on_click(open)
    ///     .child(text_input(query));
    /// ```
    ///
    /// A shape that is about the whole surface rather than one place on it —
    /// busy while something loads — is this, on the root:
    ///
    /// ```
    /// # use guido::prelude::*;
    /// # let loading = create_signal(false);
    /// container().cursor(move || {
    ///     if loading.get() { CursorIcon::Wait } else { CursorIcon::Default }
    /// });
    /// ```
    ///
    /// A container that does not [take input](Self::takes_input) claims
    /// nothing, and whatever is beneath it answers instead.
    pub fn cursor<M>(mut self, cursor: impl IntoSignal<CursorIcon, M>) -> Self {
        self.interact_mut().cursor = cursor.into_prop();
        self
    }

    /// Set a border: a width and a colour, together.
    ///
    /// Both halves, always — a width with no colour and a colour with no width
    /// are the same thing, which is no border, so there is nothing for a
    /// half-declaration to mean. Each half takes a signal of its own, so
    /// anything that has to change over time already can:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # struct Theme { line: Color, danger: Color }
    /// # let theme = Theme { line: Color::rgb(0.3, 0.3, 0.35), danger: Color::rgb(0.9, 0.3, 0.2) };
    /// # let failed = create_signal(false);
    /// container().border(1.5, move || if failed.get() { theme.danger } else { theme.line });
    /// ```
    ///
    /// A state layer says it the same way, and replaces the whole border:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # struct Theme { line: Color, accent: Color }
    /// # let theme = Theme { line: Color::rgb(0.3, 0.3, 0.35), accent: Color::rgb(0.4, 0.6, 1.0) };
    /// container()
    ///     .border(1.5, theme.line)
    ///     .when_focused(|s| s.border(1.5, theme.accent));
    /// ```
    ///
    /// A width repeated across layers is a constant in your own code — there is
    /// deliberately no way to leave half a border unsaid.
    ///
    /// Each half carries its own timing, which is what the pair wanted: the
    /// two channels are different types and a border can spring open while its
    /// colour eases.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let thick = create_signal(false);
    /// container().border(
    ///     (move || if thick.get() { 14.0 } else { 2.0 }).transition(SpringConfig::BOUNCY),
    ///     Color::rgb(0.40, 0.50, 0.70).transition(300.0),
    /// );
    /// ```
    pub fn border<M1, M2>(
        mut self,
        width: impl IntoAnimated<f32, M1>,
        color: impl IntoAnimated<Color, M2>,
    ) -> Self {
        self.border_width = animated_properties::declare::border_width(&mut self.anims, width);
        self.border_color = animated_properties::declare::border_color(&mut self.anims, color);
        self
    }

    /// Draw a ring outside the box: `width` wide, `offset` out from its edge,
    /// above everything the box holds, following its corners — CSS's
    /// `outline`.
    ///
    /// It takes no room. The children are laid out as if it were not there,
    /// and showing, hiding or animating it repaints and never relays anything
    /// out, which is what a focus or hover ring wants: a [`border`](Self::border)
    /// takes room inside the box, so a border that thickens on focus moves the
    /// content it surrounds.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # struct Theme { accent: Color }
    /// # let theme = Theme { accent: Color::rgb(0.4, 0.6, 1.0) };
    /// container()
    ///     .corners(8.0)
    ///     .outline(2.0, Color::TRANSPARENT, 2.0)
    ///     .when_focused(|s| s.outline(2.0, theme.accent, 2.0));
    /// ```
    ///
    /// A negative offset draws the ring inside the box, over its edge. Each
    /// half carries its own timing, as the border's do.
    pub fn outline<M1, M2, M3>(
        mut self,
        width: impl IntoAnimated<f32, M1>,
        color: impl IntoAnimated<Color, M2>,
        offset: impl IntoAnimated<f32, M3>,
    ) -> Self {
        let width = animated_properties::declare::outline_width(&mut self.anims, width);
        let color = animated_properties::declare::outline_color(&mut self.anims, color);
        let offset = animated_properties::declare::outline_offset(&mut self.anims, offset);
        let decoration = self.decoration_mut();
        decoration.outline_width = width;
        decoration.outline_color = color;
        decoration.outline_offset = offset;
        self
    }

    /// Set a linear gradient background. Replaces the solid fill while it is
    /// there.
    ///
    /// `None` is "no gradient", so the background shows through again — the same
    /// contract a radius of `0.0` gives
    /// [`backdrop_blur`](Self::backdrop_blur), and for the same reason: without
    /// a value meaning *off*, a gradient that only applies sometimes forces the
    /// caller back to branching in Rust and rebuilding the widget.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # struct Theme { surface: Color }
    /// # let theme = Theme { surface: Color::rgb(0.12, 0.12, 0.16) };
    /// # let expanded = create_signal(false);
    /// # let palette = create_signal(LinearGradient::horizontal(Color::WHITE, Color::BLACK));
    /// container()
    ///     .background(theme.surface)
    ///     .gradient(move || expanded.get().then(|| palette.get()));
    /// ```
    ///
    /// `.transition(..)` eases it as it eases a [`background`](Self::background).
    /// Two gradients that point the same way meet stop by stop, each colour
    /// mixed as a colour transition mixes it. One that turns, appears or goes
    /// has nothing in between to show, and steps halfway through the
    /// transition, as an inset shadow does.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let accent = create_signal(Color::rgb(0.4, 0.6, 1.0));
    /// container().gradient(
    ///     (move || LinearGradient::diagonal(accent.get(), accent.get().darker(0.3)))
    ///         .transition(300.0),
    /// );
    /// container().gradient(LinearGradient::vertical(Color::RED, Color::BLUE).transition(200.0));
    /// ```
    pub fn gradient<M>(mut self, gradient: impl IntoAnimated<Option<LinearGradient>, M>) -> Self {
        let gradient = animated_properties::declare::gradient(&mut self.anims, gradient);
        self.decoration_mut().gradient = gradient;
        self
    }

    /// Set the width of the container.
    ///
    /// `width(w.transition(200.0))` grows and shrinks over time instead of
    /// jumping. A size follows the content it holds as well as the length
    /// declared here, so the animation is over the resolved extent.
    pub fn width<M>(mut self, width: impl IntoAnimated<Length, M>) -> Self {
        self.width = animated_properties::declare::width(&mut self.anims, width);
        self
    }

    /// Set the height of the container. Eases the same way
    /// [`width`](Self::width) does.
    pub fn height<M>(mut self, height: impl IntoAnimated<Length, M>) -> Self {
        self.height = animated_properties::declare::height(&mut self.anims, height);
        self
    }

    /// Set the overflow behaviour for content that exceeds the container bounds.
    pub fn overflow<M>(mut self, overflow: impl IntoSignal<Overflow, M>) -> Self {
        let declared = overflow.into_prop();
        // Seed the cache the event path reads, so a container declared clipped
        // is clipped for the first event too, without depending on a layout
        // having run first.
        self.overflow_resolved
            .set(declared.get_or_untracked(Overflow::Visible));
        self.overflow = declared;
        self
    }

    /// Set visibility of this container.
    ///
    /// When `visible` is false, the container takes up no space in layout,
    /// does not paint, and ignores all events. Nothing inside it advances an
    /// animation while it is hidden, except an exit, which plays out so that
    /// its widget can leave.
    pub fn visible<M>(mut self, visible: impl IntoSignal<bool, M>) -> Self {
        self.visible = visible.into_prop();
        self
    }

    /// Whether this container and everything below it accepts input.
    ///
    /// A disabled subtree takes no clicks, no keys and no scrolls: the event
    /// stops here, so nothing below it has to know why. It is still laid out
    /// and still painted exactly as declared — greying it out is
    /// [`when_disabled`](crate::widgets::Stateful::when_disabled), which reads
    /// the same declaration, so the look and the behaviour cannot come apart:
    ///
    /// ```
    /// use guido::prelude::*;
    ///
    /// let busy = create_signal(false);
    /// let _ = container()
    ///     .enabled(move || !busy.get())
    ///     .child(container().on_click(|| println!("send")))
    ///     .child(text("Send").when_disabled(|s| s.color(Color::GRAY)));
    /// ```
    ///
    /// **Disabling propagates and a descendant cannot undo it.** A container
    /// declaring `enabled(true)` inside one declaring `enabled(false)` is
    /// disabled — the rule Qt, GTK and SwiftUI all settled on, and the only one
    /// under which a form can be switched off in a single place.
    ///
    /// A disabled subtree is not where the keyboard is aimed: it resolves no
    /// `when_focused` layer, so the ring goes with the rest of it. That is what
    /// Qt, GTK, SwiftUI and a `<fieldset disabled>` all do. A field that must go
    /// on saying the keys are *its* while refusing them is not disabled — it is
    /// [read-only](crate::widgets::TextInput::readonly), which is the other
    /// half of this and keeps its focus.
    ///
    /// Declaring it makes the container an interaction unit, as every other
    /// behaviour does, because that is what a descendant asks.
    ///
    /// Enabling is a *declaration*, not a state override: there is no way to
    /// say a container is enabled only while hovered, the same way there is no
    /// way to declare a timing on an override.
    ///
    /// ```compile_fail
    /// use guido::prelude::*;
    ///
    /// let _ = container().when_hovered(|s| s.enabled(false));
    /// ```
    pub fn enabled<M>(mut self, enabled: impl IntoSignal<bool, M>) -> Self {
        self.interact_mut().declared_enabled = enabled.into_prop();
        self
    }

    /// Scroll this container, and say what its scrollbar looks like.
    ///
    /// One value rather than three setters. `scrollbar_visibility` and
    /// `scrollbar` used to be separate and were silent no-ops on a container
    /// that never became scrollable — half a configuration that compiled and
    /// did nothing. There is no way to write that now:
    ///
    /// ```compile_fail,E0599
    /// # use guido::prelude::*;
    /// // The parts cannot be declared apart from the thing they configure.
    /// // E0599 pinned on purpose: a bare `compile_fail` passes on any error at
    /// // all, including a typo in the test itself, so it would go on passing
    /// // long after it stopped meaning anything.
    /// container().scrollbar_visibility(ScrollbarVisibility::Hidden);
    /// ```
    ///
    /// ```compile_fail,E0599
    /// # use guido::prelude::*;
    /// // ... and neither can the styling.
    /// container().scrollbar(|sb| sb.width(6.0));
    /// ```
    ///
    /// ```
    /// # use guido::prelude::*;
    /// container().scroll(Scroll::vertical());
    /// container().scroll(
    ///     Scroll::both()
    ///         .overlay()
    ///         .handle(|h| h.background(Color::RED)),
    /// );
    /// ```
    pub fn scroll(mut self, scroll: Scroll) -> Self {
        self.scroll_axis = scroll.axis;
        self.scroll_data = Some(Box::new(ScrollData::new(scroll)));
        self
    }

    /// Called when the left button, pressed inside the bounds, is released
    /// inside them. A release that has wandered off only ends the press, so
    /// letting go away from the container calls a click off.
    ///
    /// Takes whatever [`IntoHandler`] does: a closure, a
    /// [`Callback`](crate::reactive::Callback), an `Option<Callback>`, or a
    /// closure or signal giving an `Option<Callback>` — the last being what a
    /// `#[component]` callback prop holds, so a component forwards its own
    /// prop with no ceremony:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// #[component]
    /// fn button(#[prop(callback)] on_click: ()) -> impl Widget {
    ///     container().on_click(on_click)
    /// }
    /// ```
    ///
    /// A `None`, or a closure or signal holding `None` at the press, leaves the
    /// press to whatever else is there: the container's own handlers, what
    /// contains it, or what it is drawn over if it draws nothing and nothing
    /// else made it a pointer target.
    pub fn on_click<M>(self, callback: impl IntoHandler<(), M>) -> Self {
        self.set_click_handler(callback, |ix| &mut ix.on_click)
    }

    /// Called on the release of a double click inside the bounds: the second
    /// left click of a run, as the web's `dblclick` is.
    ///
    /// [`on_click`](Self::on_click) still fires for each of the two clicks,
    /// before this does for the second. A third click in the run is a click
    /// and nothing more; a widget that wants it reads the press's
    /// [`count`](Event::MouseDown::count) from the event.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let open = || {};
    /// container().on_click(|| println!("select")).on_double_click(open);
    /// ```
    pub fn on_double_click<M>(self, callback: impl IntoHandler<(), M>) -> Self {
        self.set_click_handler(callback, |ix| &mut ix.on_double_click)
    }

    /// Called on a right-button press inside the bounds.
    pub fn on_right_click<M>(self, callback: impl IntoHandler<(), M>) -> Self {
        self.set_click_handler(callback, |ix| &mut ix.on_right_click)
    }

    /// Called on a middle-button press inside the bounds.
    pub fn on_middle_click<M>(self, callback: impl IntoHandler<(), M>) -> Self {
        self.set_click_handler(callback, |ix| &mut ix.on_middle_click)
    }

    /// Called for a key press nothing with the focus took: one typed while a
    /// focused widget inside lets it through, or with nothing focused at all.
    /// Where two containers both declare it, the inner one hears the key.
    /// A key one of them takes in
    /// [`on_key_down_capture`](Self::on_key_down_capture) never reaches it.
    ///
    /// It answers whether it took the key, in the words of
    /// [`Widget::event`]: `Handled` stops it there, and `Ignored` lets it go
    /// on to the next container listening and then to what the key does by
    /// default — Tab moving the focus.
    ///
    /// The third argument says whether a held key produced it rather than a
    /// press. A held key is delivered once per repeat, so a listener that acts
    /// once per press returns early when it is `true`.
    ///
    /// Delivered while the surface has keyboard focus — a layer surface with
    /// [`KeyboardInteractivity`](crate::platform::KeyboardInteractivity) set,
    /// or a popup holding a grab.
    pub fn on_key_down<F: Fn(Key, Modifiers, bool) -> EventResponse + 'static>(
        mut self,
        callback: F,
    ) -> Self {
        self.interact_mut().on_key_down = Some(Rc::new(callback));
        self
    }

    /// Called for a key release nothing with the focus took, along the same
    /// route as [`on_key_down`](Self::on_key_down): where the press went, the
    /// release goes after it. It answers whether it took the key, as
    /// `on_key_down` does, and hears nothing
    /// [`on_key_up_capture`](Self::on_key_up_capture) took.
    ///
    /// A release is not paired with its press. A focused field that takes a
    /// key's press lets its release through, so a control that must not act on
    /// a release it never saw pressed keeps that record itself.
    pub fn on_key_up<F: Fn(Key, Modifiers) -> EventResponse + 'static>(
        mut self,
        callback: F,
    ) -> Self {
        self.interact_mut().on_key_up = Some(Rc::new(callback));
        self
    }

    /// Called for a key press before the focused widget inside hears it, so
    /// a container can take a key the widget would otherwise use: a launcher
    /// moving its selection with Left and Right while its search field keeps
    /// the focus. The web's capture phase, React's `onKeyDownCapture`, WPF's
    /// `PreviewKeyDown`.
    ///
    /// The key goes down the focus path from the outermost container, and
    /// each capture listener on it hears the key before the ones inside it.
    /// `Handled` stops the key there: nothing inside hears it, neither does
    /// any [`on_key_down`](Self::on_key_down), and Tab does not move the
    /// focus. `Ignored` lets it go on to the next capture listener inward,
    /// then to the focused widget, then up through
    /// [`on_key_down`](Self::on_key_down) as usual. A focused container hears
    /// its own capture before its own `on_key_down`.
    ///
    /// A key the focus path left goes on to the containers listening for it,
    /// as `on_key_down` has it, and a capture listener hears it on the way
    /// down to them, before the listeners inside it. So with nothing focused,
    /// a capture listener hears every key, outermost first, before any
    /// `on_key_down`. A capture on the focus path that let a key through is
    /// not asked a second time.
    ///
    /// The arguments are `on_key_down`'s.
    pub fn on_key_down_capture<F: Fn(Key, Modifiers, bool) -> EventResponse + 'static>(
        mut self,
        callback: F,
    ) -> Self {
        self.interact_mut().on_key_down_capture = Some(Rc::new(callback));
        self
    }

    /// Called for a key release before the focused widget inside hears it,
    /// along the route [`on_key_down_capture`](Self::on_key_down_capture)
    /// takes, and answering as it does: `Handled` keeps the release from
    /// everything after it. A release is not paired with its press, as with
    /// [`on_key_up`](Self::on_key_up).
    pub fn on_key_up_capture<F: Fn(Key, Modifiers) -> EventResponse + 'static>(
        mut self,
        callback: F,
    ) -> Self {
        self.interact_mut().on_key_up_capture = Some(Rc::new(callback));
        self
    }

    /// Make this container a place the keyboard focus can be: Tab stops here,
    /// in reading order among the text inputs and the other focusable
    /// containers, and a press inside takes the focus — what `tabindex="0"`
    /// does in HTML. That is how its own
    /// [`when_focused`](crate::widgets::Stateful::when_focused) and the keys
    /// its [`on_key_down`](Self::on_key_down) hears on the focus path become
    /// reachable without a text input inside.
    ///
    /// Structural, like the event handlers: it says what the container is,
    /// and does not reach paint. A container that is not focusable can still
    /// be given the focus by [`WidgetRef::focus`](crate::widget_ref::WidgetRef::focus);
    /// it is only not a stop.
    pub fn focusable(mut self, focusable: bool) -> Self {
        self.interact_mut().focusable = focusable;
        self
    }

    /// Called with `true` when the pointer comes over the container and
    /// `false` when it leaves. The pointer is over the container while it is
    /// inside the container's shape, or on a child that takes the pointer
    /// wherever that child is drawn, partly outside the container included,
    /// as under CSS `:hover` (#1002). The hover follows the pointer even when
    /// a scroll or a layout moves what is under a still pointer, once the
    /// frame that moved it has been drawn (#842). An animation that only
    /// draws a box elsewhere — a transform, a slide — is followed at the next
    /// pointer event; one that changes a size is a layout, and is followed as
    /// one.
    ///
    /// A callback that takes the container from under a pointer resting on it
    /// — makes it smaller, or shows something on top of it — is answered once
    /// the frame has drawn that: the pointer is off it, the callback undoes
    /// it, and the pointer is on it again, every frame for as long as it
    /// rests there. As with
    /// [`when_hovered`](crate::widgets::Stateful::when_hovered) and a style
    /// that changes the size.
    pub fn on_hover<F: Fn(bool) + 'static>(mut self, callback: F) -> Self {
        self.interact_mut().on_hover = Some(Rc::new(callback));
        self
    }

    /// Calls `callback` with each scroll over this container: the horizontal
    /// and vertical deltas in logical pixels, positive to the right and down,
    /// and the [`ScrollSource`] that made them.
    ///
    /// A touchpad's pixels arrive as the compositor gave them. A notch the
    /// compositor counts arrives as
    /// [`SCROLL_PIXELS_PER_LINE`](crate::widgets::SCROLL_PIXELS_PER_LINE),
    /// and a high-resolution wheel's fraction of a notch as that fraction of
    /// it. So a handler that steps once per notch gathers the deltas until
    /// they make one, whatever the source:
    ///
    /// ```
    /// use std::cell::Cell;
    ///
    /// use guido::prelude::*;
    /// use guido::widgets::SCROLL_PIXELS_PER_LINE;
    ///
    /// fn notches(gathered: &Cell<f32>, delta: f32) -> i32 {
    ///     let total = gathered.get() + delta;
    ///     gathered.set(total % SCROLL_PIXELS_PER_LINE);
    ///     (total / SCROLL_PIXELS_PER_LINE) as i32
    /// }
    ///
    /// let gathered = Cell::new(0.0);
    /// assert_eq!(notches(&gathered, SCROLL_PIXELS_PER_LINE / 2.0), 0);
    /// assert_eq!(notches(&gathered, SCROLL_PIXELS_PER_LINE / 2.0), 1);
    /// assert_eq!(notches(&gathered, -SCROLL_PIXELS_PER_LINE), -1);
    ///
    /// let level = create_signal(5);
    /// let gathered = Cell::new(0.0);
    /// container().on_scroll(move |_dx, dy, _source| {
    ///     let notches = notches(&gathered, dy);
    ///     if notches != 0 {
    ///         level.update(|level| *level -= notches);
    ///     }
    /// });
    /// ```
    pub fn on_scroll<F: Fn(f32, f32, ScrollSource) + 'static>(mut self, callback: F) -> Self {
        self.interact_mut().on_scroll = Some(Rc::new(callback));
        self
    }

    /// Called with the pointer's position, in this container's coordinates,
    /// each time it moves inside the container, or anywhere while a press on
    /// the container is held. Not when what is under a still pointer moves —
    /// a scroll, a layout — though the hover is worked out again then: the
    /// pointer did not move.
    pub fn on_pointer_move<F: Fn(f32, f32) + 'static>(mut self, callback: F) -> Self {
        self.interact_mut().on_pointer_move = Some(Rc::new(callback));
        self
    }

    pub fn on_mouse_down<F: Fn(f32, f32) + 'static>(mut self, callback: F) -> Self {
        self.interact_mut().on_mouse_down = Some(Rc::new(callback));
        self
    }

    /// Called for a press of any button inside the bounds before anything
    /// inside hears it, so a container can see a press it does not take: a
    /// tooltip closing when the button it wraps is pressed. The web's capture phase, React's
    /// `onPointerDownCapture`, WPF's `PreviewMouseDown`.
    ///
    /// The press goes down from the outermost container, and each capture
    /// listener it lands inside hears it before the ones inside it. `Ignored`
    /// lets it go on as if nothing had heard it: to the next capture inward,
    /// to the children, and back up through the handlers that take presses.
    /// `Handled` stops it there: nothing inside hears it, and neither do this
    /// container's own handlers.
    ///
    /// A press is inside where the container's shape is and nothing above
    /// clips it away. A finger landing is a press.
    ///
    /// The arguments are where the press landed, in this container's own
    /// coordinates as [`on_mouse_down`](Self::on_mouse_down) has them, and the
    /// button pressed: a tooltip closes on any of them, as GTK's, Qt's and the
    /// web's do, while the button inside keeps its own handler for each.
    pub fn on_mouse_down_capture<F: Fn(f32, f32, MouseButton) -> EventResponse + 'static>(
        mut self,
        callback: F,
    ) -> Self {
        self.interact_mut().on_mouse_down_capture = Some(Rc::new(callback));
        self
    }

    pub fn on_mouse_up<F: Fn(f32, f32) + 'static>(mut self, callback: F) -> Self {
        self.interact_mut().on_mouse_up = Some(Rc::new(callback));
        self
    }

    /// Attach a [`WidgetRef`] to track this container's surface-relative bounds.
    pub fn widget_ref(mut self, r: WidgetRef) -> Self {
        self.widget_ref = Some(r);
        self
    }

    /// The shadow this container casts — offset, blur, spread and colour, all
    /// four of them — or up to [`Shadows::MAX`] of them, the first on top, any
    /// of which may be [cast inside the box](Shadow::inset) instead.
    ///
    /// There is no elevation level and no table behind one. A design system's
    /// ladder is a set of `Shadow` values the application writes down, the way
    /// it writes down its colours.
    ///
    /// ```
    /// use guido::prelude::*;
    ///
    /// const LIFTED: Shadow = Shadow::new((0.0, 8.0), 16.0, 0.0, Color::BLACK);
    /// let _ = container().shadow(LIFTED);
    /// let _ = container().shadow(LIFTED.transition(120.0));
    /// let _ = container()
    ///     .shadow(Shadow::none().transition(120.0))
    ///     .when_hovered(|s| s.shadow(LIFTED));
    ///
    /// // A tight shadow over a soft one, and a glow inside the edge.
    /// const EDGE: Shadow = Shadow::new((0.0, 1.0), 2.0, 0.0, Color::BLACK);
    /// let _ = container().shadow([EDGE, LIFTED]);
    /// let _ = container().shadow(Shadow::new((0.0, 0.0), 8.0, 0.0, Color::WHITE).inset());
    /// ```
    pub fn shadow<M>(mut self, shadow: impl IntoAnimated<Shadows, M>) -> Self {
        let declared = animated_properties::declare::shadow(&mut self.anims, shadow);
        self.decoration_mut().shadow = declared;
        self
    }

    /// Slide to where layout moves this container, rather than jump there.
    ///
    /// When its origin inside its parent changes — a reorder, an insertion
    /// above it, a sibling that grew — it is drawn where it was and slides to
    /// the new place on `transition`. Layout lands on the new place at once:
    /// the slide is a paint-time offset settling to zero, so nothing re-lays
    /// out while it plays. A move during a move starts from where the
    /// container is drawn, and a spring keeps its speed.
    ///
    /// Measured in the parent's coordinates, so scrolling an ancestor slides
    /// nothing, and a parent that moves carries its children without sliding
    /// them: each level slides only its own move. The first layout places it
    /// without a slide; an entrance is [`Animated::entering_from`]'s.
    ///
    /// Hit testing and [`WidgetRef::rect`] follow where it is drawn;
    /// [`WidgetRef::layout_rect`] is where it is going. A size change is the
    /// width and height's own transitions, which compose with this one.
    ///
    /// It takes what [`transition`](crate::animation::Animate::transition)
    /// takes, read each time a move starts, and a closure of the segment is
    /// handed the old origin and the new one as its `from` and `to`.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// container().animate_position(SpringConfig::SNAPPY);
    /// container().animate_position(200.0);
    /// ```
    ///
    /// [`Animated::entering_from`]: crate::animation::Animated::entering_from
    /// [`WidgetRef::rect`]: crate::widget_ref::WidgetRef::rect
    /// [`WidgetRef::layout_rect`]: crate::widget_ref::WidgetRef::layout_rect
    pub fn animate_position<M>(
        mut self,
        transition: impl crate::animation::IntoTransition<crate::transform::Translate, M>,
    ) -> Self {
        self.layer_mut().position = Some(transition.into_transition());
        self
    }

    /// Draw the backgrounds of this container's direct children as one shape,
    /// reaching for each other once two come within `distance` logical pixels.
    ///
    /// Further apart than `distance`, two children do not touch each other's
    /// outline at all, so one that moves away splits off by itself. Closer,
    /// their outlines lean towards each other, and a concave neck joins them
    /// once the gap is half the distance or less. `0.0` is a plain union:
    /// overlapping children become one shape with no seam, and no neck forms.
    ///
    /// ```
    /// use guido::prelude::*;
    ///
    /// let bubble_x = create_signal(0.0f32);
    /// let pill = Color::rgb(0.1, 0.1, 0.12);
    /// let _ = container()
    ///     .layout(ZStack::new())
    ///     .merge_children(14.0)
    ///     .shadow(Shadow::new((0.0, 10.0), 26.0, 0.0, Color::BLACK.with_alpha(0.5)))
    ///     .child(container().width(160.0).height(36.0).corners(18.0).background(pill))
    ///     .child(
    ///         container()
    ///             .width(34.0)
    ///             .height(34.0)
    ///             .corners(17.0)
    ///             .background(pill)
    ///             .translate(move || (bubble_x.get(), 0.0)),
    ///     );
    /// ```
    ///
    /// What merges is each child's own box — its fill and its border, with
    /// its corners and wherever its transform puts it. What the children hold
    /// is drawn as it always is, over the merged shape. Fills that differ
    /// blend across the neck, and so do borders, which run along the merged
    /// outline rather than around each child; a child without one fades the
    /// border out along the neck.
    ///
    /// This container's own [`border`](Self::border) and
    /// [`shadow`](Self::shadow) belong to the merged shape: the border is drawn
    /// along its outline in place of the children's, and every outer shadow is
    /// cast by it. Never drawn round this container's box, the border takes no
    /// room in it either; [`padding`](Self::padding) is what keeps room
    /// inside. Its inset shadows, and its own background, stay on its own box,
    /// drawn underneath as usual.
    ///
    /// Children that each [blur their backdrop](Self::backdrop_blur) alike
    /// blur it as one: through the merged outline, neck included, so the
    /// merged fill lands on frost all along it. The compositor is asked to
    /// blur behind each child's shape and a box over each neck, since a
    /// region cannot follow the neck's curve. When only some children blur,
    /// each blurs its own box.
    ///
    /// Five things do not merge, and are drawn on their own: a child whose
    /// fill is a [`gradient`](Self::gradient), a child whose backdrop blur
    /// differs from the first child's, a child drawn as a layer —
    /// one that [blurs](Self::blur), or fades under [`opacity`](Self::opacity)
    /// with something drawn over its background, which is then drawn in its
    /// layer, blurred or faded with the rest of it — every child after the first
    /// [`MAX_MEMBERS`](crate::renderer::MAX_MEMBERS), and anything below the
    /// direct children. A debug build says so for the first four. The neck
    /// takes no input — each child answers clicks in its own box — and nor
    /// does the part of this box no child covers, unless this container has a
    /// background of its own. A container that also [scrolls](Self::scroll)
    /// merges its scrollbar track too, since the track is one of its children.
    pub fn merge_children<M>(mut self, distance: impl IntoSignal<f32, M>) -> Self {
        self.decoration_mut().merge_children = distance.into_prop();
        self
    }

    /// Where this container sits in its parent, in place of the alignment
    /// the parent gives every child — CSS's `align-self`.
    ///
    /// A [`ZStack`](crate::layout::ZStack) reads all of it. A
    /// [`Flex`] reads the half across its axis — the
    /// vertical half in a row, the horizontal in a column — in place of its
    /// [cross alignment](crate::layout::Flex::cross_alignment), and the
    /// container keeps its own size across instead of being stretched; along
    /// the axis it stays where the row puts it, as CSS has no `justify-self`
    /// in a flex container. A child [out of flow](Self::out_of_flow) is
    /// placed by all of it in either.
    /// [`Alignment::to`] places it outside an edge rather than inside.
    ///
    /// ```
    /// use guido::prelude::*;
    ///
    /// container()
    ///     .layout(ZStack::new().align(Alignment::CENTER))
    ///     .child(container().width(40).height(40).background(Color::BLUE))
    ///     // A badge on the top-right corner of the centred square
    ///     .child(
    ///         container()
    ///             .width(8)
    ///             .height(8)
    ///             .corners(4)
    ///             .background(Color::RED)
    ///             .align_self(Alignment::TOP_END),
    ///     );
    /// ```
    pub fn align_self<M>(mut self, alignment: impl IntoSignal<Alignment, M>) -> Self {
        self.decoration_mut().align_self = alignment.into_prop();
        self
    }

    /// Take this container out of its parent's flow, as CSS's
    /// `position: absolute` does: it is laid out, placed, drawn and answers
    /// the pointer as any child does, but it takes no room among its
    /// siblings and no part in its parent's size, so it can overflow the
    /// parent without moving anything.
    ///
    /// The parent takes it out before its layout sees the children, so this
    /// holds in every layout, one written outside the crate too. It is
    /// offered what the parent's content was offered, and on an axis it
    /// [`fill()`](crate::layout::fill)s it takes the content's size there.
    /// It is placed by its own [`align_self`](Self::align_self) where it
    /// declares one, and otherwise where the layout would put its only
    /// child: [`Layout::lone_child`], and [`Alignment::to`] hangs it outside
    /// an edge. It is cut only if the parent [clips](Self::overflow).
    ///
    /// ```
    /// use guido::prelude::*;
    ///
    /// // As wide as the island; the wider panel overflows it, centred,
    /// // without pushing whatever stands beside the stack.
    /// container()
    ///     .layout(ZStack::new().align(Alignment::TOP_CENTER))
    ///     .child(container().width(100).height(30))
    ///     .child(container().width(300).height(200).out_of_flow(true));
    /// ```
    pub fn out_of_flow<M>(mut self, out_of_flow: impl IntoSignal<bool, M>) -> Self {
        self.decoration_mut().out_of_flow = out_of_flow.into_prop();
        self
    }

    /// Displace this container from where it was laid out.
    ///
    /// In logical pixels, or in fractions of the container's own size with
    /// [`Translate::relative`], which is what a slide by its own width wants
    /// rather than a width read back through a
    /// [`WidgetRef`]; `Translate::relative` says why.
    ///
    /// Paint-only, like the other two: the space the layout gave it does not
    /// move, so nothing around it shifts.
    ///
    /// The three components move independently: each carries its own timing,
    /// so a card can spring into place while its rotation eases. Declaring one
    /// says nothing about the other two.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let offset = create_signal(0.0f32);
    /// # let target = create_signal(Translate::NONE);
    /// # let refusals = create_signal(0u32);
    /// # let nod = || Keyframes::new(200.0).at(0.0, Translate::NONE).at(0.5, Translate::new(0.0, 4.0)).at(1.0, Translate::NONE);
    /// container().translate((20.0, 10.0));
    /// container().translate(Translate::relative(-1.0, 0.0));
    /// container().translate(move || Translate::new(offset.get(), 0.0));
    /// container().translate(target.transition(SpringConfig::SNAPPY));
    /// container().translate(Translate::NONE.timeline(nod().played_by(refusals)));
    /// ```
    pub fn translate<M>(mut self, t: impl IntoAnimated<Translate, M>) -> Self {
        let declared = animated_properties::declare::translate(&mut self.anims, t);
        self.layer_mut().translate = declared;
        self
    }

    /// Turn this container, in degrees, clockwise, about its [`pivot`](Self::pivot).
    ///
    /// The angle is a number and is kept as one — 360 is a full turn, not
    /// zero, and 720 is two. Nothing normalises it, so what
    /// [`rotate`](Self::rotate) is given is what an animation interpolates and
    /// what a read gives back.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let heading = create_signal(0.0f32);
    /// # let rejections = create_signal(0u32);
    /// # let shake = || Keyframes::new(320.0).at(0.0, 0.0).at(0.5, 8.0).at(1.0, 0.0);
    /// container().rotate(45.0);
    /// container().rotate(move || heading.get());
    /// container().rotate(0.0.timeline(shake().played_by(rejections)));
    /// ```
    ///
    /// An eased angle is interpolated as the number it is, so a turn to 360°
    /// is a full revolution. Nothing takes a shorter way round on the
    /// container's behalf: an angle that arrives already wrapped — from
    /// `atan2`, say — wraps the animation with it, and unwrapping it is the
    /// caller's to do because only the caller knows which way was meant.
    pub fn rotate<M>(mut self, degrees: impl IntoAnimated<f32, M>) -> Self {
        let declared = animated_properties::declare::rotate(&mut self.anims, degrees);
        self.layer_mut().rotate = declared;
        self
    }

    /// Resize this container about its [`pivot`](Self::pivot), without
    /// re-running layout.
    ///
    /// A bare factor scales both axes; a pair scales them apart.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let open_size = create_signal(Scale::NONE);
    /// # let beats = create_signal(0u32);
    /// # let pulse = || Keyframes::new(200.0).at(0.0, Scale::NONE).at(0.5, Scale::uniform(1.1)).at(1.0, Scale::NONE);
    /// container().scale(1.5);
    /// container().scale((2.0, 0.5));
    /// container().scale(open_size.transition(SpringConfig::SNAPPY));
    /// container().scale(Scale::NONE.timeline(pulse().played_by(beats)));
    /// ```
    pub fn scale<M>(mut self, factor: impl IntoAnimated<Scale, M>) -> Self {
        let declared = animated_properties::declare::scale(&mut self.anims, factor);
        self.layer_mut().scale = declared;
        self
    }

    /// How opaque this container and everything in it is drawn, from `0.0`
    /// (invisible) to `1.0` (as declared, the default).
    ///
    /// Paint-only, like the transforms beside it: the space the layout gave
    /// the container does not change, and it still takes input — a container
    /// faded to nothing is still there to be clicked.
    ///
    /// Nested opacities multiply, so a half inside a half is drawn at a
    /// quarter. The subtree fades as one picture, as CSS's `opacity` does:
    /// where two of its draws overlap — a label on a background, a cover under
    /// a title — the overlap fades with the rest instead of showing through.
    /// That takes drawing the subtree into a texture of its own, and it is
    /// only done when two of its draws do overlap; where none does, fading
    /// each on its own is the same picture, and that is what is drawn.
    /// [`opacity_mode`](Self::opacity_mode) says otherwise.
    ///
    /// A container with a backdrop blur in it is the exception: it fades draw
    /// by draw, so its frost keeps frosting what guido drew beneath it in the
    /// surface for the whole of the fade. As one picture the frost would see
    /// only what the container drew — CSS's Backdrop Root — and pop back when
    /// the fade ended. A declared [`blur`](Self::blur) makes the container one
    /// picture regardless, frost and all.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let shown = create_signal(true);
    /// container().opacity(0.5);
    /// container().opacity(move || if shown.get() { 1.0 } else { 0.0 });
    /// container().opacity(1.0.transition(200.0).entering_from(0.0));
    /// ```
    pub fn opacity<M>(mut self, opacity: impl IntoAnimated<f32, M>) -> Self {
        let declared = animated_properties::declare::opacity(&mut self.anims, opacity);
        self.layer_mut().opacity = declared;
        self
    }

    /// How [`opacity`](Self::opacity) applies to what is inside this
    /// container: as one picture ([`OpacityMode::Auto`], the default), or to
    /// every draw on its own ([`OpacityMode::Modulate`]), where an overlap
    /// shows through darker but nothing is drawn offscreen.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// container().opacity(0.5).opacity_mode(OpacityMode::Modulate);
    /// ```
    pub fn opacity_mode<M>(mut self, mode: impl IntoSignal<OpacityMode, M>) -> Self {
        self.layer_mut().opacity_mode = mode.into_prop();
        self
    }

    /// Blur everything this container draws, its children included, by a
    /// radius in logical pixels — the radius a
    /// [`backdrop_blur`](Self::backdrop_blur) takes. Animatable, so a view can
    /// arrive out of focus and sharpen.
    ///
    /// Declaring one composites the container as a layer, a radius of zero
    /// included, as a CSS `filter` does: the subtree is drawn into a texture
    /// and the blur runs over it. The blur spreads past the container's edge
    /// by about its radius and a quarter.
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// container().blur(4.0);
    /// container().blur(0.0.transition(200.0).entering_from(8.0).exiting_to(8.0));
    /// ```
    pub fn blur<M>(mut self, radius: impl IntoAnimated<f32, M>) -> Self {
        let declared = animated_properties::declare::blur(&mut self.anims, radius);
        self.layer_mut().blur = declared;
        self
    }

    /// The point [`rotate`](Self::rotate) turns about and [`scale`](Self::scale)
    /// grows from. The centre of the container by default.
    pub fn pivot<M>(mut self, origin: impl IntoSignal<Pivot, M>) -> Self {
        self.layer_mut().pivot = origin.into_prop();
        self
    }

    /// Declare this container an interaction unit.
    ///
    /// Everything inside resolves hover, press and focus from here, until a
    /// nested `control` takes over. That is what lets a button's label light
    /// up while the pointer is on the button's padding, and what lets a label
    /// react to the focus of the input beside it.
    ///
    /// Rarely written by hand: anything the pointer can act on is a unit by
    /// necessity, so `on_click`, `on_hover`, `on_scroll`, `scrollable` and a
    /// declared state layer all imply it. Write it where the boundary is real
    /// but nothing else announces it — a form field's label and input, a row
    /// whose highlight belongs to the row.
    ///
    /// # Example
    /// ```no_run
    /// # use guido::prelude::*;
    /// # struct Theme { accent: Color }
    /// # let theme = Theme { accent: Color::rgb(0.4, 0.6, 1.0) };
    /// # let password = create_password();
    /// container().control()
    ///     .child(text("Password").when_focused(|s| s.color(theme.accent)))
    ///     .child(password_input(password));
    /// ```
    pub fn control(mut self) -> Self {
        self.declared_control = true;
        // The flags a descendant subscribes to live here, so they have to
        // exist even for a unit that declares no state of its own.
        self.interact_mut();
        self
    }

    /// Fold the enclosing unit's answer into this one's, once, where the tree
    /// is in hand.
    ///
    /// This is the whole mechanism the propagation rests on. Ancestry cannot be
    /// walked from where the question is asked — a descendant resolves its
    /// colour inside a `create_derived` closure, which has no tree — so the walk
    /// happens here, at registration, and leaves behind a signal. The parent's
    /// own fold has already happened, because registration is top-down and
    /// `set_control` runs before the children are registered, so one `&&` per
    /// nested declaration is the whole chain.
    ///
    /// A container that declares nothing keeps `None` and allocates no signal,
    /// which is nearly all of them, and nesting is the only case that allocates
    /// at all — one declaration inside another's reach.
    ///
    /// That one signal belongs to this widget, and dies with it:
    /// `OwnedWidget` re-enters its own scope for `register_children`, so a
    /// keyed list whose rows declare `enabled` beneath a control that also does
    /// no longer leaves a slot per row behind. It did until #330 — the leak was
    /// found here, because this was then the only thing in the widget layer
    /// creating a signal during registration.
    fn fold_enabled(&mut self, tree: &Tree, id: WidgetId) {
        let Some(ix) = self.interaction.as_deref_mut() else {
            return;
        };
        let inherited = tree
            .get_parent(id)
            .and_then(|parent| tree.nearest_control(parent))
            .map_or(Prop::Unset, |control| control.enabled_prop());
        ix.enabled = match (ix.declared_enabled, inherited) {
            (Prop::Unset, above) => above,
            (own, Prop::Unset) => own,
            // Two constants fold to a constant. A literal `.enabled(false)`
            // inside another is the whole of this case, and answering it with
            // a derived signal would be a subscription to two values that
            // cannot change.
            (Prop::Const(own), Prop::Const(above)) => Prop::Const(own && above),
            // At least one side is reactive, so the `&&` has to be asked each
            // time. Neither is `Unset` — the two arms above took those — but
            // `get_or` is how a `Prop` is read and the default it names is the
            // one an undeclared control would have had.
            (own, above) => Prop::Reactive(create_derived(move || {
                above.get_or(true) && own.get_or(true)
            })),
        };
    }

    pub(super) fn is_focusable(&self) -> bool {
        self.interaction.as_ref().is_some_and(|ix| ix.focusable)
    }

    /// Whether this container is an interaction unit.
    ///
    /// A pointer target *is* one — it has to know whether it is being pointed
    /// at — so every behaviour implies it rather than merely allowing it. So
    /// does declaring a state layer, which is what keeps every container
    /// resolving its own states exactly as it did before controls existed.
    ///
    /// A click handler that follows a signal counts whatever the signal holds:
    /// this is asked once, when the container is registered.
    pub(super) fn is_control(&self) -> bool {
        self.listens(|_| true)
    }

    /// Whether this container is a pointer target now: an interaction unit,
    /// with a click handler that follows a signal counting only while the
    /// signal holds a callback, so a press goes on to what is beneath.
    pub(super) fn is_pointer_target(&self) -> bool {
        self.listens(ClickCallback::has_callback)
    }

    fn listens(&self, click: fn(&ClickCallback) -> bool) -> bool {
        if self.declared_control || self.scroll_axis != ScrollAxis::None {
            return true;
        }
        self.interaction.as_ref().is_some_and(|ix| {
            ix.declared_enabled.is_set()
                || ix.has_any_state()
                || ix.on_hover.is_some()
                || ix.on_scroll.is_some()
                || ix.on_pointer_move.is_some()
                || ix.on_mouse_down.is_some()
                || ix.on_mouse_up.is_some()
                || ix.click_handlers().any(click)
        })
    }
}

/// The same four declarations a leaf has, in the box's own vocabulary.
///
/// One trait for both means `when_hovered` reads the same on a button and on
/// its label — which is the point of the name: it promises nothing about
/// *whose* hover, because the unit that can be hovered is the control you
/// belong to.
impl Stateful for Container {
    type Style = StateStyle;
    type PressedStyle = StateStyle<PressedLayer>;

    fn push_state_style(&mut self, when: StateWhen, style: StateStyle) {
        let moves = style.moves_anything();
        let ix = self.interact_mut();
        ix.declares_transform.merge(moves);
        ix.states.push((when, style));
    }
}

impl Default for Container {
    fn default() -> Self {
        Self::new()
    }
}

impl Widget for Container {
    fn advance_animations(&mut self, tree: &mut Tree, id: WidgetId) -> bool {
        // Use advance_animations_self for this widget's animations
        let mut any_animating = false;
        // Nothing anyone can see, so nothing to advance and no frame to ask
        // for. Read under tracking, exactly as `layout` reads it: that is the
        // subscription that brings the animation back, because a flip to
        // visible queues the Animation job this pass would otherwise have had
        // to keep asking for.
        //
        // A container hidden before its animation ever started never gets here
        // — layout returns at its own gate, so the sequence is never seeded.
        // This is for one hidden while it runs, which before now went on
        // asking for a frame every vsync and repainting a surface showing
        // nothing (#351).
        //
        // A leaving container skips the question: its exit is what disposes
        // it, so it plays whether or not anything can see it.
        let leaving = self.is_leaving();
        if !leaving && is_detached(id) {
            // Inside a child that is leaving: only the exit moves.
            return false;
        }
        // The containers it sits in are asked by `process_jobs`, before this
        // runs (#666).
        let is_visible =
            leaving || with_signal_tracking(id, JobType::Animation, || self.visible.get_or(true));
        if !is_visible {
            return false;
        }

        // One frame, one instant. Every animation below is asked about the
        // same moment — the ripple included, which used to read a clock of its
        // own a few microseconds later than the rest.
        let now = tree.frame_instant();

        any_animating |= self.advance_declared_animations(id, now);

        if self.slides()
            && let Some(moved) = tree.advance_position(id, now)
        {
            any_animating = true;
            if moved {
                request_job(id, JobRequest::Paint);
            }
        }

        // Advance ripple animation
        if let Some(ref mut ix) = self.interaction
            && ix.ripple.is_active()
            && let Some(config) = ix.ripple_config()
        {
            let ripple_animating = ix.ripple.advance(&config, now);
            if ripple_animating {
                request_job(id, JobRequest::Paint);
            }
            any_animating = any_animating || ripple_animating;
        }

        // Advance kinetic scroll animation
        if let Some(ref mut sd) = self.scroll_data {
            let has_scroll_velocity =
                sd.scroll_state.velocity_x.abs() > 0.5 || sd.scroll_state.velocity_y.abs() > 0.5;
            if has_scroll_velocity {
                let was = (sd.scroll_state.offset_x, sd.scroll_state.offset_y);
                let scroll_animating = sd.scroll_state.advance_momentum(now);
                // A glide moves the content under a pointer that stays put.
                if (sd.scroll_state.offset_x, sd.scroll_state.offset_y) != was {
                    tree.mark_hover_stale(id);
                }
                if scroll_animating {
                    request_job(id, JobRequest::Paint);
                }
                any_animating = any_animating || scroll_animating;
            }
        }

        // Advance scrollbar scale animations (for hover expansion effect)
        // Must be done here since scroll/hover is paint-only and layout may not run
        if self.advance_scrollbar_scale_animations_internal(id, now) {
            any_animating = true;
        }

        // An exit has settled: the container holding the row it was asked
        // for by — this one, or the one it is built in — disposes the row once
        // its last has, and is asked to in this frame.
        if leaving
            && !self.is_exiting()
            && let Some(holder) = tree.row_of(id).and_then(|row| tree.get_parent(row))
        {
            request_job(holder, JobRequest::Reconcile);
        }

        any_animating
    }

    fn begin_exit(&mut self, tree: &mut Tree, id: WidgetId) -> bool {
        let Some(declared) = self.anims.as_deref_mut() else {
            return false;
        };
        if !declared.slots().any(AnimSlot::declares_exit) {
            return false;
        }
        let now = tree.frame_instant();
        // A layout when an exit moves the box, or when the transition chosen
        // for it can overshoot further than the reach layout last recorded.
        let mut relayout = false;
        for slot in declared.slots_mut() {
            let reach = slot.peak_overshoot();
            if slot.begin_exit(now) {
                relayout |= slot.moves_the_box() || slot.peak_overshoot() > reach;
            }
        }
        let follow_up = if relayout {
            RequiredJob::Layout
        } else {
            RequiredJob::Paint
        };
        request_job(id, JobRequest::Animation(follow_up));
        true
    }

    fn is_exiting(&self) -> bool {
        self.anims.as_deref().is_some_and(|declared| {
            declared
                .slots()
                .any(|slot| slot.is_leaving() && slot.is_animating())
        })
    }

    fn cancel_exit(&mut self, tree: &mut Tree, id: WidgetId) {
        let Some(declared) = self.anims.as_deref_mut() else {
            return;
        };
        for slot in declared.slots_mut() {
            slot.cancel_exit();
        }
        // Sent home now, from where each property is, rather than by the
        // Animation job of the next frame: the frame the key came back is the
        // frame the return begins. A size is sent home by the layout its
        // reattach asks for, in this frame too.
        self.advance_declared_animations(id, tree.frame_instant());
    }

    fn reconcile_children(&mut self, tree: &mut Tree, id: WidgetId) -> bool {
        // Ensure container_id is set before reconciliation
        self.children_source.set_container_id(id);
        self.children_source.reconcile_with_tracking(tree)
    }

    fn register_children(&mut self, tree: &mut Tree, id: WidgetId) {
        // Set container_id for children source
        self.children_source.set_container_id(id);

        self.fold_enabled(tree, id);
        tree.set_control(
            id,
            self.is_control()
                .then(|| {
                    self.interaction
                        .as_ref()
                        .map(|ix| Control::new(id, ix.flags, ix.enabled))
                })
                .flatten(),
        );

        if self
            .interaction
            .as_ref()
            .is_some_and(|ix| ix.listens_for_keys())
        {
            tree.listen_for_keys(id);
        }
        if self.visible.is_set() {
            tree.declare_visible(id, self.visible);
        }
        if self.is_focusable() {
            tree.make_tab_stop(id);
        }

        // Register pending children
        self.children_source.register_pending(tree, id);
    }

    fn layout_hints(&self) -> LayoutHints {
        // The parent asks this while laying out; snapshots are right here,
        // because the child's own layout subscribes to the same signals and a
        // change re-runs it and its parent anyway — even when the child is a
        // relayout boundary, which absorbs only what changes below it.
        if !self.visible.get_or_untracked(true) {
            return LayoutHints {
                hidden: true,
                ..LayoutHints::default()
            };
        }
        LayoutHints {
            fill_width: self.width.get_or_untracked(Length::default()).is_fill(),
            fill_height: self.height.get_or_untracked(Length::default()).is_fill(),
            hidden: false,
            leaving: self.is_exiting(),
            align_self: self.align_self_prop().get_untracked(),
            out_of_flow: self.out_of_flow_prop().get_or_untracked(false),
        }
    }

    fn layout(&mut self, ctx: &mut LayoutCtx, constraints: Constraints) -> Size {
        let id = ctx.id();
        let is_visible = self.visible.get_or(true);
        if !is_visible {
            ctx.tree().set_relayout_boundary(id, true);
            return Size::zero();
        }
        // The parent places and sizes itself by these, through
        // `layout_hints`, which subscribes to nothing: these reads are what
        // lay the parent out again when they change.
        let _ = self.align_self_prop().get();
        let _ = self.out_of_flow_prop().get();
        let declared = self.declared_lengths();
        let constraints = Self::own_constraints(declared, constraints);

        // Before `ensure_scrollbar_containers`, which reads the resolved
        // visibility to decide whether to build the parts at all — and before
        // the gutter `child_layout` takes out of the content box, which is
        // measured from the resolved width and margin.
        self.resolve_scroll();

        let boundary = self.is_relayout_boundary_for(declared, constraints);
        ctx.tree().set_relayout_boundary(id, boundary);
        self.ensure_scrollbar_containers(ctx.tree(), id);
        // Before the parent places this container, which is the move a slide
        // is played for.
        if let Some(transition) = self.layer.as_deref().and_then(|l| l.position.as_ref()) {
            ctx.tree().animate_position(id, transition);
        }

        // Before the measurement, because the measurement consumes what this
        // places: `read_box_lengths` reads the animated padding, and a value
        // seeded after it is a value this layout never saw. Asking for another
        // layout afterwards would not do — `measure_natural_size` runs a layout
        // whose size is a *return value*, so on the popup path there is no later
        // pass for a repair to land in.
        //
        // Above it rather than at the top of the function: a layout that skips
        // must not seed, and the gate is what decides that. Below the gate the
        // first layout never skips, because it has no cached constraints.
        self.seed_animations(ctx, id);

        let lengths = self.read_box_lengths(ctx, id, constraints);
        let mut child = self.child_layout(ctx, &lengths, constraints);
        let padding = lengths.padding;

        self.children_source.reconcile_and_get(ctx.tree());
        let (content_size, in_flight) =
            self.lay_out_content(ctx, id, &lengths, &mut child, constraints);
        let children = self.children_source.get();

        // A box sits on the baseline of its content, as CSS has it: without
        // this a styled label reports nothing, and a parent aligning on the
        // baseline falls back to its bottom edge — which is how the idiomatic
        // `container().child(text(..))` would silently miss the alignment it
        // asked for.
        // Child origins are stored relative to their parent, so the child's
        // own offset is all that has to be added.
        if let Some((child_id, child_baseline)) = children
            .iter()
            .find_map(|&cid| ctx.tree_ref().baseline(cid).map(|b| (cid, b)))
            && let Some((_, child_y)) = ctx.tree_ref().get_origin(child_id)
        {
            ctx.tree().set_baseline(id, child_y + child_baseline);
        }

        self.children_sorted_along = sorted_axis(ctx.tree_ref(), children);

        if self.scroll_axis != ScrollAxis::None {
            let sd = self.scroll_mut();
            sd.scroll_state.content_width = content_size.width + padding.horizontal_total();
            sd.scroll_state.content_height = content_size.height + padding.vertical_total();
            sd.scroll_state.viewport_width = child.seen_through.width;
            sd.scroll_state.viewport_height = child.seen_through.height;
            let was = (sd.scroll_state.offset_x, sd.scroll_state.offset_y);
            sd.scroll_state.clamp_offsets();
            // Content that shrank under the end it was scrolled to pulls what
            // is left under the pointer, though no row need move within it:
            // its padding can be what shrank.
            if (sd.scroll_state.offset_x, sd.scroll_state.offset_y) != was {
                ctx.tree().mark_hover_stale(id);
            }
        }

        let size = self.resolve_size(ctx, &lengths, constraints, content_size, in_flight);
        // What the layout recorded its children can be arranged in, or — a
        // layout that says nothing — the size they were.
        let content_least = ctx.minimum().unwrap_or(content_size);
        let least = self.least_size(ctx, &lengths, content_size, content_least, size, in_flight);
        ctx.set_minimum(least);

        self.layout_scrollbar_containers(ctx, id, size, lengths.border);

        // A shadow falls outside the box that casts it, so the damage this
        // container reports has to reach past its own bounds.
        //
        // The *deepest* shadow it can cast, not the one showing: a shadow
        // animates paint-only, so a hover that lifts a card never re-runs this
        // layout, and a reach sized to the resting value would leave the shadow
        // ring outside every damage rect — invisible on the way up, and left
        // behind on the way down. Read under layout tracking, so a declared
        // shadow changing does re-run it.
        //
        // Kept as well as published, because paint clamps to it: the shadow that
        // is drawn and the rect that is repainted have to be one number, not two
        // computations of it made a frame apart.
        let reach = self.max_shadow_extent(id);
        self.shadow_reach.set(reach);
        // The shadow's reach is layout's to publish — it follows the shadow,
        // which layout already tracks. What a transform adds is not: a
        // transform is a paint property and reading it here would make moving a
        // widget reflow it. `refresh_paint_bounds` answers that part, in the
        // pass before paint.
        // The children first, so what the publish below carries upward is what
        // was just measured rather than what stood here before this layout.
        // Layout only: `refresh_paint_bounds` runs from a Paint job, and a walk
        // over the children there would put an O(n) back on the frame path that
        // the window exists to keep off it.
        // What a scroller or an `Overflow::Hidden` box paints is bounded by its
        // own edges, however far the content inside it runs. Counting the
        // overhang would damage, and narrow against, a rect the size of the
        // whole scrolled column.
        //
        // `lengths.overflow` rather than a fresh read: `read_box_lengths`
        // already resolved it under this layout's tracking, so the value is in
        // hand and the dependence is the one that makes a Hidden-to-Visible
        // toggle re-run this.
        ctx.clips_children(
            self.scroll_axis != ScrollAxis::None || lengths.overflow == Overflow::Hidden,
        );
        // Register widget ref so update_widget_refs() can refresh bounds
        if let Some(ref wr) = self.widget_ref {
            register_widget_ref(id, *wr);
        }

        size
    }

    fn event(&mut self, tree: &mut Tree, id: WidgetId, event: &Event) -> EventResponse {
        // Hidden takes nothing, but it gives up what it and its children held,
        // as the disabled gate below does.
        if !self.visible.get_or(true) {
            self.switched_off(tree, id);
            return EventResponse::Ignored;
        }
        let bounds = tree.get_bounds(id).unwrap_or_default();
        let placed = self.placed(tree, id, bounds);
        let mut hit = HitContext {
            bounds,
            corners: self.animated_corners(id),
            transform: placed.transform,
            pivot: placed.pivot,
            withheld: tree.withholding(),
            on_a_child: false,
        };

        // Undo our own transform before hit testing against the laid-out
        // bounds. A transform collapsed to a line has no inverse, and the
        // event goes on without a position rather than with the wrong one —
        // it still has to arrive, because a press given up and a hover
        // cleared are things only a delivered event can do.
        let local_event: Cow<'_, Event> = match event.coords() {
            Some(at) if !hit.transform.is_identity() => Cow::Owned(
                event.with_coords(untransform_point(&hit.transform, hit.pivot, hit.bounds, at)),
            ),
            _ => Cow::Borrowed(event),
        };

        // The subtree gate. Only this container's own declaration, because
        // returning before the children are asked *is* the propagation: an
        // ancestor that is disabled has already stopped the event above us.
        // What it draws still covers the siblings beneath it, as a disabled
        // control does in the DOM, Flutter and Qt; one that only lays out has
        // nothing to cover them with.
        if let Some(ref ix) = self.interaction
            && !ix.declared_enabled.get_or(true)
        {
            self.switched_off(tree, id);
            if hit.contains(local_event.coords()) && self.draws_its_own_surface(id) {
                return EventResponse::Hit;
            }
            return EventResponse::Ignored;
        }

        // On its way down, before anything inside has it (#848).
        if self.capture_key(tree, id, event) == EventResponse::Handled {
            return EventResponse::Handled;
        }

        // Before anything below can return: a point over this container's
        // scrollbar is still a point over this container.
        self.claim_the_cursor(tree, &hit, &local_event);

        // A press on its way down, before anything inside has it (#973). After
        // the cursor, so a press the capture takes still shows this
        // container's.
        if self.capture_press(&hit, &local_event) == EventResponse::Handled {
            return EventResponse::Handled;
        }

        let at = tree.event_instant();

        // Whether the point is inside what this container clips to: its shape
        // inside its border, corners included (#704, #764). Neither its
        // children nor its scrollbar answer outside it, and nested clips
        // intersect because each asks in its own frame. Asked only where there
        // is a clip.
        let clips_children = self.overflow_resolved.get() == Overflow::Hidden
            || self.scroll_axis != ScrollAxis::None;
        let in_clip = clips_children && {
            let (clip, inner) =
                style::inside_border(hit.bounds, hit.corners, self.box_border_width(id));
            clip.contains_shape_at(local_event.coords(), inner)
        };

        // Asked once for the three that run before the children, because the
        // answer is the same one and a container that does not scroll must not
        // pay for it three times on every pointer event. The fourth, after
        // them, asks `watched_content_drag` instead, which answers the same
        // question and the next one in one read.
        if self.scroll_axis != ScrollAxis::None {
            if let Some(response) =
                self.handle_scrollbar_event(tree, id, &hit, &local_event, in_clip)
            {
                return response;
            }
            // Before the children, because a press has to be watched before
            // one of them takes it; after the scrollbar, because a press the
            // scrollbar took is not a press on the content.
            if let Some(response) = self.watch_for_a_content_drag(id, &hit, &local_event, at) {
                return response;
            }
            // And a gesture this scroller has already won is answered here
            // rather than below: nothing under it can take it back, so there
            // is nothing to ask. The move that has *not* been won yet goes the
            // long way round, after the children — see below.
            if self
                .watched_content_drag()
                .is_some_and(|drag| drag.scrolling)
                && let Some(response) =
                    self.claim_the_content_drag(tree, id, &hit, &local_event, at)
            {
                return response;
            }
        }

        // Kept before the children and settled after them, once they have said
        // whether the point is on one of them: where this container's move
        // goes among those owed, so it still hears it before they do, and what
        // was said of the cursor above, taken so a child that says its own
        // can be told apart, and put back if none does.
        let move_slot = tree.pointer_move_slot();
        let cursor_above = tree.cursor_under_the_point();
        tree.point_shows_cursor(Prop::Unset);

        // Children are positioned relative to our origin (and to the scroll
        // offset, when we scroll), so their events have to be too.
        let child_event: Cow<'_, Event> = match local_event.coords() {
            Some(at) => {
                let child_at = hit.rebase(at).offset(placed.scroll.0, placed.scroll.1);
                Cow::Owned(local_event.with_coords(Some(child_at)))
            }
            None => local_event.clone(),
        };

        // Children clipped away by hidden overflow or scrolling are invisible,
        // and an invisible child must not steal a click from a sibling drawn
        // below it (a collapsed submenu used to do exactly that).
        // An event with no position falls outside nothing; it reaches the
        // children owed one, and they answer no, because their own bounds
        // test is given the same absence.
        let outside_clip = clips_children && local_event.coords().is_some() && !in_clip;

        let children = self.children_source.get();
        // A pointer event goes to the children that can be under its point —
        // the window paint narrows to — and to those the pointer record still
        // owes one; an event with no position, or a point this container clips
        // away, to the owed alone (#584, #587). A key goes down the key route
        // (#241).
        // Below a point this container clipped away nothing is under it: the
        // children it is owed to are told without it, and only a press keeps
        // it for its drag and its release.
        let withheld = outside_clip.then(|| tree.begin_withholding());
        let targets = tree.event_targets(
            id,
            children,
            &child_event,
            child_event.coords().filter(|_| !outside_clip),
            self.children_sorted_along,
        );
        let mut blind: Option<Event> = None;
        let mut offer = |tree: &mut Tree, index: usize, positioned: bool| {
            let child_id = children[index];
            // A child playing its exit is drawn and takes nothing: the event
            // goes on to whatever is under it.
            if is_detached(child_id) {
                return EventResponse::Ignored;
            }
            let event = if positioned {
                &*child_event
            } else {
                &*blind.get_or_insert_with(|| child_event.with_coords(None))
            };
            tree.with_widget_mut(child_id, |child, child_id, tree| {
                child.event(tree, child_id, event)
            })
            .unwrap_or(EventResponse::Ignored)
        };
        // The one drawn on top first, and the first the point is on stops the
        // walk, whether or not it took the event: what it covers is not under
        // the point (#636).
        let stopped_at = targets.into_iter().find_map(|(index, positioned)| {
            let response = offer(tree, index, positioned);
            (response != EventResponse::Ignored).then_some((index, response))
        });
        let answered = stopped_at.map_or(EventResponse::Ignored, |(_, response)| response);
        // The point is on a child that answered for it where the child is
        // drawn — not one a press holds, which answers a drag wherever it goes,
        // nor through a point clipped away or covered, which only a press
        // reaches.
        hit.on_a_child = stopped_at.is_some_and(|(index, _)| {
            self.interaction.is_some()
                && !tree.withholding()
                && child_event.coords().is_some_and(|at| {
                    tree.drawn_bounds(children[index])
                        .is_some_and(|drawn| drawn.contains(at.x, at.y))
                })
        });
        // What it covers may still be owed this event: hovered by the last
        // one, or held by the press. It is told what a point clipped away
        // tells — that the pointer is nowhere it can see — so its hover falls,
        // and only the press keeps the position its drag and release need.
        if let Some((top, _)) = stopped_at
            && child_event.coords().is_some()
            && tree.owes_a_child_below(id, top)
        {
            let was = tree.begin_withholding();
            let owed =
                tree.event_targets(id, children, &child_event, None, self.children_sorted_along);
            for (index, positioned) in owed.filter(|&(index, _)| index < top) {
                offer(tree, index, positioned);
            }
            tree.end_withholding(was);
        }
        if let Some(was) = withheld {
            tree.end_withholding(was);
        }

        if !tree.cursor_under_the_point().is_set() {
            tree.point_shows_cursor(cursor_above);
            if hit.on_a_child {
                self.claim_the_cursor(tree, &hit, &local_event);
            }
        }

        // Before anything below can return: a child taking the move must not
        // keep this container from tracking its own hover.
        let inside = self.owe_pointer_move(tree, &hit, &local_event, move_slot);
        self.track_pointer(tree, id, &hit, &local_event, inside, at);

        // After the children, so that a scroller inside this one claims the
        // finger first — and whether or not one of them took the move, because
        // a child taking it is not a *scroller* taking it. Only the second is
        // a reason to leave the gesture alone, and `Tree` is what says which
        // happened.
        if self.watched_content_drag().is_some()
            && let Some(response) = self.claim_the_content_drag(tree, id, &hit, &local_event, at)
        {
            return response;
        }
        if answered == EventResponse::Handled {
            return EventResponse::Handled;
        }

        match self.handle_own_event(tree, id, &hit, event, &local_event, at) {
            EventResponse::Ignored
                if answered == EventResponse::Hit || self.is_hit(id, &hit, &local_event) =>
            {
                EventResponse::Hit
            }
            own => own,
        }
    }

    fn refresh_paint_bounds(&self, tree: &mut Tree, id: WidgetId) {
        let size = tree.cached_size(id).unwrap_or_default();
        self.publish_paint_reach(tree, id, Rect::from_size(size));
    }

    fn placement(&self, tree: &Tree, id: WidgetId) -> Placement {
        let Some(bounds) = tree.get_bounds(id) else {
            return Placement::NONE;
        };
        let placed = self.placed(tree, id, bounds);
        Placement {
            // About the pivot in the container's own box, as flatten turns it.
            own: placed.transform.about(
                placed.pivot,
                Rect::from_size(Size::new(bounds.width, bounds.height)),
            ),
            scroll: placed.scroll,
        }
    }

    fn paint(&self, ctx: &mut PaintContext) {
        let (tree, id) = (ctx.tree(), ctx.id());
        let is_visible = self.visible.get_or(true);
        if !is_visible {
            return;
        }

        // Get bounds from Tree (single source of truth)
        let bounds = tree.get_bounds(id).unwrap_or_default();
        let placed = self.placed(tree, id, bounds);

        // Read inside the scope the framework opened around this call, so a
        // change to any of them repaints this container and nothing else.
        let (
            background,
            corners,
            shadow,
            user_transform,
            pivot,
            border_width,
            border_color,
            gradient,
            backdrop_blur,
            takes_input,
            overflow,
            opacity,
            opacity_mode,
            blur,
        ) = (
            self.animated_background(id),
            self.animated_corners(id),
            self.animated_shadow(id),
            placed.transform,
            placed.pivot,
            self.animated_border_width(id),
            self.animated_border_color(id),
            self.animated_gradient(id),
            self.backdrop_blur.get(),
            self.takes_input.get(),
            self.overflow.get_or(Overflow::Visible),
            self.animated_opacity(id),
            self.opacity_mode_prop().get_or(OpacityMode::Auto),
            self.blur_prop().is_set().then(|| self.animated_blur(id)),
        );
        self.overflow_resolved.set(overflow);

        self.resync_animation_targets(id);

        let (corner_radii, corner_curvature) = (corners.radii, corners.curvature);

        // LOCAL bounds: the origin is this container, the parent already
        // positioned the node.
        let local_bounds = Rect::new(0.0, 0.0, bounds.width, bounds.height);
        ctx.set_bounds(local_bounds);

        // Compose our own transform on top of the position the parent set.
        if !user_transform.is_identity() {
            ctx.apply_transform_with_pivot(user_transform, pivot);
        }
        ctx.set_opacity(opacity);
        ctx.set_opacity_mode(opacity_mode);
        if let Some(blur) = blur {
            ctx.set_blur(blur);
        }

        // Before the decoration: the container paints over its own blurred
        // backdrop, and the effect must read a target that does not yet include
        // this container.
        //
        // One command carries both halves. The renderer filters the surface's
        // own; the compositor's region is read off this same command after
        // flattening, so the two can never disagree about whether the container
        // still wants it — and a blur cached, culled or hidden is carried or
        // dropped by the render tree itself rather than by a registry that has
        // to be told.
        if let Some(blur) = backdrop_blur
            && blur.asks_for_anything()
        {
            ctx.draw_backdrop_blur(
                local_bounds,
                blur.sources,
                blur.radius,
                corner_radii,
                corner_curvature,
            );
        }

        // Beside the blur command and for the same reason: a region the
        // compositor is told about is read off the frame, so a container that
        // stopped painting cannot leave one behind.
        if let Some(takes) = takes_input {
            ctx.declare_input_region(local_bounds, corner_radii, corner_curvature, takes);
        }

        let decoration = Decoration {
            background,
            gradient,
            corner_radii,
            corner_curvature,
            shadow,
            border_width,
            border_color,
        };
        // A container that merges hands its border and shadow to the merged
        // shape.
        let decoration = match self.merge_distance(id) {
            Some(distance) => {
                let (shadows, border) = decoration.for_merged_shape();
                ctx.merge_children(MergeChildren {
                    distance,
                    border,
                    shadows,
                });
                decoration.without_its_own_edge()
            }
            None => decoration,
        };
        // Marked, so that a parent merging its children takes this box into
        // the shape it merges.
        ctx.background(|ctx| self.paint_decoration(ctx, local_bounds, &decoration));

        // An overlay, so it is drawn above the children and the scrollbar, and
        // pushed before the ripples' clip is set, which would cut it to the
        // box it stands outside (#767).
        if let Some(outline) = self.animated_outline(id)
            && let Some((ring, ring_corners)) = outline.ring(local_bounds, corners)
        {
            ctx.draw_overlay_border_frame(
                ring,
                outline.color,
                ring_corners.radii,
                outline.width,
                ring_corners.curvature,
            );
        }

        // Determine if we need to clip children
        let is_scrollable = self.scroll_axis != ScrollAxis::None;

        // A scroller or an `Overflow::Hidden` box cuts its children inside
        // the border its box keeps, so they cannot paint over it.
        if is_scrollable || overflow == Overflow::Hidden {
            let (clip, inner) =
                style::inside_border(local_bounds, corners, self.box_border_width(id));
            ctx.set_children_clip(clip, inner.radii, inner.curvature);
        }

        // Determine the effective cull rect for children.
        // For scrollable containers: viewport mapped to layout space (before scroll transform).
        // For non-scrollable containers: inherited from parent via PaintContext.
        let effective_cull_rect = if is_scrollable {
            Some(Rect::new(
                placed.scroll.0,
                placed.scroll.1,
                local_bounds.width,
                local_bounds.height,
            ))
        } else {
            ctx.cull_rect()
        };

        // Skip painting children when the container has zero area — nothing
        // can be visible and attempting to render (especially text) wastes
        // atlas space and GPU work.
        if bounds.width < 0.5 || bounds.height < 0.5 {
            return;
        }

        let all_children = self.children_source.get();

        paint_children(
            ctx,
            all_children,
            &ChildPaintOptions {
                scroll_offset: placed.scroll,
                cull_rect: effective_cull_rect,
                children_sorted_along: self.children_sorted_along,
                children_reach: tree.children_reach(id),
                // A scroller's cull rect moves under its content, so a
                // partially visible child has to repaint for its own children
                // to be culled against the current rect.
                cache_requires_full_visibility: is_scrollable,
            },
        );

        // Draw scrollbar containers
        if is_scrollable {
            self.paint_scrollbar_containers(ctx);
        }

        // Ripples, oldest first. The state holds how far along each one is;
        // the geometry it resolves against is the container's.
        if let Some(ref ix) = self.interaction
            && let Some(ripple_config) = ix.ripple_config()
            && ix.ripple.iter().any(|r| r.opacity() > 0.0)
        {
            // Clips the ripples without affecting children.
            ctx.set_overlay_clip(local_bounds, corner_radii, corner_curvature);

            // Once for the frame rather than once per disc, and inside the
            // scope the framework opened around this paint: a ripple held past
            // its growth stops animating on purpose so the loop can go quiet —
            // see `Ripple::advance` — so a colour written while the finger is
            // still down would reach nothing at all without the subscription.
            let declared = ripple_config.color.get();

            for ripple in ix.ripple.iter() {
                let opacity = ripple.opacity();
                if opacity <= 0.0 {
                    continue;
                }
                let (center_x, center_y) = ripple.center(bounds.width, bounds.height);
                let radius = ripple.radius(bounds.width, bounds.height);

                let ripple_color =
                    Color::rgba(declared.r, declared.g, declared.b, declared.a * opacity);

                ctx.draw_overlay_circle(center_x, center_y, radius, ripple_color);
            }
        }
    }
}

/// The axis `children` came out ordered along, if any.
///
/// **Ordered** means what the binary search in `paint_children` needs:
/// consecutive children that do not overlap on that axis, so both of the
/// predicates it searches with partition the slice. Anything less and
/// `partition_point` answers about whichever child it happened to probe rather
/// than about the viewport, and a child sitting in plain view is dropped.
///
/// Non-overlap also settles which axis to answer when a layout orders its
/// children along both: a column's children overlap horizontally and a row's
/// overlap vertically, so each rules the other axis out and the answer is the
/// one that narrows.
///
/// Bails on the first pair that overlaps on both, so a layout that stacks its
/// children costs two of them rather than all of them.
fn sorted_axis(tree: &Tree, children: &[WidgetId]) -> Option<Axis> {
    // No children are ordered along nothing in particular, and answering an
    // axis for them would be a claim about nothing.
    if children.is_empty() {
        return None;
    }
    let (mut vertical, mut horizontal) = (true, true);
    let (mut bottom, mut right) = (f32::NEG_INFINITY, f32::NEG_INFINITY);

    for &child in children {
        // A child the tree cannot answer for is a child the search cannot
        // place, and one unplaceable child unpartitions the whole slice.
        let bounds = tree.get_bounds(child)?;
        let (top, next_bottom) = bounds.span(Axis::Vertical);
        let (left, next_right) = bounds.span(Axis::Horizontal);
        vertical &= top >= bottom;
        horizontal &= left >= right;
        if !(vertical || horizontal) {
            return None;
        }
        (bottom, right) = (next_bottom, next_right);
    }

    Some(if vertical {
        Axis::Vertical
    } else {
        Axis::Horizontal
    })
}

/// Declare an animatable property: keep the value's signal, and install
/// whatever motion arrived with it.
///
/// A declaration is the whole property, so the last one wins outright — value
/// *and* motion. Restating a property with a plain value takes its animation
/// away, which is what makes `adopt_declarations_of` unnecessary: there are
/// never two declarations for one property to reconcile, only the one written
/// last.
///
/// The animation is seeded from the signal's value at builder time — see
/// [`install`], which is where that seed and its replacement are argued.
pub(crate) fn declare<A: Default, T: Animatable, M>(
    anims: &mut Option<Box<A>>,
    value: impl IntoAnimated<T, M>,
    slot: impl FnOnce(&mut A) -> &mut Option<AnimationState<T>>,
) -> Prop<T> {
    let (prop, installed) = declared_motion(value);
    match anims.as_deref_mut() {
        Some(anims) => *slot(anims) = installed,
        None if installed.is_some() => *slot(anims.get_or_insert_with(Box::default)) = installed,
        None => {}
    }
    prop
}

/// The same for a `Container`, which keeps a slot per *declaration* rather
/// than a field per property — so a property nobody gave a motion to costs
/// nothing, and one whose motion is taken away leaves nothing behind.
///
/// Reached through `animated_properties::declare`, which is one function per
/// row: the kind and the variant are paired there rather than at the setter.
pub(crate) fn declare_anim<T: Animatable, M>(
    anims: &mut Option<Box<ContainerAnims>>,
    value: impl IntoAnimated<T, M>,
    kind: AnimKind,
    into_slot: fn(AnimationState<T>) -> AnimSlot,
) -> Prop<T> {
    let (prop, installed) = declared_motion(value);
    put(anims, kind, into_slot, installed);
    prop
}

/// The declaration a property keeps, and the animation its motion asks for.
fn declared_motion<T: Animatable, M>(
    value: impl IntoAnimated<T, M>,
) -> (Prop<T>, Option<AnimationState<T>>) {
    let (prop, motion) = value.into_animated().into_parts();
    // Inside the `map`, as it was when the value was a signal: a declaration
    // with no motion — which is almost every one — never reads it at all, and
    // for a reactive property that read is a whole closure evaluation. Writing
    // it as `motion.zip(prop.get_untracked())`, which the optional value
    // invites, would read on every declaration instead.
    let installed = motion.map(|motion| install(declared_seed(&prop), *motion));
    (prop, installed)
}

/// The value an animation is seeded from, which a declaration always has.
///
/// Loud rather than a silently dropped animation, for the reason
/// [`Animated::into_eased`] gives about the mirror case: `into_animated` puts a
/// value into every `Animated` it makes, so an absent one here would mean that
/// stopped being true, and the day it does this has to say so.
fn declared_seed<T: Clone + 'static>(prop: &Prop<T>) -> T {
    prop.get_untracked().expect(
        "an `Animated` always carries a value — it is built by `into_animated`, \
         inside the setter that immediately consumes it",
    )
}

/// The animation a motion asks for, seeded with the value declared beside it.
///
/// That seed is replaced at the first layout by `seed_animations`, which reads
/// the signal rather than this snapshot. Padding and border width used to be
/// the exception, read there only for their subscription — which left them the
/// two properties `is_initial()` was never false for, and so the two the drift
/// check in `resync_animation_targets` could never speak for.
fn install<T: Animatable>(seed: T, motion: Motion<T>) -> AnimationState<T> {
    match motion {
        Motion::Ease {
            transition,
            enter_from,
            exit_to,
        } => AnimationState::new(seed, transition)
            .with_enter_from(enter_from)
            .with_exit_to(exit_to),
        Motion::Play { keyframes } => {
            AnimationState::new(seed, instant_transition()).with_timeline(keyframes)
        }
    }
}

/// Put an animation, or the absence of one, where the property keeps it.
///
/// Nothing into a container that has no animation box is the overwhelmingly
/// common case — every plain `background(RED)` — so it must not be the thing
/// that allocates one.
fn put<T: Animatable>(
    anims: &mut Option<Box<ContainerAnims>>,
    kind: AnimKind,
    into_slot: fn(AnimationState<T>) -> AnimSlot,
    installed: Option<AnimationState<T>>,
) {
    match (anims.as_deref_mut(), installed) {
        (Some(anims), Some(anim)) => anims.set(into_slot(anim)),
        (Some(anims), None) => anims.clear(kind),
        (None, Some(anim)) => anims.get_or_insert_with(Box::default).set(into_slot(anim)),
        (None, None) => {}
    }
}

/// The same for a width or a height, the one pair whose declared type is not
/// the type it animates — see [`Animated::into_eased`], which is where that
/// narrowing is argued.
///
/// The seed is where the *first frame* starts, so it reads the declared length
/// alone. `update_size_targets` recomputes the target from the measured
/// content at every layout after that, which is why the two formulas differ.
fn declare_size<M>(
    anims: &mut Option<Box<ContainerAnims>>,
    value: impl IntoAnimated<Length, M>,
    kind: AnimKind,
    into_slot: fn(AnimationState<f32>) -> AnimSlot,
) -> Prop<Length> {
    let (prop, ease) = value.into_animated().into_eased();
    // A size declares a `Length` and animates the `f32` inside it, so the enter
    // is narrowed by the same formula as the seed.
    let resolved = |length: Length| length.exact_size().or(length.min()).unwrap_or(0.0);
    let installed = ease.map(|(transition, enter_from, exit_to)| {
        install(
            resolved(declared_seed(&prop)),
            Motion::Ease {
                transition,
                enter_from: enter_from.map(resolved),
                exit_to: exit_to.map(|exit_to| {
                    Box::new(move || resolved(exit_to())) as crate::animation::ExitTo<f32>
                }),
            },
        )
    });
    put(anims, kind, into_slot, installed);
    prop
}

impl Container {
    /// Whether an exit has begun here: removed, and still in the tree.
    pub(super) fn is_leaving(&self) -> bool {
        self.anims
            .as_deref()
            .is_some_and(|declared| declared.slots().any(AnimSlot::is_leaving))
    }
}

pub fn container() -> Container {
    Container::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::{Animate, TimingFunction, Transition};
    use crate::jobs::{self, Job};
    use crate::layout::Constraints;
    use crate::reactive::create_signal;

    /// Regression test for the missed-write race that left popup menus
    /// permanently collapsed: the Animation subscription for an animated
    /// prop is only registered during paint, but the animation target is
    /// placed (set_immediate) during the first layout, long before a heavy
    /// tree finishes its first paint — and a popup is measured before that
    /// again, which places the target without counting as the first layout.
    /// A signal write landing in that window notified nobody and
    /// the animation sat on the stale target forever. The first paint must
    /// detect the drift and request an Animation job so
    /// advance_animations adopts the missed target.
    #[test]
    fn write_between_first_layout_and_first_paint_starts_animation() {
        let open = create_signal(false);
        let widget = container().scale(
            (move || {
                if open.get() {
                    Scale::NONE
                } else {
                    Scale::new(1.0, 0.0)
                }
            })
            .transition(Transition::new(200, TimingFunction::EaseOut)),
        );

        let mut tree = Tree::new();
        let id = tree.register(Box::new(widget));

        // First layout: initializes the animation to the collapsed state
        // via set_immediate. No Animation subscription exists yet.
        tree.layout_widget(id, Constraints::new(0.0, 0.0, 100.0, 100.0));

        // The missed write: no subscriber is registered, so this notifies
        // nobody and pushes no job for the widget.
        open.set(true);

        // Discard anything queued so far so the assertion below only sees
        // jobs produced by the paint.
        let roots: rustc_hash::FxHashSet<WidgetId> = [id].into_iter().collect();
        jobs::distribute_jobs(&tree, &roots);
        jobs::recycle_job_buffer(jobs::drain_surface_jobs(id));
        jobs::recycle_job_buffer(jobs::drain_orphan_jobs());

        // First paint: registers the subscription AND must notice the
        // animation target no longer matches the signal value.
        let mut root_node = crate::renderer::RenderNode::new(id.as_u64());
        tree.paint_widget(id, &mut root_node, 1.0);

        jobs::distribute_jobs(&tree, &roots);
        let drained = jobs::drain_surface_jobs(id);
        assert!(
            drained.contains(&Job {
                widget_id: id,
                job_type: JobType::Animation,
            }),
            "paint must request an Animation job for the missed target change, got {drained:?}"
        );
    }

    /// A content-sized surface is configured from a measure, and a measure
    /// reports animation TARGETS rather than in-flight values — so a growth
    /// animation resizes the surface once instead of once per frame.
    #[test]
    fn a_measure_reads_animation_targets() {
        let height_sig = create_signal(100.0_f32);
        let widget = container().width(50.0).height(
            (move || height_sig.get()).transition(Transition::new(200, TimingFunction::EaseOut)),
        );

        let mut tree = Tree::new();
        let id = tree.register(Box::new(widget));
        // The real flow measures under DIFFERENT constraints than the
        // render layout (loose caps vs the exact surface size), which is
        // what defeats the layout cache for this root. Not for its children,
        // whose constraints come from its box and can coincide.
        let render = Constraints::new(0.0, 0.0, 400.0, 400.0);
        let measure = Constraints::new(0.0, 0.0, 500.0, 500.0);

        // First layout initializes the animation at 100
        tree.layout_widget(id, render);

        // Retarget to 180: the animation starts from ~100
        height_sig.set(180.0);
        let mid = tree.layout_widget(id, render).unwrap();
        assert!(
            mid.height < 180.0,
            "mid-animation layout should not have reached the target yet (got {})",
            mid.height
        );

        let fin = tree.measure_widget(id, measure).unwrap();
        assert_eq!(
            fin.height, 180.0,
            "a measure has to report the animation target"
        );
    }

    /// The Animation subscription must exist from the FIRST LAYOUT, not the
    /// first paint: creation and first layout run in one synchronous block,
    /// so registering there leaves no window for a write to go unnoticed.
    /// A write right after layout — before any paint — must already
    /// schedule an Animation job. Padding is the prop that was never
    /// covered by the paint-time pass alone.
    #[test]
    fn padding_write_after_first_layout_schedules_animation() {
        let pad = create_signal(4.0_f32);
        let widget = container()
            .padding((move || pad.get()).transition(Transition::new(200, TimingFunction::EaseOut)));

        let mut tree = Tree::new();
        let id = tree.register(Box::new(widget));

        tree.layout_widget(id, Constraints::new(0.0, 0.0, 100.0, 100.0));

        // Discard jobs produced so far; only the write below matters.
        let roots: rustc_hash::FxHashSet<WidgetId> = [id].into_iter().collect();
        jobs::distribute_jobs(&tree, &roots);
        jobs::recycle_job_buffer(jobs::drain_surface_jobs(id));
        jobs::recycle_job_buffer(jobs::drain_orphan_jobs());

        pad.set(12.0);

        jobs::distribute_jobs(&tree, &roots);
        let drained = jobs::drain_surface_jobs(id);
        assert!(
            drained.contains(&Job {
                widget_id: id,
                job_type: JobType::Animation,
            }),
            "a write after first layout must schedule an Animation job \
             without waiting for a paint, got {drained:?}"
        );
    }

    /// A layout's own reactive properties must invalidate the container that
    /// runs it. They are read inside `Layout::layout`, which the container
    /// used to call outside any tracking scope: the read registered no
    /// subscriber, so `Flex::spacing(signal)` — and every property of every
    /// user-written `Layout` — silently stopped being reactive.
    #[test]
    fn a_layout_property_invalidates_its_container() {
        let spacing = create_signal(4.0f32);
        let widget = container()
            .layout(crate::layout::Flex::row().spacing(move || spacing.get()))
            .child(container().width(10.0).height(10.0))
            .child(container().width(10.0).height(10.0));

        let mut tree = Tree::new();
        let id = tree.register(Box::new(widget));
        tree.with_widget_mut(id, |w, id, tree| w.register_children(tree, id));
        let size = tree
            .layout_widget(id, Constraints::new(0.0, 0.0, 500.0, 500.0))
            .unwrap();
        assert_eq!(size.width, 24.0, "10 + spacing 4 + 10");

        let roots: rustc_hash::FxHashSet<WidgetId> = [id].into_iter().collect();
        jobs::distribute_jobs(&tree, &roots);
        jobs::recycle_job_buffer(jobs::drain_surface_jobs(id));
        jobs::recycle_job_buffer(jobs::drain_orphan_jobs());

        spacing.set(20.0);

        jobs::distribute_jobs(&tree, &roots);
        let drained = jobs::drain_surface_jobs(id);
        assert!(
            drained.contains(&Job {
                widget_id: id,
                job_type: JobType::Layout,
            }),
            "writing a layout's reactive property must queue a Layout job, got {drained:?}"
        );
    }
}
