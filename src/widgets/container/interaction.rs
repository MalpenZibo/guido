//! Turning pointer and key events into container state and callbacks.
//!
//! A container resolves every event against its [`HitContext`] — the geometry
//! it was laid out and transformed into. Hit testing therefore happens in two
//! steps: undo the container's own transform, then test the point against the
//! laid-out bounds *and* their corner radius, so a rounded container does not
//! answer for the pixels outside its shape.
//!
//! A move is owed to `on_pointer_move` once the children have had the event
//! ([`owe_pointer_move`]), since only they can say the point is on one of them,
//! but at a place kept before they had it, so an ancestor still hears it
//! before what is inside.
//!
//! Hover is tracked **after** the children have had it ([`track_pointer`]):
//! a container is hovered while the pointer is on a child that takes it, even
//! one hanging outside its box, as under the DOM's `:hover`, and only the
//! children can say so. It is tracked before their answer is looked at, so a
//! child taking a `MouseMove` does not stop its ancestors noticing the pointer.
//! Everything else is handled after that ([`handle_own_event`]), so the
//! innermost interested widget wins.
//!
//! The hover *state* changes where the walk finds it; `on_hover` and
//! `on_pointer_move` wait for the dispatch to return, which says every leave
//! before any enter and the moves after them all ([`Tree::hover_changed`],
//! [`Tree::pointer_moved`]).
//!
//! [`owe_pointer_move`]: Container::owe_pointer_move
//! [`track_pointer`]: Container::track_pointer
//! [`handle_own_event`]: Container::handle_own_event

use crate::clock::EventInstant;
use crate::reactive::focus::{focus_within, request_focus};

use super::*;

/// The geometry an event is resolved against: where the container ended up,
/// what shape it is, and the transform standing between the two.
pub(super) struct HitContext {
    pub bounds: Rect,
    pub corners: crate::widgets::Corners,
    pub transform: Transform,
    pub pivot: Pivot,
    /// The point is one a container above clipped away, or a sibling drawn
    /// over this one covers: it reaches this container only because a press
    /// holds it, for its drag and its release, and the pointer is not on it
    /// there whatever its box says (#915).
    pub withheld: bool,
    /// The point is on a child of this container that took it, wherever that
    /// child is drawn — known only once the children have had the event, and
    /// `false` before.
    pub on_a_child: bool,
}

impl HitContext {
    /// Whether a point falls inside the container's *shape* — its bounds
    /// narrowed by the corner radius, not the bounding box.
    ///
    /// An event with no position is inside nothing. That is the whole of
    /// #227: a container collapsed to a line has no inverse to undo, so the
    /// point that reaches it is `None`, and every bounds test below it answers
    /// no without any of them having to know why. A point withheld is inside
    /// nothing either, for the same reason.
    #[inline]
    pub(super) fn contains(&self, at: Option<Point>) -> bool {
        !self.withheld && self.bounds.contains_shape_at(at, self.corners)
    }

    /// Whether the point is on this container: inside its shape, or on a child
    /// of it hanging outside it, which is inside it as in the browser (#1005).
    /// What the child did not take — a press, a click, the wheel — is this
    /// container's there, and its cursor shows there unless the child says
    /// its own. The second half is known only after the children have had the
    /// event; asked before, this is [`contains`](Self::contains).
    #[inline]
    pub(super) fn on_it(&self, at: Option<Point>) -> bool {
        self.on_a_child || self.contains(at)
    }

    /// A surface-space point expressed relative to the container's own origin
    /// — the space ripples and pointer callbacks work in.
    pub(super) fn local(&self, at: Point) -> Option<Point> {
        Some(
            untransform_point(&self.transform, self.pivot, self.bounds, at)?
                .offset(-self.bounds.x, -self.bounds.y),
        )
    }

    /// The same, for a point that has already had the transform undone.
    pub(super) fn rebase(&self, at: Point) -> Point {
        at.offset(-self.bounds.x, -self.bounds.y)
    }
}

/// Map a point from surface space into the container's untransformed space,
/// or `None` where the container occupies no space to be pointed at.
///
/// A container's own transform is applied around its origin at paint time, so
/// hit testing has to undo it before comparing against the laid-out bounds.
/// An identity transform returns the point unchanged.
///
/// A transform that has collapsed the container onto a line or a point has no
/// inverse, and there is no coordinate that means "nowhere" — every number is
/// somewhere, and a descendant that rotates or mirrors would carry a far-away
/// sentinel back into the visible half-plane. So the absence is the answer.
pub(super) fn untransform_point(
    transform: &Transform,
    origin: Pivot,
    bounds: Rect,
    at: Point,
) -> Option<Point> {
    if transform.is_identity() {
        return Some(at);
    }
    let (origin_x, origin_y) = origin.resolve(bounds);
    let (ux, uy) = transform
        .center_at(origin_x, origin_y)
        .inverse()?
        .transform_point(at.x, at.y);
    Some(Point::new(ux, uy))
}

impl Container {
    /// Let a state-layer animation pick up its new target after a hover or
    /// press change.
    ///
    /// The *repaint* needs no request: the flag write is a signal write, and
    /// whatever resolved a state layer — this container, and any descendant
    /// text whose colour resolves through it — subscribed to that signal and
    /// is marked by it. What a signal write cannot do is drive the clock, so a
    /// container with animated state properties still asks for its Animation
    /// job here.
    pub(super) fn request_state_change_repaint(&self, id: WidgetId) {
        if self.has_animated_state_properties() {
            request_job(id, JobRequest::Animation(RequiredJob::Paint));
        }
    }

    /// Give up the pointer: the hover, the press, and a ripple that will now
    /// never be completed.
    ///
    /// Three things lead here and they mean the same thing. A `MouseLeave`
    /// says the pointer went somewhere else; the two gates at the top of
    /// [`event`](Widget::event), hidden and disabled, say this container
    /// stopped accepting it — and reach it through
    /// [`switched_off`](Self::switched_off), which says so to what is inside
    /// as well. In every case nothing was activated, so the ripple
    /// is cancelled rather than completed, and `on_hover(false)` is owed to
    /// whoever asked to be told.
    ///
    /// The gates need this because they return before
    /// [`track_pointer`](Self::track_pointer) and before the `MouseUp` arm:
    /// nothing else would ever take `HOVERED` or `PRESSED` off a container
    /// while it was switched off. (For a disabled container the *reads* are
    /// gated too — see [`Control::is_hovered`] — which is what makes the flip
    /// itself immediate; this is what keeps it true afterwards.) It happens on
    /// the next event that reaches the container, not at the instant it was
    /// switched off.
    ///
    /// Every write here is change-guarded, so the events that keep arriving
    /// over a switched-off subtree cost one comparison each and wake nobody.
    ///
    /// [`Control::is_hovered`]: crate::widgets::Control::is_hovered
    pub(super) fn pointer_left(&mut self, tree: &mut Tree, id: WidgetId) {
        let now = tree.event_instant();
        let Some(ref mut ix) = self.interaction else {
            return;
        };
        let was_hovered = ix.is_hovered();
        let was_pressed = ix.is_pressed();
        if was_hovered {
            ix.set_flag(InteractionFlags::HOVERED, false);
            if let Some(ref callback) = ix.on_hover {
                tree.hover_changed(id, false, callback);
            }
        }
        ix.set_flag(InteractionFlags::PRESSED, false);

        // The pointer left without releasing, so nothing was activated and
        // there is nothing to complete: the ripple just goes.
        if ix.ripple.is_active()
            && let Some(config) = ix.ripple_config()
        {
            ix.ripple.cancel(&config, now.as_frame_start());
            request_job(id, JobRequest::Animation(RequiredJob::Paint));
        }

        if (was_hovered && ix.declares(|w| matches!(w, StateWhen::Hovered)))
            || (was_pressed && ix.declares(|w| matches!(w, StateWhen::Pressed)))
        {
            self.request_state_change_repaint(id);
        }
    }

    /// Stop taking the pointer, here and below: what one of the two gates at
    /// the top of [`event`](Widget::event) does before it returns.
    ///
    /// The gate returns before the children are asked, so nothing else would
    /// take the hover or the press off what is inside — shown or enabled
    /// again, a child would still be drawn pressed and still take a release
    /// that belongs to a press somewhere else (#716). Each child the pointer
    /// record owes an event is told the pointer left, and passes it on down
    /// the same way, so the walk is the record's and not the subtree's. A
    /// hover is told until the next move or enter, the events that settle
    /// what a move offered; a press is told again on each event until its
    /// button comes up, because the record holds it that long, and every
    /// `MouseLeave` arm is change-guarded. After that, the events that keep
    /// arriving over a switched-off container ask one search of the record and
    /// tell nobody.
    ///
    /// Not inside [`pointer_left`](Self::pointer_left), which the
    /// `MouseLeave` arm also calls after that event has already been through
    /// the children.
    pub(super) fn switched_off(&mut self, tree: &mut Tree, id: WidgetId) {
        let children = self.children_source.get();
        let owed = tree.event_targets(
            id,
            children,
            &Event::MouseLeave,
            None,
            self.children_sorted_along,
        );
        for (index, _) in owed {
            let child_id = children[index];
            if !is_detached(child_id) {
                tree.with_widget_mut(child_id, |child, child_id, tree| {
                    child.event(tree, child_id, &Event::MouseLeave)
                });
            }
        }
        self.pointer_left(tree, id);
    }

    /// Say this container's cursor for a point on it — see
    /// [`HitContext::on_it`] — as the browser's inherited `cursor` does.
    ///
    /// Asked before the children, for a point inside the shape, so that one of
    /// them declaring its own says it later and wins; and again once they have
    /// had the event, for a point on one of them hanging outside it, if none of
    /// them said one. A container that does not take input claims nothing:
    /// the compositor is not giving it the pointer, so whatever is beneath it
    /// answers.
    pub(super) fn claim_the_cursor(&self, tree: &mut Tree, hit: &HitContext, event: &Event) {
        if let Some(ix) = self.interaction.as_deref()
            && ix.cursor.is_set()
            && self.takes_input.get_or_untracked(true)
            && hit.on_it(event.coords())
        {
            tree.point_shows_cursor(ix.cursor);
        }
    }

    /// Whether the point is on this container, for a container none of whose
    /// children it is on: inside its shape, where it draws or listens.
    ///
    /// Flutter's rule rather than the DOM's. A container that only lays out —
    /// a full-size layer of a `ZStack` aligning its content — is not hit, so
    /// the layers beneath it are still reached without a pass-through
    /// declaration on every one above (#636).
    pub(super) fn is_hit(&self, id: WidgetId, hit: &HitContext, event: &Event) -> bool {
        hit.on_it(event.coords())
            && (self.is_pointer_target()
                || self
                    .interaction
                    .as_deref()
                    .is_some_and(|ix| ix.cursor.is_set())
                || self.draws_its_own_surface(id))
    }

    /// Owe the pointer-move callback a move on this container — see
    /// [`HitContext::on_it`] — or anywhere while it is pressed, at `slot`, kept
    /// before the children had the event, so this container hears it before
    /// they do.
    ///
    /// A pressed container keeps receiving moves that leave it — that implicit
    /// capture is what makes dragging work. A move with no position is not one
    /// of those: there is nowhere to report. Not for a frame working the hover
    /// out again: the pointer did not move.
    ///
    /// Returns whether the point is inside this container's shape, when it had
    /// to ask, so [`track_pointer`](Self::track_pointer) need not ask again.
    pub(super) fn owe_pointer_move(
        &self,
        tree: &mut Tree,
        hit: &HitContext,
        event: &Event,
        slot: usize,
    ) -> Option<bool> {
        if let Event::MouseMove {
            at: Some(at),
            recheck: false,
            ..
        } = event
            && let Some(ix) = self.interaction.as_deref()
            && let Some(ref callback) = ix.on_pointer_move
        {
            let inside = hit.contains(Some(*at));
            if inside || hit.on_a_child || ix.is_pressed() {
                let local = hit.rebase(*at);
                tree.pointer_moved(slot, local.x, local.y, callback);
            }
            return Some(inside);
        }
        None
    }

    /// Update the hover state once the children have had the event: the
    /// pointer is on this container — see [`HitContext::on_it`] — with
    /// `inside` the shape's answer, if
    /// [`owe_pointer_move`](Self::owe_pointer_move) already asked it.
    pub(super) fn track_pointer(
        &mut self,
        tree: &mut Tree,
        id: WidgetId,
        hit: &HitContext,
        event: &Event,
        inside: Option<bool>,
        now: EventInstant,
    ) {
        let on_it = |at| hit.on_a_child || inside.unwrap_or_else(|| hit.contains(at));
        let has_animated = self.has_animated_state_properties();
        // Read before the mutable borrow: cancelling a ripple below needs it.
        let ripple_config = self.interaction.as_ref().and_then(|ix| ix.ripple_config());
        let Some(ref mut ix) = self.interaction else {
            return;
        };
        // See `request_state_change_repaint`: the flag write invalidates, this
        // only advances an animation.
        let request_repaint = |id: WidgetId| {
            if has_animated {
                request_job(id, JobRequest::Animation(RequiredJob::Paint));
            }
        };

        match event {
            // An enter with no position is an enter into nothing, so it is
            // the falling edge rather than the rising one. The platform only
            // ever sends a positioned one (`input.rs`), but a container that
            // collapses is what takes the position away on the way down, and
            // the move that would otherwise clear the hover is a whole event
            // later.
            Event::MouseEnter { at: None } if ix.is_hovered() => {
                ix.set_flag(InteractionFlags::HOVERED, false);
                if ix.declares(|w| matches!(w, StateWhen::Hovered)) {
                    request_repaint(id);
                }
                if let Some(ref callback) = ix.on_hover {
                    tree.hover_changed(id, false, callback);
                }
            }
            Event::MouseEnter { at } if !ix.is_hovered() && on_it(*at) => {
                ix.set_flag(InteractionFlags::HOVERED, true);
                if ix.declares(|w| matches!(w, StateWhen::Hovered)) {
                    request_repaint(id);
                }
                if let Some(ref callback) = ix.on_hover {
                    tree.hover_changed(id, true, callback);
                }
            }
            Event::MouseMove { at, .. } => {
                // A move with no position is on nothing, so the hover falls.
                let was_hovered = ix.is_hovered();
                ix.set_flag(InteractionFlags::HOVERED, on_it(*at));

                // Dragging off the container abandons the press. Only leaving
                // the whole surface used to say so, which left a ripple
                // growing at full brightness on a button the pointer had left
                // several hundred pixels ago.
                if was_hovered
                    && !ix.is_hovered()
                    && ix.ripple.is_active()
                    && let Some(ref config) = ripple_config
                {
                    ix.ripple.cancel(config, now.as_frame_start());
                    request_job(id, JobRequest::Animation(RequiredJob::Paint));
                }

                if was_hovered != ix.is_hovered() {
                    if ix.declares(|w| matches!(w, StateWhen::Hovered)) {
                        request_repaint(id);
                    }
                    if let Some(ref callback) = ix.on_hover {
                        tree.hover_changed(id, ix.is_hovered(), callback);
                    }
                }
            }
            _ => {}
        }
    }

    /// Handle an event the children did not take.
    ///
    /// `event` is the original, still in surface space: the ripple needs it to
    /// place its origin under the actual cursor. `local` is the same event with
    /// this container's transform undone, which is what everything else tests
    /// against.
    pub(super) fn handle_own_event(
        &mut self,
        tree: &mut Tree,
        id: WidgetId,
        hit: &HitContext,
        event: &Event,
        local: &Event,
        now: EventInstant,
    ) -> EventResponse {
        // Asked once and read by whichever arm handles the press: `contains`
        // runs the corner SDF, and a press on the shape is exactly the case
        // that would otherwise run it more than once.
        let pressed_on_it = matches!(local, Event::MouseDown { .. }) && hit.on_it(local.coords());

        // A press on a focusable container that nothing in it took is a
        // press on the container, and the focus goes there — said on the tree
        // rather than by consuming it, for the reason the end of this
        // function gives. A focusable container inside that already said so
        // keeps it: the innermost is the one pressed.
        if pressed_on_it && self.is_focusable() && !tree.focus_claimed_the_press() {
            request_focus(tree, id);
            tree.keep_the_focus_this_press_landed_on();
        }

        match local {
            // Hover was tracked once the children had it. Returning Ignored
            // here is deliberate: a hover change must not stop sibling
            // containers from tracking their own.
            Event::MouseEnter { .. } | Event::MouseMove { .. } => {}

            Event::MouseDown { button, .. } if *button != MouseButton::Left => {
                if pressed_on_it && let Some(ref ix) = self.interaction {
                    let callback = match button {
                        MouseButton::Right => ix.on_right_click.as_ref(),
                        MouseButton::Middle => ix.on_middle_click.as_ref(),
                        MouseButton::Left => None,
                    };
                    if callback.and_then(|callback| callback.run(())).is_some() {
                        return EventResponse::Handled;
                    }
                }
            }

            Event::MouseDown {
                at, button, count, ..
            } => {
                if pressed_on_it
                    && let Some(at) = at
                    && *button == MouseButton::Left
                    && let Some(ref mut ix) = self.interaction
                {
                    let was_pressed = ix.is_pressed();
                    ix.set_flag(InteractionFlags::PRESSED, true);
                    ix.press_count = *count;

                    // A ripple says the press activated something, so it
                    // plays only where the press is taken. Elsewhere the press
                    // goes on to an ancestor, which ripples for it if it
                    // takes it.
                    if ix.takes_press() && ix.ripple_config().is_some() {
                        // The ripple starts under the finger, so it wants the
                        // point as the surface gave it, not the one already
                        // rebased for this container — or, for a press on a
                        // child hanging outside it, the nearest point of its
                        // box, since the disc is drawn clipped to the shape.
                        let on_screen = event.coords().unwrap_or(*at);
                        if let Some(local) = hit.local(on_screen) {
                            let x = local.x.clamp(0.0, hit.bounds.width);
                            let y = local.y.clamp(0.0, hit.bounds.height);
                            ix.ripple.start(x, y, now.as_frame_start());
                        }
                        request_job(id, JobRequest::Animation(RequiredJob::Paint));
                    }

                    if !was_pressed && ix.declares(|w| matches!(w, StateWhen::Pressed)) {
                        self.request_state_change_repaint(id);
                    }
                    if let Some(ref ix) = self.interaction
                        && let Some(ref callback) = ix.on_mouse_down
                    {
                        let local = hit.rebase(*at);
                        callback(local.x, local.y);
                        return EventResponse::Handled;
                    }
                    if let Some(ref ix) = self.interaction
                        && ix.claims_press()
                    {
                        return EventResponse::Handled;
                    }
                }
            }

            Event::MouseUp { at, button } => {
                if let Some(ref mut ix) = self.interaction
                    && ix.is_pressed()
                    && *button == MouseButton::Left
                {
                    let was_pressed = ix.is_pressed();
                    ix.set_flag(InteractionFlags::PRESSED, false);

                    // The ripple has to say the same thing `on_click` below
                    // says: a release on it activated something and finishes
                    // its expansion, a release that wandered off did not and
                    // simply goes.
                    if ix.ripple.is_active()
                        && let Some(config) = ix.ripple_config()
                    {
                        if hit.on_it(*at) {
                            ix.ripple.release(&config, now.as_frame_start());
                        } else {
                            ix.ripple.cancel(&config, now.as_frame_start());
                        }
                        request_job(id, JobRequest::Animation(RequiredJob::Paint));
                    }

                    if was_pressed && ix.declares(|w| matches!(w, StateWhen::Pressed)) {
                        self.request_state_change_repaint(id);
                    }

                    let mut handled = false;
                    if let Some(at) = at
                        && let Some(ref ix) = self.interaction
                        && let Some(ref callback) = ix.on_mouse_up
                    {
                        let local = hit.rebase(*at);
                        callback(local.x, local.y);
                        handled = true;
                    }
                    // A click is a release *on* the container; a release that
                    // wandered off only ends the press.
                    if let Some(ref ix) = self.interaction
                        && hit.on_it(*at)
                    {
                        if let Some(ref callback) = ix.on_click {
                            handled |= callback.run(()).is_some();
                        }
                        if ix.press_count == 2
                            && let Some(ref callback) = ix.on_double_click
                        {
                            handled |= callback.run(()).is_some();
                        }
                    }
                    if handled {
                        return EventResponse::Handled;
                    }
                }
            }

            Event::MouseLeave => self.pointer_left(tree, id),

            Event::Scroll {
                at,
                delta_x,
                delta_y,
                source,
            } => {
                if hit.on_it(*at) {
                    // Our own scrolling consumes the event first; the callback
                    // only sees what scrolling did not take.
                    if self.scroll_axis != ScrollAxis::None
                        && self.apply_scroll(*delta_x, *delta_y, *source, now)
                    {
                        // A paint, and only a paint. A sample means the finger
                        // is still down, so there is no momentum for an
                        // animation pass to advance — it begins on the
                        // end-of-gesture, which asks for its own frames.
                        request_job(id, JobRequest::Paint);
                        tree.mark_hover_stale(id);
                        return EventResponse::Handled;
                    }

                    if let Some(ref ix) = self.interaction
                        && let Some(ref callback) = ix.on_scroll
                    {
                        callback(*delta_x, *delta_y, *source);
                        return EventResponse::Handled;
                    }
                }
            }

            Event::KeyDown { key, modifiers, .. } => {
                if let Some(ref ix) = self.interaction
                    && offer_key(tree, id, event, &ix.on_key_down, &ix.on_key_up)
                        == EventResponse::Handled
                {
                    return EventResponse::Handled;
                }
                if tree.routing_the_focus_path() && self.scroll_by_key(*key, *modifiers, now) {
                    request_job(id, JobRequest::Paint);
                    tree.mark_hover_stale(id);
                    return EventResponse::Handled;
                }
            }

            Event::KeyUp { .. } => {
                if let Some(ref ix) = self.interaction
                    && offer_key(tree, id, event, &ix.on_key_down, &ix.on_key_up)
                        == EventResponse::Handled
                {
                    return EventResponse::Handled;
                }
            }

            // The finger lifted, and that is where the glide begins — the
            // frame that carries it decays it by however late it was, rather
            // than starting it fresh or cancelling it for the delay (#265,
            // #340).
            Event::ScrollEnd { at } => {
                if self.scroll_axis != ScrollAxis::None && hit.contains(*at) {
                    // The gesture's end belongs to the scroller whose samples
                    // it was. One that does not own it forgets the gesture and
                    // lets the end on to the one that does (#841); a glide of
                    // its own that this gesture never touched goes on.
                    if self.scroll_data().scroll_state.owns_gesture_end(now) {
                        return self.hand_off_to_momentum(id, now);
                    }
                    self.scroll_mut().scroll_state.begin_gesture();
                }
            }

            Event::FocusIn | Event::FocusOut | Event::Pasted(_) => {}
        }

        // A press inside the box that lights up for this focus is a press on
        // the field the box draws — its padding, its border, the gap beside the
        // caret. The dispatcher takes the focus off a press nobody claimed, so
        // this is how the box says the keyboard is still its own.
        //
        // Said here and not there because `hit` is this container's: the point
        // arrived rebased through every ancestor, with the scroll offset added
        // and the transform undone. Nothing outside the walk has that point
        // without redoing the walk. Said on the tree and not by returning
        // `Handled` because that also means consumed, which silenced an outer
        // clickable row and made it work or not depending on where the keyboard
        // was (#308).
        if pressed_on_it && self.holds_the_focus_it_draws(id) {
            tree.keep_the_focus_this_press_landed_on();
        }

        EventResponse::Ignored
    }

    /// Offer a key to this container's capture listeners, as it goes down
    /// the key route to the widgets inside: the web's capture phase. The
    /// listeners outside have heard it already, and nothing inside has.
    pub(super) fn capture_key(&self, tree: &Tree, id: WidgetId, event: &Event) -> EventResponse {
        self.interaction
            .as_ref()
            .map_or(EventResponse::Ignored, |ix| {
                offer_key(
                    tree,
                    id,
                    event,
                    &ix.on_key_down_capture,
                    &ix.on_key_up_capture,
                )
            })
    }

    /// Hand a press inside this container to its capture listener, before
    /// anything inside has it.
    pub(super) fn capture_press(&self, hit: &HitContext, local: &Event) -> EventResponse {
        let capture = self
            .interaction
            .as_ref()
            .and_then(|ix| ix.on_mouse_down_capture.as_ref());
        match (capture, local) {
            (
                Some(capture),
                Event::MouseDown {
                    at: Some(at),
                    button,
                    ..
                },
            ) if hit.contains(Some(*at)) => {
                let at = hit.rebase(*at);
                capture(at.x, at.y, *button)
            }
            _ => EventResponse::Ignored,
        }
    }

    /// Whether this container declares `when_focused` and the focus is
    /// currently inside it.
    fn holds_the_focus_it_draws(&self, id: WidgetId) -> bool {
        self.interaction
            .as_ref()
            .is_some_and(|ix| ix.declares(|w| matches!(w, StateWhen::Focused)))
            && focus_within(id)
    }
}

/// Hand a key to one phase's pair of listeners: the press to `down`, the
/// release to `up`. A container on the focus path that already heard the key
/// is not asked again on the way down to another listener (#634).
fn offer_key(
    tree: &Tree,
    id: WidgetId,
    event: &Event,
    down: &Option<KeyCallback>,
    up: &Option<KeyUpCallback>,
) -> EventResponse {
    let response = match event {
        Event::KeyDown {
            key,
            modifiers,
            repeat,
        } => down
            .as_ref()
            .filter(|_| !tree.heard_this_key(id))
            .map(|callback| callback(*key, *modifiers, *repeat)),
        Event::KeyUp { key, modifiers } => up
            .as_ref()
            .filter(|_| !tree.heard_this_key(id))
            .map(|callback| callback(*key, *modifiers)),
        _ => None,
    };
    response.unwrap_or(EventResponse::Ignored)
}
