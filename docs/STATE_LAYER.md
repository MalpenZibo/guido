# State Layer API

The state layer system provides declarative style overrides based on widget interaction state (hover, pressed, focused). This enables rich visual feedback without manual signal management.

## Overview

State layers allow containers to define how they should look when:
- **Hovered**: Mouse cursor is over the widget
- **Pressed**: Mouse button is held down on the widget
- **Focused**: Any child widget has keyboard focus (e.g., text input)
- **Disabled**: the control, or something above it, was declared `enabled(false)`
- **A condition the app owns**: `state(condition, |s| ...)` — the last submit failed, this row is selected

Style changes are defined declaratively using builder methods, and the framework handles all state transitions, animations, and rendering automatically.

Every value inside a state layer is a signal, exactly like the base property it covers, so a state override follows a theme instead of taking a snapshot of it.

## Basic Usage

```rust
use guido::prelude::*;

container()
    .background(Color::rgb(0.2, 0.2, 0.3))
    .corners(8.0)
    .when_hovered(|s| s.lighter(0.1))      // Lighten on hover
    .when_pressed(|s| s.ripple())         // Ripple on press
    .on_click(|| println!("clicked"))      // ...which only a press taken plays
    .child(text("Click me"))
```

### Focused State for Input Containers

The `when_focused` is applied when any child widget has keyboard focus. This is particularly useful for styling input containers:

```rust
container()
    .border(1.0, Color::rgb(0.3, 0.3, 0.4))
    .corners(6.0)
    .outline(2.0, Color::TRANSPARENT, 2.0)
    .when_focused(|s| s.outline(2.0, Color::rgb(0.4, 0.8, 1.0), 2.0))  // Ring when focused
    .child(text_input(value))
```

The ring is an outline rather than a thicker border because a border takes room:
widening it on focus would move the field inside it by the difference, where an
outline is drawn outside the box and moves nothing.

The declaration carries a second meaning, and it is load-bearing rather than
decorative. `dispatch_events` takes the focus off a `MouseDown` that came back
`Ignored` from the root the focus path ends at — a press nobody claimed is a
press on nothing. A container declaring `when_focused` while that focus is
inside it therefore keeps the focus against a press inside itself
(`handle_own_event`), so the padding and the border of the box above belong to
the field it draws rather than blurring it.

It keeps the focus without consuming the press: the box says so on the tree's
per-event channel rather than by returning `Handled`, so an outer clickable row
still receives the press and fires. The two used to share `Handled`, which made
the row work or not depending on where the keyboard was (#308).

The coupling is deliberate and is the whole of the mechanism: there is no
separate `.keeps_focus()`, and the box that lights up for a focus is the box
that holds on to it.

### App-Declared States

The first three states are noticed by the container. The fourth is a condition the app already holds, so it needs no propagation — the container just reads the signal:

```rust
let wrong_password = create_signal(false);

container()
    .border(1.0, theme.line)
    .state(wrong_password, |s| s.border(1.0, theme.error))
    .child(password_input(password))
```

The same signal can be read anywhere else that needs it, independently. That is why there is one generic `state` rather than a named method per case.

### Disabled

`when_disabled` is the one state that is *declared* rather than noticed:
`Container::enabled` stops every event at that container, and the layer reads
the same declaration, so the look and the behaviour cannot come apart. The rule
is that disabling propagates down and a descendant cannot undo it. What that
means for a caller is in
[the book](../book/src/interactivity/disabled.md); what it costs is here.

The question has to be answerable **with no tree in hand** — a container
resolves the text colour it publishes below it from inside a `create_derived`
closure — so ancestry cannot be walked where the question is asked. It is walked
once instead, at `register_children`, and left behind as a signal on the
`Control`:

- `InteractionState::declared_enabled` is what this container said. It gates
  events, and only it: dispatch is one recursive walk, so a container returning
  before it asks its children *is* the propagation, and folding there would ask
  the same ancestors twice.
- `InteractionState::enabled` is that folded with the enclosing control's, which
  is what a style resolves against. `Container::fold_enabled` builds it, and
  because registration is top-down the parent's fold has already happened — so
  one `&&` per nested declaration is the whole chain.

Declaring `enabled` therefore makes a container an interaction unit, because a
unit is what a descendant asks. A container that declares nothing keeps `None`
and allocates no signal, and `Prop::get_or` on a `Prop::Unset` reads nothing,
so every container that does not use this pays two branches.

Context is not an alternative: `reactive::context` is scoped to the reactive
owner — the application, a surface, a popup, a row of a dynamic list — and a
container is none of those, so it cannot carry a value scoped to a subtree.

`Control::is_hovered`, `is_pressed` and `has_focus` are all gated on the answer:
a disabled unit is under no pointer and is not where the keyboard is aimed, so
its `when_focused` ring goes with the rest of it. Keeping the ring while
refusing the keys is a *different* concept and has its own setter —
`TextInput::readonly` — which is why this one does not have to compromise. Every
toolkit keeps the two apart for that reason: `readonly` beside `disabled` on the
web, `setReadOnly` beside `setEnabled` in Qt, `readOnly` beside `enabled` in
Flutter.

One asymmetry worth not rediscovering: `InteractionState::is_hovered` is the
*raw* flag, untracked and ungated, unlike the `Control` method of the same name.
Event handling may use it because it never reaches a disabled container.

## Interaction Units

When a text declares a hover style, hover *of what*? Not its own glyphs — a
button's label has to light up while the pointer is on the button's padding.
Not any ancestor either — a label inside one button must stay dark while the
pointer is over a sibling button in the same row.

The unit that holds the state is the nearest enclosing **control**:

```rust
container().control()
    .child(text("Password").when_focused(|s| s.color(theme.accent)))
    .child(password_input(password))
```

Everything inside asks the same question — *is my control in this state?* —
whatever the state is. Direction stops being part of the mechanism and becomes
only how the control notices: the pointer is inside its bounds or on a control
inside it, the focus is inside its subtree. Which is what makes the case above
work at all — the focus is in a *sibling*, and both belong to the same unit.

`control()` is rarely written by hand. Anything the pointer can act on is a
unit by necessity, so `on_click`, `on_hover`, `on_scroll`, `scroll`,
`enabled` and a declared state layer all imply it. Write it where the boundary is real but
nothing else announces it — a field's label and input, a row whose highlight
belongs to the row.

Leaves declare states with `when_hovered`, `when_pressed`, `when_focused`,
`when_disabled` and `state`, from the `Stateful` trait. The closure receives the same partial style
the widget itself is built with, because an override *is* another partial
style:

```rust
text("Save").color(theme.weak).when_hovered(|s| s.color(theme.strong))
```

A text, a field and an image are the leaves that take them. An image's
override is its `tint`, so an icon follows the control it is in as the label beside it does:

```rust
image("./power.svg").tint(theme.weak).when_disabled(|s| s.tint(theme.dim))
```

### Nesting scopes resolution, not state

Every control notices its own state independently: a list row is hovered
because the pointer is inside the row, or on a button nested in it — even one
drawn hanging past the row's edge (#1002). What the nested control changes is
only *who a descendant asks* — the label inside the button asks the button, not
the row.

### With no control above

The widget is its own unit and notices the pointer over its own bounds. It is
never *pressed*, though: being pressed means being activated, and a widget that
is its own unit has nothing to activate.

## Precedence: last declared wins

Layers are resolved in reverse declaration order, per property. Writing the error after the focus is what makes an error outrank a focus ring on a field that holds the focus essentially always:

```rust
container()
    .border(1.0, theme.line)
    .outline(2.0, Color::TRANSPARENT, 2.0)
    .when_focused(|s| s.outline(2.0, theme.accent, 2.0))
    .state(wrong_password, |s| s.outline(2.0, theme.error, 2.0))  // wins while it holds
```

A layer that says nothing about a property is passed over rather than ending the search, so a pressed layer that only scales still lets the hover's background through.

So is a layer whose value is not a number. A property computed from a division that met a zero for one frame is passed over exactly as a layer that says nothing about it is, and what it falls through to is the value underneath: the next layer that has one, or the base. The base is resolved the same way, so whatever comes out of the walk is a number whatever the application computed. The same holds for a text's overrides — `when_hovered(|s| s.font_size(..))` on a label falls through to the `font_size` the label declares, not to the default.

Note that a layer *replaces* the base value rather than ranking against it. A property that already carries a meaning of its own belongs in a layer with a condition, not in the base.

## State Style Methods

### Background Color

```rust
// Explicit color
.when_hovered(|s| s.background(Color::rgb(0.4, 0.6, 0.9)))

// Relative to base color
.when_hovered(|s| s.lighter(0.1))   // 10% lighter
.when_pressed(|s| s.darker(0.1))  // 10% darker
```

On a container with a gradient, `lighter`, `darker` and `background_alpha` apply to both
of its ends, and an explicit `background` replaces the gradient while the state
is active.

### Border

```rust
// Change border on hover
.border(1.0, Color::rgb(0.3, 0.3, 0.4))
.when_hovered(|s| s.border(1.0, Color::rgb(0.5, 0.5, 0.6)))
.when_pressed(|s| s.border(1.0, Color::rgb(0.7, 0.7, 0.8)))
.when_hovered(|s| s.border(1.0, Color::WHITE))   // both halves, always
```

A border takes room inside the box, so a layer that changes its *width* relays
the container out and moves its content by the difference. A colour change
moves nothing.

### Outline

```rust
// A ring outside the box, 2 out from its edge, on focus
.outline(2.0, Color::TRANSPARENT, 2.0)
.when_focused(|s| s.outline(2.0, Color::rgb(0.4, 0.8, 1.0), 2.0))
.when_hovered(|s| s.outline(1.0, Color::rgb(0.5, 0.5, 0.6), 2.0))   // all three halves, always
```

An outline takes no room and never reaches layout, so a layer that shows,
thickens or moves it only repaints: the ring for a hover or a focus.

### Opacity

```rust
// The whole control at 40% while it is disabled, eased both ways
.opacity(1.0.transition(150.0))
.when_disabled(|s| s.opacity(0.4))
```

`opacity` overrides the container's own `opacity` — the whole subtree, by the
declared `opacity_mode` — and the transition declared on `opacity` carries it.
`background_alpha` touches only the background.

### Transform

```rust
// Scale down on press for tactile feedback
.when_pressed(|s| s.scale(0.98))

// Combine with other effects
.when_pressed(|s| s.darker(0.1).scale(0.98))
```

### Corner Radius

```rust
.corners(8.0)
.when_hovered(|s| s.corners(12.0))
```

### Shadow

```rust
.shadow(Shadow::simple((0.0, 2.0), 4.0, Color::rgba(0.0, 0.0, 0.0, 0.16)))
.when_hovered(|s| s.shadow(Shadow::simple((0.0, 4.0), 8.0, Color::rgba(0.0, 0.0, 0.0, 0.2))))
.when_pressed(|s| s.shadow(Shadow::simple((0.0, 1.0), 3.0, Color::rgba(0.0, 0.0, 0.0, 0.12))))
```

## Ripple Effects

Ripple effects provide Material Design-style touch feedback. The disc appears at
the click point already at about a third of its final size and spreads from
there — or, for a press on a child hanging outside the container, from the
nearest point of the container's edge, since the disc is clipped to its shape;
a release **completes** the expansion while fading the disc out, and the
pointer leaving without a release fades it quickly without completing anything.

The radius never goes backwards, a short press does not truncate the growth, and
the disc always finishes appearing before it starts to leave — those three are
the whole feel of the effect. Its final size comes from the container rather
than the contact point, so every ripple on a button is the same size. Each press
is its own ripple and they overlap; up to four are alive at a time.

A ripple says the press activated something, so it starts only where the press
is taken: the container has `on_click`, `on_double_click`, `on_mouse_down` or
`on_mouse_up`, or its owner took the press for it, as a scroller does for its
scrollbar's handle. Anywhere else the press goes on to the ancestors (#991). And
only a pressed layer can declare one: `Stateful::when_pressed` hands its
closure the widget's `PressedStyle`, which for a container is
`StateStyle<PressedLayer>`, the one `StateStyle` with `ripple`.

### Default Ripple

```rust
.when_pressed(|s| s.ripple())
```

### Colored Ripple

```rust
.when_pressed(|s| s.ripple_with_color(Color::rgba(1.0, 0.8, 0.0, 0.4)))
```

### Ripple with Other Effects

```rust
.when_pressed(|s| s.ripple().scale(0.98))
```

## Animations

The motion belongs to the *property*, declared once beside its base value. A
state layer supplies a value for a property somebody else owns, so it carries no
timing of its own — and a hover eases under whatever the base declared:

```rust
container()
    .background(Color::rgb(0.3, 0.6, 0.4).transition(200.0))
    .when_hovered(|s| s.lighter(0.15))
    .when_pressed(|s| s.darker(0.1))
```

Declaring a timing on the override is a compile error rather than a value
quietly ignored, because [`Animated`] is deliberately not an [`IntoSignal`]:

```rust
// does not compile
.when_hovered(|s| s.background(HOT.transition(900.0)))
```

Every animatable property takes a motion the same way — `background`, `gradient`, `border`
(each half separately), `outline` (each of its three), `corners`, `padding`,
`shadow`, `width`, `height`,
`translate`, `rotate` and `scale` on a container, `color` and `font_size` on
a `text` or a `text_input`, and `cursor_color`, `selection_color` and
`placeholder_color` on a `text_input`.

[`Animated`]: ../src/animation/animated.rs
[`IntoSignal`]: ../src/reactive/into_signal.rs

### Transition Types

```rust
// Duration-based with timing function
Transition::new(200.0, TimingFunction::EaseOut)
Transition::new(150.0, TimingFunction::EaseInOut)

// Spring-based for physics-driven animation
Transition::spring(SpringConfig::BOUNCY)
Transition::spring(SpringConfig::GENTLE)
```

## Complete Example

```rust
fn create_button(label: &str) -> Container {
    container()
        .padding(16.0)
        .background(Color::rgb(0.3, 0.5, 0.8).transition(200.0))
        .corners(8.0)
        .border(1.0, Color::rgb(0.4, 0.6, 0.9))
        .outline(2.0, Color::TRANSPARENT.transition(150.0), 2.0)

        // The label follows the state too, not just the box
        .control()   // the text below declares .when_hovered(|s| s.color(Color::rgb(0.95, 0.98, 1.0)))
        // State overrides
        .when_hovered(|s| s.lighter(0.1).outline(2.0, Color::rgb(0.5, 0.7, 1.0), 2.0))
        .when_pressed(|s| s.ripple().darker(0.05).scale(0.98))
        .child(text(label).color(Color::WHITE))
}
```

## Implementation Notes

### StateStyle Struct

The `StateStyle` struct holds all possible overrides:

```rust
pub struct StateStyle<L = AnyLayer> {
    pub background: Option<BackgroundOverride>,
    /// Both halves or neither — half a border is no border.
    pub border: Option<BorderOverride>,
    /// All three halves or none, for the same reason.
    pub outline: Option<OutlineOverride>,
    pub corners: Prop<Corners>,
    pub translate: Prop<Translate>,
    pub rotate: Prop<f32>,
    pub scale: Prop<Scale>,
    pub shadow: Option<Box<Prop<Shadows>>>,
    pub background_alpha: Prop<f32>,
    pub opacity: Prop<f32>,
    /// Set only through `ripple` and its siblings, which only
    /// `StateStyle<PressedLayer>` — what `when_pressed` hands its closure — has.
    pub(crate) ripple: Option<RippleConfig>,
    layer: PhantomData<L>,
}
```

Each layer is stored with the trigger that turns it on, in declaration order:

```rust
pub enum StateWhen {
    Hovered,
    Pressed,
    Focused,
    When(Signal<bool>),
}
```

A trigger is read only where a layer uses it, so a container carrying a single `state(..)` subscribes to neither the pointer flags nor the focus path.

### BackgroundOverride Enum

Background can be set absolutely or relatively:

```rust
pub enum BackgroundOverride {
    Exact(Signal<Color>),   // Use this exact color
    Lighter(Signal<f32>),   // Blend toward white by amount (0.0-1.0)
    Darker(Signal<f32>),    // Blend toward black by amount (0.0-1.0)
}
```

### Ripple Rendering

Ripples are rendered in the overlay layer (on top of text and other content). They:
- Expand from the click point to fill the container bounds
- Respect corner radius and container clipping
- Contract toward the release point when the mouse is released
- Work correctly with transformed containers (rotated, scaled, translated)


Benefits of the new API:
- Less boilerplate code
- No manual signal management
- Built-in animation support
- Ripple effects included
- Better separation of concerns
