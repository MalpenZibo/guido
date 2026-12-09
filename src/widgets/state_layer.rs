//! State layer system for interaction-based style overrides.
//!
//! A state layer redefines properties — background, border, scale and the
//! rest — while the container is in a given state. Every value is a
//! [`Signal`], like the base properties they override: a state layer that
//! could not follow the theme would be a second, quieter styling system.
//!
//! # Example
//! ```no_run
//! # use guido::prelude::*;
//! container()
//!     .background(Color::rgb(0.2, 0.2, 0.3))
//!     .when_hovered(|s| s.lighter(0.1))
//!     .when_pressed(|s| s.darker(0.1).scale(0.98))
//!     .child(text("Interactive button"));
//! ```

use crate::reactive::{IntoSignal, Prop, RwSignal, Signal, create_stored};
use crate::renderer::Shadows;
use crate::transform::{Scale, Translate};
use crate::tree::{Tree, WidgetId};
use crate::widgets::control::Control;
use crate::widgets::{Color, Event, EventResponse};

/// Configuration for ripple effect animation.
#[derive(Clone, Copy)]
pub struct RippleConfig {
    /// Color of the ripple (usually semi-transparent white).
    ///
    /// A signal, as `BorderOverride`'s halves are, so a theme switch reaches the
    /// one colour that animates under a finger. The two speeds beside it stay
    /// plain: nobody themes how fast a ripple expands, and a signal there would
    /// be a guess at a caller that does not exist.
    pub color: Signal<Color>,
    /// Speed multiplier for ripple expansion (higher = faster)
    pub expand_speed: f32,
    /// Speed multiplier for ripple fade out (higher = faster)
    pub fade_speed: f32,
}

impl Default for RippleConfig {
    fn default() -> Self {
        Self {
            color: create_stored(Color::rgba(1.0, 1.0, 1.0, 0.3)),
            expand_speed: 1.0,
            fade_speed: 1.0,
        }
    }
}

impl RippleConfig {
    /// Create a new ripple config with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a ripple config with a custom color.
    pub fn with_color<M>(color: impl IntoSignal<Color, M>) -> Self {
        // The speeds spelled out rather than `..Default::default()`, which now
        // builds a stored signal for the colour and drops it — and a dropped
        // `Signal` frees nothing, since the slot lives as long as its owner.
        Self {
            color: color.into_signal(),
            expand_speed: 1.0,
            fade_speed: 1.0,
        }
    }
}

/// When a state layer applies.
///
/// The first three are noticed by the container itself — the pointer is inside
/// it, the pointer is down on it, the focus is somewhere below it. The fifth
/// is a condition the app already holds: "the last submit failed", "this row
/// is selected". Nothing has to propagate for that one, so it needs no
/// mechanism beyond reading the signal where the style is resolved.
///
/// [`Disabled`](Self::Disabled) is the one that propagates: it is declared
/// with [`enabled`](crate::widgets::Container::enabled) on a container and
/// answered by every widget below it, which is what a bare `When(busy)` cannot
/// promise across two widgets in two files.
#[derive(Clone, Copy)]
pub enum StateWhen {
    /// The pointer is inside the container's shape, or on a child of it that
    /// takes the pointer, wherever that child is drawn.
    Hovered,
    /// The pointer is down on the container.
    Pressed,
    /// The container, or anything below it, holds the keyboard focus.
    Focused,
    /// The control, or something above it, was declared not enabled.
    Disabled,
    /// A condition the app owns.
    When(Signal<bool>),
}

/// How to override the background color in a state.
#[derive(Clone, Copy)]
pub enum BackgroundOverride {
    /// Use an explicit color
    Exact(Signal<Color>),
    /// Lighten the base background by amount (0.0-1.0)
    Lighter(Signal<f32>),
    /// Darken the base background by amount (0.0-1.0)
    Darker(Signal<f32>),
}

/// A border an active state draws instead of the declared one.
///
/// Named rather than a tuple, as [`BackgroundOverride`] is, and one value rather
/// than two fields so that half a border cannot be built even by hand.
#[derive(Clone, Copy)]
pub struct BorderOverride {
    pub width: Signal<f32>,
    pub color: Signal<Color>,
}

/// An outline an active state draws instead of the declared one: all three
/// halves, as [`BorderOverride`] holds both of a border's.
#[derive(Clone, Copy)]
pub struct OutlineOverride {
    pub width: Signal<f32>,
    pub color: Signal<Color>,
    pub offset: Signal<f32>,
}

/// Style overrides to apply during a specific interaction state.
///
/// All fields are optional — `None` means use the base value from the
/// container — and all of them hold signals, so an override tracks whatever it
/// was given just as the base property does.
///
/// A ripple says a press activated something, so only a pressed layer can
/// declare one; in any other layer there is no `ripple` to call:
///
/// ```compile_fail,E0599
/// # use guido::prelude::*;
/// container().on_click(|| {}).when_hovered(|s| s.ripple());
/// ```
#[derive(Clone, Default)]
pub struct StateStyle<L = AnyLayer> {
    /// Background color override
    pub background: Option<BackgroundOverride>,
    /// Border override — both halves or neither. A width with no colour and a
    /// colour with no width are the same thing, which is no border, so the pair
    /// is one field rather than two that could disagree.
    pub border: Option<BorderOverride>,
    /// Outline override — all three halves or none, for the border's reason.
    pub outline: Option<OutlineOverride>,
    /// Corner radius override
    pub corners: Prop<crate::widgets::Corners>,
    /// Displacement override
    pub translate: Prop<Translate>,
    /// Rotation override, in degrees
    pub rotate: Prop<f32>,
    /// Scale override (e.g., the shrink on press)
    pub scale: Prop<Scale>,
    /// Shadow override. Behind a box, because a `Shadows` is four shadows
    /// wide and every state layer would otherwise carry them, declared or not.
    pub shadow: Option<Box<Prop<Shadows>>>,
    /// Background alpha override, applied after the background override
    pub background_alpha: Prop<f32>,
    /// Opacity override — the container's own subtree opacity
    pub opacity: Prop<f32>,
    /// The ripple a pressed layer plays: set only through `ripple` and its
    /// siblings, which only [`StateStyle<PressedLayer>`] has.
    pub(crate) ripple: Option<RippleConfig>,
    layer: std::marker::PhantomData<L>,
}

/// The layer a [`StateStyle`] is written for when it is not the pressed one:
/// hovered, focused, disabled, or a condition the app owns.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnyLayer;

/// The layer [`when_pressed`](Stateful::when_pressed) writes, which alone can
/// declare a ripple.
#[derive(Clone, Copy, Debug, Default)]
pub struct PressedLayer;

/// A pressed layer is stored beside the others, which is where its ripple is
/// read from.
impl From<StateStyle<PressedLayer>> for StateStyle {
    fn from(p: StateStyle<PressedLayer>) -> Self {
        Self {
            background: p.background,
            border: p.border,
            outline: p.outline,
            corners: p.corners,
            translate: p.translate,
            rotate: p.rotate,
            scale: p.scale,
            shadow: p.shadow,
            background_alpha: p.background_alpha,
            opacity: p.opacity,
            ripple: p.ripple,
            layer: std::marker::PhantomData,
        }
    }
}

/// Which transform components a set of state layers between them override.
///
/// Three answers and not one, because `animated_transform` resolves each
/// component separately and a single "some layer moves something" would light
/// all three — so `when_pressed(|s| s.scale(0.98))`, the commonest state layer
/// there is, would pay two state-layer walks per paint and per coalesced
/// pointer move for components nothing declares.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Moves {
    pub(crate) translate: bool,
    pub(crate) rotate: bool,
    pub(crate) scale: bool,
}

impl Moves {
    /// Whether anything moves at all — the early-out a plain layout box takes,
    /// and most containers are one.
    pub(crate) fn any(&self) -> bool {
        self.translate || self.rotate || self.scale
    }

    pub(crate) fn merge(&mut self, other: Moves) {
        self.translate |= other.translate;
        self.rotate |= other.rotate;
        self.scale |= other.scale;
    }
}

impl<L: Default> StateStyle<L> {
    /// Whether this layer moves, turns or resizes what it styles.
    ///
    /// Lives here, beside the fields, because that is where it stays true: a
    /// component added to `StateStyle` is added a few lines above this, and a
    /// caller that cached the answer somewhere else would go quietly stale.
    /// `Container` gates its identity fast path on it — see
    /// `InteractionState::declares_transform`.
    pub(crate) fn moves_anything(&self) -> Moves {
        Moves {
            translate: self.translate.is_set(),
            rotate: self.rotate.is_set(),
            scale: self.scale.is_set(),
        }
    }

    /// Create a new empty state style.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set an explicit background color for this state.
    ///
    /// A value, and nothing about time. The motion belongs to the property,
    /// declared once beside its base value, and a state layer *overrides* a
    /// property somebody else owns — so a hover already eases under whatever
    /// the base declared:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # let base = Color::rgb(0.2, 0.2, 0.3);
    /// # const HOT: Color = Color::rgb(0.9, 0.3, 0.2);
    /// container()
    ///     .background(base.transition(200.0))   // the property eases
    ///     .when_hovered(|s| s.background(HOT)); // the override supplies the value
    /// ```
    ///
    /// Declaring a timing here is a compile error rather than a value quietly
    /// ignored, which is the whole reason [`Animated`](crate::animation::Animated)
    /// is not an [`IntoSignal`]:
    ///
    /// ```compile_fail
    /// use guido::prelude::*;
    ///
    /// const HOT: Color = Color::rgb(0.9, 0.3, 0.2);
    /// let _ = container()
    ///     .background(Color::BLACK)
    ///     .when_hovered(|s| s.background(HOT.transition(900.0)));
    /// ```
    pub fn background<M>(mut self, color: impl IntoSignal<Color, M>) -> Self {
        self.background = Some(BackgroundOverride::Exact(color.into_signal()));
        self
    }

    /// Lighten the base background by amount (0.0-1.0).
    ///
    /// This computes a lighter color from the container's base background
    /// by blending toward white.
    ///
    /// # Example
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .background(Color::rgb(0.2, 0.2, 0.3))
    ///     .when_hovered(|s| s.lighter(0.1)); // 10% lighter on hover
    /// ```
    pub fn lighter<M>(mut self, amount: impl IntoSignal<f32, M>) -> Self {
        self.background = Some(BackgroundOverride::Lighter(amount.into_signal()));
        self
    }

    /// Darken the base background by amount (0.0-1.0).
    ///
    /// # Example
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .background(Color::rgb(0.2, 0.2, 0.3))
    ///     .when_pressed(|s| s.darker(0.1)); // 10% darker on press
    /// ```
    pub fn darker<M>(mut self, amount: impl IntoSignal<f32, M>) -> Self {
        self.background = Some(BackgroundOverride::Darker(amount.into_signal()));
        self
    }

    /// Override the border while this state is active.
    ///
    /// Both halves, as on the container — see
    /// [`Container::border`](crate::widgets::Container::border) for why there is
    /// no way to say half of one.
    pub fn border<M1, M2>(
        mut self,
        width: impl IntoSignal<f32, M1>,
        color: impl IntoSignal<Color, M2>,
    ) -> Self {
        self.border = Some(BorderOverride {
            width: width.into_signal(),
            color: color.into_signal(),
        });
        self
    }

    /// Override the outline while this state is active — the ring a focus or
    /// hover shows, which takes no room, so the content stays where it is:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// # struct Theme { accent: Color }
    /// # let theme = Theme { accent: Color::rgb(0.4, 0.6, 1.0) };
    /// container()
    ///     .outline(2.0, Color::TRANSPARENT, 2.0)
    ///     .when_focused(|s| s.outline(2.0, theme.accent, 2.0));
    /// ```
    ///
    /// All three halves, as on the container — see
    /// [`Container::outline`](crate::widgets::Container::outline).
    pub fn outline<M1, M2, M3>(
        mut self,
        width: impl IntoSignal<f32, M1>,
        color: impl IntoSignal<Color, M2>,
        offset: impl IntoSignal<f32, M3>,
    ) -> Self {
        self.outline = Some(OutlineOverride {
            width: width.into_signal(),
            color: color.into_signal(),
            offset: offset.into_signal(),
        });
        self
    }

    /// The corner shape while this state is active.
    ///
    /// It replaces the whole shape, as the border override replaces the whole
    /// border: a bare size means *rounded* at that size, so a squircle that
    /// wants to grow on hover has to say so —
    /// `when_hovered(|s| s.corners(Corners::squircle(20.0)))`. Radius and
    /// curvature are one value precisely because half a corner is not a
    /// corner.
    pub fn corners<M>(mut self, corners: impl IntoSignal<crate::widgets::Corners, M>) -> Self {
        self.corners = corners.into_prop();
        self
    }

    /// Displace the container while it is in this state.
    pub fn translate<M>(mut self, translate: impl IntoSignal<Translate, M>) -> Self {
        self.translate = translate.into_prop();
        self
    }

    /// Turn the container while it is in this state, in degrees.
    pub fn rotate<M>(mut self, degrees: impl IntoSignal<f32, M>) -> Self {
        self.rotate = degrees.into_prop();
        self
    }

    /// Resize the container while it is in this state.
    ///
    /// The press effect, most of the time:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// container().when_pressed(|s| s.scale(0.98));
    /// ```
    pub fn scale<M>(mut self, factor: impl IntoSignal<Scale, M>) -> Self {
        self.scale = factor.into_prop();
        self
    }

    /// Set the shadow for this state.
    ///
    /// ```
    /// use guido::prelude::*;
    ///
    /// const LIFTED: Shadow = Shadow::new((0.0, 8.0), 16.0, 0.0, Color::BLACK);
    /// let _ = container()
    ///     .shadow(Shadow::none().transition(120.0))
    ///     .when_hovered(|s| s.shadow(LIFTED));
    /// ```
    ///
    /// A value, never a motion: the timing belongs to the declaration this
    /// overrides, so a transition here does not compile rather than being
    /// quietly ignored.
    ///
    /// ```compile_fail
    /// use guido::prelude::*;
    ///
    /// const LIFTED: Shadow = Shadow::new((0.0, 8.0), 16.0, 0.0, Color::BLACK);
    /// let _ = container()
    ///     .shadow(Shadow::none())
    ///     .when_hovered(|s| s.shadow(LIFTED.transition(80.0)));
    /// ```
    pub fn shadow<M>(mut self, shadow: impl IntoSignal<Shadows, M>) -> Self {
        self.shadow = Some(Box::new(shadow.into_prop()));
        self
    }

    /// Override the alpha of the background, and of nothing else.
    ///
    /// Applied after any background color override (lighter/darker/exact).
    /// Useful for making semi-transparent elements more visible on hover.
    /// What is drawn inside the container keeps its own colours — to fade the
    /// whole control, use [`opacity`](Self::opacity).
    ///
    /// # Example
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .background(Color::rgba(1.0, 0.5, 0.0, 0.4))
    ///     .when_hovered(|s| s.lighter(0.1).background_alpha(0.7)); // boost alpha on hover
    /// ```
    pub fn background_alpha<M>(mut self, alpha: impl IntoSignal<f32, M>) -> Self {
        self.background_alpha = alpha.into_prop();
        self
    }

    /// Fade the whole container — its background, its border and everything
    /// inside it — while this state is active.
    ///
    /// It overrides the container's own
    /// [`opacity`](crate::widgets::Container::opacity), faded by the declared
    /// [`opacity_mode`](crate::widgets::Container::opacity_mode), and moves by
    /// the transition declared there:
    ///
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .opacity(1.0.transition(150.0))
    ///     .when_disabled(|s| s.opacity(0.4))
    ///     .child(text("Power off"));
    /// ```
    pub fn opacity<M>(mut self, opacity: impl IntoSignal<f32, M>) -> Self {
        self.opacity = opacity.into_prop();
        self
    }
}

impl StateStyle<PressedLayer> {
    /// Enable ripple effect with default settings.
    ///
    /// The ripple expands from the click point and fades out when released.
    ///
    /// # Example
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .when_pressed(|s| s.ripple())
    ///     .child(text("Click for ripple"));
    /// ```
    pub fn ripple(mut self) -> Self {
        self.ripple = Some(RippleConfig::default());
        self
    }

    /// Enable ripple effect with a custom color.
    ///
    /// # Example
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .when_pressed(|s| s.ripple_with_color(Color::rgba(1.0, 0.5, 0.0, 0.3)))
    ///     .child(text("Orange ripple"));
    /// ```
    pub fn ripple_with_color<M>(mut self, color: impl IntoSignal<Color, M>) -> Self {
        self.ripple = Some(RippleConfig::with_color(color));
        self
    }

    /// Enable ripple effect with custom configuration.
    ///
    /// # Example
    /// ```no_run
    /// # use guido::prelude::*;
    /// container()
    ///     .when_pressed(|s| s.ripple_config(RippleConfig {
    ///         expand_speed: 0.6,
    ///         fade_speed: 2.0,
    ///         ..RippleConfig::with_color(Color::rgba(0.0, 0.0, 0.0, 0.2))
    ///     }))
    ///     .child(text("Slow to spread, quick to leave"));
    /// ```
    pub fn ripple_config(mut self, config: RippleConfig) -> Self {
        self.ripple = Some(config);
        self
    }
}

/// Resolve a background override to an actual color.
///
/// Reads the override's signal, so the caller's tracking scope subscribes to
/// it — the same contract the base property has.
pub fn resolve_background(base: Color, override_: &BackgroundOverride) -> Color {
    match override_ {
        BackgroundOverride::Exact(color) => color.get(),
        BackgroundOverride::Lighter(amount) => base.lighter(amount.get()),
        BackgroundOverride::Darker(amount) => base.darker(amount.get()),
    }
}

/// Whether a state override applies to a widget that answers its states from
/// its control: a text, an image, a field. Reading the answer is what
/// subscribes the widget to its control, so it is asked only for a state the
/// widget declares.
///
/// `own_hover` is the widget's own answer for the pointer, used when no
/// control encloses it — a text or an image keeps one only once it declares a
/// pointer state (see [`notice_own_hover`]), and a field always tracks it.
pub(crate) fn state_is_active(
    id: WidgetId,
    control: Option<&Control>,
    when: &StateWhen,
    own_hover: Option<RwSignal<bool>>,
) -> bool {
    match (when, control) {
        (StateWhen::When(condition), _) => condition.get(),
        // Inside a unit, every state is that unit's answer, whatever the
        // state is — the whole point of `Control`.
        (_, Some(control)) => control.is_active(when),
        // No control above: the widget is its own unit. It can notice the
        // pointer over its own bounds, and it can hold the focus — but it is
        // not pressed, because being pressed means being activated and a unit
        // of one has nothing to activate, and it is not disabled, because
        // nothing above it declared `enabled`.
        (StateWhen::Hovered, None) => own_hover.is_some_and(|h| h.get()),
        (StateWhen::Focused, None) => crate::reactive::focus::focus_path().contains(id),
        (StateWhen::Pressed | StateWhen::Disabled, None) => false,
    }
}

/// Notice the pointer over a leaf, but only one that is its own interaction
/// unit. Inside a control it is the control that tracks, and asking twice
/// would light the leaf on its own pixels rather than on the button it
/// belongs to.
pub(crate) fn notice_own_hover(
    own_hover: Option<RwSignal<bool>>,
    tree: &Tree,
    id: WidgetId,
    event: &Event,
) -> EventResponse {
    let Some(hover) = own_hover else {
        return EventResponse::Ignored;
    };
    if tree.nearest_control(id).is_some() {
        return EventResponse::Ignored;
    }

    let inside = match event {
        // A pointer with no position is over nothing — the same answer a
        // `MouseLeave` gives, and `contains_at` is where that is decided.
        Event::MouseMove { at, .. } | Event::MouseEnter { at } => tree
            .get_bounds(id)
            .is_some_and(|bounds| bounds.contains_at(*at)),
        Event::MouseLeave => false,
        _ => return EventResponse::Ignored,
    };
    // Written only on a change: an unchanged pointer move must not wake
    // every subscriber.
    if hover.get_untracked() != inside {
        hover.set(inside);
    }
    // Never handled: noticing the pointer is not consuming it.
    EventResponse::Ignored
}

/// Declaring how a widget looks while its control is in a state.
///
/// The unit that holds the state is the widget's
/// [`Control`] — the nearest enclosing container
/// marked as one — so a button's label reacts to the button being hovered, and
/// a form label reacts to the focus of the input beside it. A widget with no
/// control above it is its own unit, and notices the pointer over its own
/// bounds.
///
/// The closure receives the same partial style the widget itself is built
/// with, because an override *is* another partial style:
///
/// ```no_run
/// # use guido::prelude::*;
/// # struct Theme { weak: Color, strong: Color }
/// # let theme = Theme { weak: Color::rgb(0.6, 0.6, 0.6), strong: Color::WHITE };
/// text("Save").color(theme.weak).when_hovered(|s| s.color(theme.strong));
/// ```
///
/// Layers resolve in reverse declaration order, per property, exactly as a
/// container's do.
pub trait Stateful: Sized {
    /// The partial style an override is written in.
    type Style: Default;

    /// The partial style a pressed layer is written in: [`Style`](Self::Style),
    /// and what only a press can mean — a container's ripple. A widget with
    /// nothing of the kind writes its pressed layer in its `Style`.
    type PressedStyle: Default + Into<Self::Style>;

    #[doc(hidden)]
    fn push_state_style(&mut self, when: StateWhen, style: Self::Style);

    /// While the pointer is inside the control.
    ///
    /// A style that changes the widget's size, such as a text's `font_size`,
    /// moves its edge, and under a pointer resting near that edge it
    /// flickers: once a frame has drawn it hovered and smaller,
    /// the hover is worked out again where the pointer rests (#842), the
    /// pointer is outside, the widget goes back to its size, and the pointer is
    /// inside again, every frame for as long as it rests there. A CSS `:hover`
    /// that resizes its element does the same.
    ///
    /// A style that draws the widget elsewhere — `translate`, `scale` — moves
    /// nothing, and does not flicker. But the hover is still worked out where
    /// the widget is drawn: a layout elsewhere on the surface, after which it
    /// is worked out again, can find a pointer resting in the strip a lift
    /// uncovered outside the lifted widget, and the next can find it inside.
    fn when_hovered(mut self, f: impl FnOnce(Self::Style) -> Self::Style) -> Self {
        self.push_state_style(StateWhen::Hovered, f(Self::Style::default()));
        self
    }

    /// While the pointer is down on the control.
    ///
    /// A widget with no control above it is never pressed: being pressed means
    /// being activated, and a widget that is its own unit has nothing to
    /// activate.
    fn when_pressed(mut self, f: impl FnOnce(Self::PressedStyle) -> Self::PressedStyle) -> Self {
        self.push_state_style(StateWhen::Pressed, f(Self::PressedStyle::default()).into());
        self
    }

    /// While the keyboard focus is inside the control.
    ///
    /// This is the one the direction of the old mechanism could not express:
    /// the focus is in a *sibling*, and both belong to the same control.
    fn when_focused(mut self, f: impl FnOnce(Self::Style) -> Self::Style) -> Self {
        self.push_state_style(StateWhen::Focused, f(Self::Style::default()));
        self
    }

    /// While the control refuses input.
    ///
    /// The look declared beside the behaviour:
    /// [`enabled`](crate::widgets::Container::enabled) is what stops the
    /// events, and this is what says so — so a greyed field and a dead one
    /// cannot come apart, and `Disabled` means the same thing in every file.
    ///
    /// It reads the *effective* answer, ancestors folded in, so a label inside
    /// a disabled form greys with the form without being told twice.
    fn when_disabled(mut self, f: impl FnOnce(Self::Style) -> Self::Style) -> Self {
        self.push_state_style(StateWhen::Disabled, f(Self::Style::default()));
        self
    }

    /// While `condition` holds — a state the app owns, needing no control at
    /// all, since the signal is one the caller already has.
    fn state<M>(
        mut self,
        condition: impl IntoSignal<bool, M>,
        f: impl FnOnce(Self::Style) -> Self::Style,
    ) -> Self {
        self.push_state_style(
            StateWhen::When(condition.into_signal()),
            f(Self::Style::default()),
        );
        self
    }
}
