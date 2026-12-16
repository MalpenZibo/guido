//! Scrollable container functionality.

use std::borrow::Cow;

use crate::animation::{SpringConfig, Transition};
use crate::clock::EventInstant;
use crate::jobs::{JobRequest, RequiredJob, request_job};
use crate::layout::Constraints;
use crate::renderer::PaintContext;
use crate::tree::{LayoutCtx, Tree, WidgetId};
use crate::widgets::Scroll;
use crate::widgets::scroll::{
    ContentDrag, SCROLL_PIXELS_PER_LINE, ScrollAxis, ScrollbarAxis, ScrollbarVisibility,
};
use crate::widgets::widget::{
    Event, EventResponse, Key, Modifiers, MouseButton, Point, PointerKind, Rect, ScrollSource,
};

use super::Container;
use super::animations::AnimationState;
use super::interaction::{HitContext, untransform_point};
use crate::pivot::Pivot;
use crate::transform::Transform;

impl Container {
    /// Initialize scrollbar containers if scrolling is enabled and they don't exist yet.
    /// Scrollbar containers are registered in Tree as real widgets.
    pub(super) fn ensure_scrollbar_containers(&mut self, tree: &mut Tree, id: WidgetId) {
        if self.scroll_axis == ScrollAxis::None
            || self.scroll_data().scrollbar_visibility == ScrollbarVisibility::Hidden
        {
            return;
        }

        // Create vertical scrollbar containers if needed
        if self.scroll_axis.allows_vertical() && self.scroll_data().v_scrollbar_track_id.is_none() {
            let (track, handle, scale_anim) =
                Self::create_scrollbar_components(&self.scroll_data().scroll);

            self.scroll_mut().v_scrollbar_track_id =
                Some(Self::register_scrollbar_part(tree, id, track));

            self.scroll_mut().v_scrollbar_handle_id =
                Some(Self::register_scrollbar_part(tree, id, handle));

            self.scroll_mut().v_scrollbar_scale_anim = Some(scale_anim);
        }

        // Create horizontal scrollbar containers if needed
        if self.scroll_axis.allows_horizontal() && self.scroll_data().h_scrollbar_track_id.is_none()
        {
            let (track, handle, scale_anim) =
                Self::create_scrollbar_components(&self.scroll_data().scroll);

            self.scroll_mut().h_scrollbar_track_id =
                Some(Self::register_scrollbar_part(tree, id, track));

            self.scroll_mut().h_scrollbar_handle_id =
                Some(Self::register_scrollbar_part(tree, id, handle));

            self.scroll_mut().h_scrollbar_scale_anim = Some(scale_anim);
        }
    }

    /// Register a track or a handle in the tree under this scroller, which
    /// draws it clear of its scroll offset.
    fn register_scrollbar_part(tree: &mut Tree, id: WidgetId, part: Container) -> WidgetId {
        let part_id = tree.register(Box::new(part));
        tree.set_parent(part_id, id);
        tree.draw_clear_of_scroll(part_id);
        part_id
    }

    /// The track and the handle, as the two containers they are.
    ///
    /// The defaults are what a scrollbar looks like with nothing declared; the
    /// closures on [`Scroll`] are applied over them, so an application that
    /// sets a colour keeps the corners and vice versa. Everything a container
    /// can be told is available here, and reactive, because these *are*
    /// containers — which is the whole reason the flat config is gone.
    fn create_scrollbar_components(scroll: &Scroll) -> (Container, Container, AnimationState<f32>) {
        let track = Scroll::default_track();
        let track = match &scroll.track {
            Some(f) => f(track),
            None => track,
        };

        let handle = Scroll::default_handle();
        // The scroller takes the handle's press and forwards it, so the
        // handle's own declared ripple has a press to answer.
        let handle = match &scroll.handle {
            Some(f) => f(handle),
            None => handle,
        }
        .press_taken_by_owner();

        // Scale animation for hover expansion (starts at 1.0 = normal size)
        // Custom spring: high stiffness (fast) + low damping (bouncy)
        let scrollbar_spring = SpringConfig {
            mass: 1.0,
            stiffness: 400.0, // Higher = faster
            damping: 15.0,    // Lower = more bounce
        };
        let scale_anim = AnimationState::new(1.0, Transition::spring(scrollbar_spring));

        (track, handle, scale_anim)
    }

    /// The box the scrollbars are placed in, in the scroller's local space:
    /// its own, inside its border, which is where its clip cuts (#764). Every
    /// scrollbar rect — the layout that places the track, the paint that
    /// places the handle, the hit test — is measured from it, so none of them
    /// is drawn under the border or answers there.
    ///
    /// `border` is the width the content was inset by: layout hands over the
    /// one it laid out with, and paint and the hit test the one showing, which
    /// is the same number outside a measure. A border's width takes room, so
    /// each frame of its animation runs a layout, and the track follows the
    /// border in step with the content beside it (#767).
    fn scrollbar_box(width: f32, height: f32, border: f32) -> Rect {
        Rect::new(0.0, 0.0, width, height).inset(border)
    }

    /// Layout and position scrollbar container widgets
    pub(super) fn layout_scrollbar_containers(
        &mut self,
        ctx: &mut LayoutCtx,
        id: WidgetId,
        size: crate::layout::Size,
        border: f32,
    ) {
        if self.scroll_axis == ScrollAxis::None
            || self.scroll_data().scrollbar_visibility == ScrollbarVisibility::Hidden
        {
            return;
        }

        let sd = self.scroll_data();
        let scale_factor = sd.metrics.hover_width / sd.metrics.width;
        let needs_vertical = sd.scroll_state.needs_vertical_scrollbar();
        let needs_horizontal = sd.scroll_state.needs_horizontal_scrollbar();

        let local_bounds = Self::scrollbar_box(size.width, size.height, border);

        // Layout vertical scrollbar
        if self.scroll_axis.allows_vertical() && needs_vertical {
            self.layout_scrollbar_axis(
                ctx,
                id,
                ScrollbarAxis::Vertical,
                scale_factor,
                needs_horizontal,
                local_bounds,
            );
        }

        // Layout horizontal scrollbar
        if self.scroll_axis.allows_horizontal() && needs_horizontal {
            self.layout_scrollbar_axis(
                ctx,
                id,
                ScrollbarAxis::Horizontal,
                scale_factor,
                needs_vertical,
                local_bounds,
            );
        }
    }

    fn layout_scrollbar_axis(
        &mut self,
        ctx: &mut LayoutCtx,
        id: WidgetId,
        axis: ScrollbarAxis,
        scale_factor: f32,
        needs_other_scrollbar: bool,
        local_bounds: Rect,
    ) {
        let sd = self.scroll_data();
        let track_rect = sd.scroll_state.scrollbar_track_rect(
            axis,
            local_bounds,
            &sd.metrics,
            needs_other_scrollbar,
        );
        let handle_rect = sd.scroll_state.scrollbar_handle_rect(
            axis,
            local_bounds,
            &sd.metrics,
            needs_other_scrollbar,
        );

        // Update scale animation target based on hover state
        let is_hovered = sd.scroll_state.is_track_hovered(axis)
            || sd.scroll_state.is_handle_hovered(axis)
            || sd.scroll_state.is_dragging(axis);
        let target_scale = if is_hovered { scale_factor } else { 1.0 };

        let sd = self.scroll_mut();
        let (scale_anim, track_id, handle_id) = match axis {
            ScrollbarAxis::Vertical => (
                &mut sd.v_scrollbar_scale_anim,
                sd.v_scrollbar_track_id,
                sd.v_scrollbar_handle_id,
            ),
            ScrollbarAxis::Horizontal => (
                &mut sd.h_scrollbar_scale_anim,
                sd.h_scrollbar_track_id,
                sd.h_scrollbar_handle_id,
            ),
        };

        if let Some(anim) = scale_anim {
            let now = ctx.tree_ref().frame_instant();
            anim.animate_to(target_scale, now);
            if anim.is_animating() {
                let _ = anim.advance(now); // Paint-only, ignore result
                request_job(id, JobRequest::Animation(RequiredJob::Paint));
            }
        }

        // Layout and position track container via Tree
        // Note: Scale transform is applied during paint, not stored on widget
        if let Some(track_id) = track_id {
            let track_constraints = Constraints {
                min_width: track_rect.width,
                min_height: track_rect.height,
                max_width: track_rect.width,
                max_height: track_rect.height,
            };
            ctx.layout_child(track_id, track_constraints);
            ctx.tree().set_origin(track_id, track_rect.x, track_rect.y);
        }

        // Layout and position handle container via Tree
        if let Some(handle_id) = handle_id {
            let handle_constraints = Constraints {
                min_width: handle_rect.width,
                min_height: handle_rect.height,
                max_width: handle_rect.width,
                max_height: handle_rect.height,
            };
            ctx.layout_child(handle_id, handle_constraints);
            ctx.tree()
                .set_origin(handle_id, handle_rect.x, handle_rect.y);
        }
    }

    /// Advance scrollbar scale animations and apply transforms.
    /// Called from advance_animations since scroll is paint-only and layout
    /// may not run during hover events.
    pub(super) fn advance_scrollbar_scale_animations_internal(
        &mut self,
        id: WidgetId,
        now: crate::clock::FrameInstant,
    ) -> bool {
        if self.scroll_axis == ScrollAxis::None
            || self.scroll_data().scrollbar_visibility == ScrollbarVisibility::Hidden
        {
            return false;
        }

        let sd = self.scroll_data();
        let scale_factor = sd.metrics.hover_width / sd.metrics.width;
        let needs_vertical = sd.scroll_state.needs_vertical_scrollbar();
        let needs_horizontal = sd.scroll_state.needs_horizontal_scrollbar();
        let mut any_animating = false;

        // Advance vertical scrollbar scale animation
        if self.scroll_axis.allows_vertical() && needs_vertical {
            any_animating |=
                self.advance_scrollbar_scale_axis(ScrollbarAxis::Vertical, scale_factor, id, now);
        }

        // Advance horizontal scrollbar scale animation
        if self.scroll_axis.allows_horizontal() && needs_horizontal {
            any_animating |=
                self.advance_scrollbar_scale_axis(ScrollbarAxis::Horizontal, scale_factor, id, now);
        }

        any_animating
    }

    fn advance_scrollbar_scale_axis(
        &mut self,
        axis: ScrollbarAxis,
        scale_factor: f32,
        id: WidgetId,
        now: crate::clock::FrameInstant,
    ) -> bool {
        // Determine target scale based on hover state
        let sd = self.scroll_data();
        let is_hovered = sd.scroll_state.is_track_hovered(axis)
            || sd.scroll_state.is_handle_hovered(axis)
            || sd.scroll_state.is_dragging(axis);
        let target_scale = if is_hovered { scale_factor } else { 1.0 };

        let sd = self.scroll_mut();
        let scale_anim = match axis {
            ScrollbarAxis::Vertical => &mut sd.v_scrollbar_scale_anim,
            ScrollbarAxis::Horizontal => &mut sd.h_scrollbar_scale_anim,
        };

        // Advance the animation, and ask for a paint when it moved.
        // Scale transforms are applied during paint, not stored on widgets.
        let mut animating = false;
        if let Some(anim) = scale_anim {
            anim.animate_to(target_scale, now);
            if anim.is_animating() {
                if anim.advance(now).is_changed() {
                    request_job(id, JobRequest::Paint);
                }
                animating = true;
            }
        }

        animating
    }

    /// Where the handle belongs for the offset the container holds right now.
    ///
    /// Layout gives the handle its size and writes an origin into the `Tree`;
    /// the offset gives it its place, and the offset moves without layout —
    /// scrolling is paint-only, so a wheel scroll and a click on the track ask
    /// for a `Paint` and nothing repositions anything. Painting from that
    /// stored origin drew the handle wherever the last layout or animation pass
    /// happened to leave it. Every hit test already derives the rect instead —
    /// `handle_scrollbar_click`, `handle_scrollbar_drag`,
    /// `update_scrollbar_hover` — and deriving it here too is what stops the
    /// paint and the hit test disagreeing about where the handle is.
    fn scrollbar_handle_origin(
        &self,
        tree: &Tree,
        id: WidgetId,
        axis: ScrollbarAxis,
    ) -> (f32, f32) {
        let bounds = tree.get_bounds(id).unwrap_or_default();
        let local_bounds =
            Self::scrollbar_box(bounds.width, bounds.height, self.box_border_width(id));

        let sd = self.scroll_data();
        let needs_other = match axis {
            ScrollbarAxis::Vertical => sd.scroll_state.needs_horizontal_scrollbar(),
            ScrollbarAxis::Horizontal => sd.scroll_state.needs_vertical_scrollbar(),
        };
        let rect =
            sd.scroll_state
                .scrollbar_handle_rect(axis, local_bounds, &sd.metrics, needs_other);
        (rect.x, rect.y)
    }

    /// Paint scrollbar container widgets.
    /// Scrollbar containers are registered in Tree with real WidgetIds.
    /// Scrollbar bounds are in local coordinates (relative to container origin 0,0).
    /// Scale transforms are applied during paint (not stored on widgets).
    pub(super) fn paint_scrollbar_containers(&self, ctx: &mut PaintContext) {
        let (tree, id) = (ctx.tree(), ctx.id());
        let sd = self.scroll_data();

        if sd.scrollbar_visibility == ScrollbarVisibility::Hidden {
            return;
        }

        // Get current scale for vertical scrollbar
        let v_scale = sd
            .v_scrollbar_scale_anim
            .as_ref()
            .map(|a| *a.current())
            .unwrap_or(1.0);

        // Get current scale for horizontal scrollbar
        let h_scale = sd
            .h_scrollbar_scale_anim
            .as_ref()
            .map(|a| *a.current())
            .unwrap_or(1.0);

        // Vertical scrollbar
        if self.scroll_axis.allows_vertical() && sd.scroll_state.needs_vertical_scrollbar() {
            if let Some(track_id) = sd.v_scrollbar_track_id
                && let Some(track_bounds) = tree.get_bounds(track_id)
            {
                // Scrollbar bounds are already in local coordinates (relative to 0,0)
                let track_local = Rect::new(0.0, 0.0, track_bounds.width, track_bounds.height);

                ctx.paint_child_placed(
                    track_id,
                    track_local,
                    scrollbar_paint_transform(
                        ScrollbarAxis::Vertical,
                        v_scale,
                        (track_bounds.x, track_bounds.y),
                        track_local,
                    ),
                    None,
                );
            }
            if let Some(handle_id) = sd.v_scrollbar_handle_id
                && let Some(handle_bounds) = tree.get_bounds(handle_id)
            {
                let handle_local = Rect::new(0.0, 0.0, handle_bounds.width, handle_bounds.height);

                ctx.paint_child_placed(
                    handle_id,
                    handle_local,
                    scrollbar_paint_transform(
                        ScrollbarAxis::Vertical,
                        v_scale,
                        self.scrollbar_handle_origin(tree, id, ScrollbarAxis::Vertical),
                        handle_local,
                    ),
                    None,
                );
            }
        }

        // Horizontal scrollbar
        if self.scroll_axis.allows_horizontal() && sd.scroll_state.needs_horizontal_scrollbar() {
            if let Some(track_id) = sd.h_scrollbar_track_id
                && let Some(track_bounds) = tree.get_bounds(track_id)
            {
                let track_local = Rect::new(0.0, 0.0, track_bounds.width, track_bounds.height);

                ctx.paint_child_placed(
                    track_id,
                    track_local,
                    scrollbar_paint_transform(
                        ScrollbarAxis::Horizontal,
                        h_scale,
                        (track_bounds.x, track_bounds.y),
                        track_local,
                    ),
                    None,
                );
            }
            if let Some(handle_id) = sd.h_scrollbar_handle_id
                && let Some(handle_bounds) = tree.get_bounds(handle_id)
            {
                let handle_local = Rect::new(0.0, 0.0, handle_bounds.width, handle_bounds.height);

                ctx.paint_child_placed(
                    handle_id,
                    handle_local,
                    scrollbar_paint_transform(
                        ScrollbarAxis::Horizontal,
                        h_scale,
                        self.scrollbar_handle_origin(tree, id, ScrollbarAxis::Horizontal),
                        handle_local,
                    ),
                    None,
                );
            }
        }
    }

    /// Hand an event to the handle widget of `axis`, in the space that widget
    /// hit-tests in.
    ///
    /// Two things stand between the event and the handle. The event has already
    /// been rebased into the scroller's space by `handle_scrollbar_event`, which
    /// is the space the handle's own bounds are in. What is left is the
    /// widening: the handle is drawn scaled about its outer edge by *this*
    /// container's paint (`scrollbar_paint_transform`) rather than by a scale
    /// declared on the handle, so its bounds stay the resting strip however wide
    /// it appears. Undoing that scale here is what `Container::event` does with
    /// its own transform before hit testing — and without it the width a hover
    /// adds is drawn and answers nothing: no pressed colour, and no ripple.
    ///
    /// The other is the offset. The handle hit-tests against the origin the
    /// `Tree` holds for it, which layout writes and the offset then moves
    /// without layout — scrolling is paint-only. So the origin is brought up to
    /// the offset here, from the same `scrollbar_handle_origin` the paint draws
    /// from, which is what leaves one answer to where the handle is rather than
    /// two that drift. It used to be written on animation frames instead, and a
    /// wheel scroll asks for a plain `Paint`: the drag still began, because the
    /// scroller decides that from the derived rect, and only the feedback went
    /// missing — the pressed colour and the ripple, on a handle sitting visibly
    /// under the pointer.
    fn forward_to_handle(&self, tree: &mut Tree, id: WidgetId, axis: ScrollbarAxis, event: &Event) {
        let sd = self.scroll_data();
        let handle_id = match axis {
            ScrollbarAxis::Vertical => sd.v_scrollbar_handle_id,
            ScrollbarAxis::Horizontal => sd.h_scrollbar_handle_id,
        };
        let Some(handle_id) = handle_id else {
            return;
        };

        let (origin_x, origin_y) = self.scrollbar_handle_origin(tree, id, axis);
        tree.set_origin(handle_id, origin_x, origin_y);

        let scale = match axis {
            ScrollbarAxis::Vertical => sd.v_scrollbar_scale_anim.as_ref(),
            ScrollbarAxis::Horizontal => sd.h_scrollbar_scale_anim.as_ref(),
        }
        .map(|anim| *anim.current())
        .unwrap_or(1.0);

        let unscaled: Cow<'_, Event> = match (event.coords(), tree.get_bounds(handle_id)) {
            (Some(at), Some(bounds)) => Cow::Owned(event.with_coords(untransform_point(
                &scrollbar_scale_transform(axis, scale),
                scrollbar_scale_pivot(axis),
                bounds,
                at,
            ))),
            _ => Cow::Borrowed(event),
        };

        tree.with_widget_mut(handle_id, |handle, id, tree| {
            handle.event(tree, id, &unscaled);
        });
    }

    /// Handle scrollbar-related events, returns EventResponse if handled.
    ///
    /// Everything below works in the scroller's own space, because that is the
    /// space the scrollbars live in: their rects are derived from local bounds
    /// (see `layout_scrollbar_containers`), and the origins the `Tree` holds
    /// for the track and handle widgets are written from the same derivation.
    /// The event arrives in the scroller's *parent's* space, like `hit.bounds`,
    /// so it is rebased once here rather than at each of the places that
    /// forwards it on — which is how a handle came to answer for a strip beside
    /// itself, and to ripple that far from the finger, on every scroller not
    /// sitting at its parent's origin.
    ///
    /// `in_clip` says whether the point is inside the scroller's own shape.
    /// The scrollbar is drawn inside that clip, so a press or a hover outside
    /// it, in a corner the clip cuts away, is not on the scrollbar (#704).
    pub(super) fn handle_scrollbar_event(
        &mut self,
        tree: &mut Tree,
        id: WidgetId,
        hit: &HitContext,
        event: &Event,
        in_clip: bool,
    ) -> Option<EventResponse> {
        if self.scroll_axis == ScrollAxis::None
            || self.scroll_data().scrollbar_visibility == ScrollbarVisibility::Hidden
        {
            return None;
        }

        let local: Cow<'_, Event> = match event.coords() {
            Some(at) => Cow::Owned(event.with_coords(Some(hit.rebase(at)))),
            None => Cow::Borrowed(event),
        };
        let event = local.as_ref();
        let bounds = Self::scrollbar_box(
            hit.bounds.width,
            hit.bounds.height,
            self.box_border_width(id),
        );

        match event {
            Event::MouseDown {
                at: Some(at),
                button,
                ..
            } if *button == MouseButton::Left && in_clip => {
                // Check vertical scrollbar
                if self.scroll_axis.allows_vertical()
                    && self.scroll_data().scroll_state.needs_vertical_scrollbar()
                    && let Some(response) = self.handle_scrollbar_click(
                        tree,
                        id,
                        bounds,
                        ScrollbarAxis::Vertical,
                        at.x,
                        at.y,
                        event,
                    )
                {
                    return Some(response);
                }

                // Check horizontal scrollbar
                if self.scroll_axis.allows_horizontal()
                    && self.scroll_data().scroll_state.needs_horizontal_scrollbar()
                    && let Some(response) = self.handle_scrollbar_click(
                        tree,
                        id,
                        bounds,
                        ScrollbarAxis::Horizontal,
                        at.x,
                        at.y,
                        event,
                    )
                {
                    return Some(response);
                }
            }

            // Matched whether or not it has a position. A move with no
            // position cannot say where a drag has got to, and must not be
            // read as one that says zero — so the drag keeps what it had and
            // ends on the release, which needs no position at all. The hover
            // below is the other half, and wants the opposite: over nothing
            // is not hovered.
            Event::MouseMove { at, recheck, .. } => {
                // Handle dragging. A re-check is no drag step: the pointer did
                // not move, and one taken as a step would ask for a frame each
                // time, and be re-checked after each. A step marks the
                // surface whether or not it moved the content: the drag took
                // the move from what is under the pointer, which is owed the
                // hover at the release. A drag still held when a re-check
                // comes, its chord ended elsewhere, keeps the pointer as a
                // step would.
                let state = &self.scroll_data().scroll_state;
                if *recheck && (state.scrollbar_dragging || state.h_scrollbar_dragging) {
                    return Some(EventResponse::Handled);
                }
                if let Some(at) = at {
                    if self.scroll_data().scroll_state.scrollbar_dragging {
                        tree.mark_hover_stale(id);
                        return Some(self.handle_scrollbar_drag(
                            id,
                            bounds,
                            ScrollbarAxis::Vertical,
                            at.y,
                        ));
                    }
                    if self.scroll_data().scroll_state.h_scrollbar_dragging {
                        tree.mark_hover_stale(id);
                        return Some(self.handle_scrollbar_drag(
                            id,
                            bounds,
                            ScrollbarAxis::Horizontal,
                            at.x,
                        ));
                    }
                }

                // Update hover states
                // Drawn inside the scroller's clip, so not hovered outside it
                // (#704); the drag above goes on wherever the pointer goes.
                let at = at.filter(|_| in_clip);
                let mut needs_repaint = false;

                if self.scroll_axis.allows_vertical()
                    && self.scroll_data().scroll_state.needs_vertical_scrollbar()
                {
                    needs_repaint |= self.update_scrollbar_hover(
                        tree,
                        id,
                        bounds,
                        ScrollbarAxis::Vertical,
                        at,
                        event,
                    );
                }

                if self.scroll_axis.allows_horizontal()
                    && self.scroll_data().scroll_state.needs_horizontal_scrollbar()
                {
                    needs_repaint |= self.update_scrollbar_hover(
                        tree,
                        id,
                        bounds,
                        ScrollbarAxis::Horizontal,
                        at,
                        event,
                    );
                }

                if needs_repaint {
                    request_job(id, JobRequest::Animation(RequiredJob::Paint));
                }
            }

            Event::MouseUp { button, .. } if *button == MouseButton::Left => {
                if self.scroll_data().scroll_state.scrollbar_dragging {
                    self.scroll_mut().scroll_state.scrollbar_dragging = false;
                    self.forward_to_handle(tree, id, ScrollbarAxis::Vertical, event);
                    request_job(id, JobRequest::Paint);
                    return Some(EventResponse::Handled);
                }
                if self.scroll_data().scroll_state.h_scrollbar_dragging {
                    self.scroll_mut().scroll_state.h_scrollbar_dragging = false;
                    self.forward_to_handle(tree, id, ScrollbarAxis::Horizontal, event);
                    request_job(id, JobRequest::Paint);
                    return Some(EventResponse::Handled);
                }
            }

            Event::MouseLeave => {
                // Clear hover and drag state in one pass
                let sd = self.scroll_mut();
                let had_hover =
                    sd.scroll_state.scrollbar_hovered || sd.scroll_state.h_scrollbar_hovered;
                let had_drag =
                    sd.scroll_state.scrollbar_dragging || sd.scroll_state.h_scrollbar_dragging;
                sd.scroll_state.scrollbar_hovered = false;
                sd.scroll_state.h_scrollbar_hovered = false;
                sd.scroll_state.scrollbar_dragging = false;
                sd.scroll_state.h_scrollbar_dragging = false;

                if had_hover {
                    self.forward_to_handle(tree, id, ScrollbarAxis::Vertical, event);
                    self.forward_to_handle(tree, id, ScrollbarAxis::Horizontal, event);
                }
                if had_hover || had_drag {
                    request_job(id, JobRequest::Paint);
                }
            }

            _ => {}
        }

        None
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_scrollbar_click(
        &mut self,
        tree: &mut Tree,
        id: WidgetId,
        bounds: Rect,
        axis: ScrollbarAxis,
        x: f32,
        y: f32,
        event: &Event,
    ) -> Option<EventResponse> {
        let sd = self.scroll_data();
        let needs_other = match axis {
            ScrollbarAxis::Vertical => sd.scroll_state.needs_horizontal_scrollbar(),
            ScrollbarAxis::Horizontal => sd.scroll_state.needs_vertical_scrollbar(),
        };
        let handle_rect =
            sd.scroll_state
                .scrollbar_handle_rect(axis, bounds, &sd.metrics, needs_other);
        let hit_area = sd
            .scroll_state
            .scrollbar_hit_area(axis, bounds, &sd.metrics, needs_other);
        // The handle paints wider on hover (hover_width); accept drags across
        // that full width, not just the resting-width strip
        let handle_hit = widen_across_axis(axis, handle_rect, hit_area);

        if handle_hit.contains(x, y) {
            // Start dragging handle
            let sd = self.scroll_mut();
            sd.scroll_state.stop_momentum();
            sd.scroll_state.set_dragging(axis, true);
            let (pos, offset) = match axis {
                ScrollbarAxis::Vertical => (y, sd.scroll_state.offset_y),
                ScrollbarAxis::Horizontal => (x, sd.scroll_state.offset_x),
            };
            sd.scroll_state.set_drag_start(axis, pos, offset);

            // Forward event to handle container for pressed state
            self.forward_to_handle(tree, id, axis, event);

            request_job(id, JobRequest::Paint);
            return Some(EventResponse::Handled);
        } else if hit_area.contains(x, y) {
            // Click on track - jump to position
            self.scroll_mut().scroll_state.stop_momentum();
            let sd = self.scroll_data();
            let track_rect =
                sd.scroll_state
                    .scrollbar_track_rect(axis, bounds, &sd.metrics, needs_other);
            let (track_size, handle_size, click_pos) = match axis {
                ScrollbarAxis::Vertical => {
                    let handle_size =
                        sd.scroll_state
                            .scrollbar_handle_size(axis, track_rect.height, &sd.metrics);
                    (
                        track_rect.height,
                        handle_size,
                        y - track_rect.y - handle_size / 2.0,
                    )
                }
                ScrollbarAxis::Horizontal => {
                    let handle_size =
                        sd.scroll_state
                            .scrollbar_handle_size(axis, track_rect.width, &sd.metrics);
                    (
                        track_rect.width,
                        handle_size,
                        x - track_rect.x - handle_size / 2.0,
                    )
                }
            };
            let available = track_size - handle_size;
            if available > 0.0 {
                let ratio = (click_pos / available).clamp(0.0, 1.0);
                let sd = self.scroll_mut();
                let offset = ratio * sd.scroll_state.max_scroll(axis);
                sd.scroll_state.set_offset(axis, offset);
                request_job(id, JobRequest::Paint);
                tree.mark_hover_stale(id);
            }
            return Some(EventResponse::Handled);
        }

        None
    }

    fn handle_scrollbar_drag(
        &mut self,
        id: WidgetId,
        bounds: Rect,
        axis: ScrollbarAxis,
        pos: f32,
    ) -> EventResponse {
        let sd = self.scroll_data();
        let needs_other = match axis {
            ScrollbarAxis::Vertical => sd.scroll_state.needs_horizontal_scrollbar(),
            ScrollbarAxis::Horizontal => sd.scroll_state.needs_vertical_scrollbar(),
        };
        let track = sd
            .scroll_state
            .scrollbar_track_rect(axis, bounds, &sd.metrics, needs_other);
        let track_size = match axis {
            ScrollbarAxis::Vertical => track.height,
            ScrollbarAxis::Horizontal => track.width,
        };
        let handle_size = sd
            .scroll_state
            .scrollbar_handle_size(axis, track_size, &sd.metrics);
        let available = track_size - handle_size;

        if available > 0.0 {
            let (drag_start, start_offset) = sd.scroll_state.drag_start(axis);
            let delta = pos - drag_start;
            let max_scroll = sd.scroll_state.max_scroll(axis);
            let scroll_delta = (delta / available) * max_scroll;
            let new_offset = (start_offset + scroll_delta).clamp(0.0, max_scroll);
            self.scroll_mut().scroll_state.set_offset(axis, new_offset);
            // Scrollbar dragging needs Animation + Paint for smooth updates
            request_job(id, JobRequest::Animation(RequiredJob::Paint));
        }

        EventResponse::Handled
    }

    #[allow(clippy::too_many_arguments)]
    fn update_scrollbar_hover(
        &mut self,
        tree: &mut Tree,
        id: WidgetId,
        bounds: Rect,
        axis: ScrollbarAxis,
        at: Option<Point>,
        _event: &Event,
    ) -> bool {
        let sd = self.scroll_data();
        let needs_other = match axis {
            ScrollbarAxis::Vertical => sd.scroll_state.needs_horizontal_scrollbar(),
            ScrollbarAxis::Horizontal => sd.scroll_state.needs_vertical_scrollbar(),
        };
        let hit_area = sd
            .scroll_state
            .scrollbar_hit_area(axis, bounds, &sd.metrics, needs_other);
        let handle_rect =
            sd.scroll_state
                .scrollbar_handle_rect(axis, bounds, &sd.metrics, needs_other);
        // Hover follows the same widened area the drag hit-test uses
        let handle_hit = widen_across_axis(axis, handle_rect, hit_area);

        let mut needs_repaint = false;
        let is_track_hovered = hit_area.contains_at(at);
        let is_hovered = handle_hit.contains_at(at);

        // Update track and handle hover state in one borrow
        let sd = self.scroll_mut();
        let was_track_hovered = sd.scroll_state.is_track_hovered(axis);
        sd.scroll_state.set_track_hovered(axis, is_track_hovered);
        if was_track_hovered != is_track_hovered {
            needs_repaint = true;
        }
        let was_hovered = sd.scroll_state.is_handle_hovered(axis);
        sd.scroll_state.set_handle_hovered(axis, is_hovered);
        if was_hovered != is_hovered {
            needs_repaint = true;
        }

        // A synthetic enter and leave rather than the move itself: hover is
        // decided above against the widened hit area, and the handle deciding
        // it again against its own narrow rect would disagree with the
        // scrollbar that just widened for the pointer.
        if is_hovered && !was_hovered {
            // The centre of the handle: a point it holds whatever part of the
            // widened area the pointer is actually over.
            let enter = Event::mouse_enter(
                handle_rect.x + handle_rect.width / 2.0,
                handle_rect.y + handle_rect.height / 2.0,
            );
            self.forward_to_handle(tree, id, axis, &enter);
        } else if !is_hovered && was_hovered {
            self.forward_to_handle(tree, id, axis, &Event::MouseLeave);
        }

        needs_repaint
    }

    /// A finger landing on the content, and whatever ends the press it landed
    /// on — the half of a content drag that happens on the way *down* the
    /// tree.
    ///
    /// Down, because the watch has to be armed before a child takes the press
    /// and ended before a child's `Handled` can hide the release. What it
    /// arms is only a distance being watched: it answers `None` and the press
    /// goes on down the tree unchanged, and is still the child's until
    /// [`claim_the_content_drag`](Self::claim_the_content_drag) buys it.
    ///
    /// Runs after [`handle_scrollbar_event`](Self::handle_scrollbar_event) and
    /// therefore never sees a press the scrollbar took, which is why nothing
    /// here has to ask what kind of pointer is dragging a handle: a finger
    /// grabs the scrollbar exactly as a mouse does. What it does ask is
    /// [`PointerKind`], because a mouse dragging the *content* must go on
    /// doing nothing — drag-select inside a scrollable is what a content
    /// drag-scroll would cost (#429).
    ///
    /// Only called on a scroller, because that is the only kind of container
    /// with scroll state to read — `Container::event` asks once for this and
    /// the scrollbar both.
    pub(super) fn watch_for_a_content_drag(
        &mut self,
        id: WidgetId,
        hit: &HitContext,
        event: &Event,
        now: EventInstant,
    ) -> Option<EventResponse> {
        match event {
            Event::MouseDown {
                at: Some(at),
                button: MouseButton::Left,
                pointer: PointerKind::Finger,
                ..
            } if hit.contains(Some(*at)) && self.has_room_to_scroll() => {
                let drag = ContentDrag::landed(hit.rebase(*at));
                // A finger on moving content is asking it to stop, and that is
                // not a tap: the gesture is the scroller's from the first
                // event, so nothing below ever sees the press and no slop is
                // spent buying what is already owned.
                if self.scroll_data().scroll_state.should_apply_momentum() {
                    let sd = self.scroll_mut();
                    sd.scroll_state.stop_momentum();
                    sd.scroll_state.begin_gesture();
                    sd.scroll_state.content_drag = Some(ContentDrag {
                        scrolling: true,
                        ..drag
                    });
                    request_job(id, JobRequest::Paint);
                    return Some(EventResponse::Handled);
                }
                self.scroll_mut().scroll_state.content_drag = Some(drag);
                // The press is still the child's. All that has happened is
                // that there is now a distance being watched.
                None
            }

            // Whatever ends the press ends the drag. A release hands a live
            // one to the momentum — the same handoff `ScrollEnd` makes for a
            // touchpad — and a leave does not, because a gesture taken away is
            // not a gesture thrown.
            Event::MouseUp {
                button: MouseButton::Left,
                ..
            } => {
                let drag = self.scroll_mut().scroll_state.content_drag.take()?;
                drag.scrolling.then(|| self.hand_off_to_momentum(id, now))
            }

            Event::MouseLeave => {
                self.scroll_mut().scroll_state.content_drag = None;
                None
            }

            _ => None,
        }
    }

    /// The finger this scroller is watching, if one has landed on its content.
    ///
    /// `Container::event` asks before calling [`claim_the_content_drag`](Self::claim_the_content_drag)
    /// at all, and again to tell the gesture it has already won from the one
    /// it has not: the first is handled before the children and the second
    /// after them.
    pub(super) fn watched_content_drag(&self) -> Option<ContentDrag> {
        match self.scroll_axis {
            ScrollAxis::None => None,
            _ => self.scroll_data().scroll_state.content_drag,
        }
    }

    /// The move that makes a watched press this scroller's drag, and every
    /// move after it.
    ///
    /// Asked after the children while the gesture is still anybody's, because
    /// the innermost scroller that can move has to decide first: a list inside
    /// a page takes the finger, and the page takes it only where the list is
    /// not, or cannot move. That is the order the wheel is already resolved
    /// in, where the innermost scroller's `Handled` ends the dispatch before
    /// an ancestor is asked, and the order Flutter, Android and GTK all give a
    /// nested drag (#437).
    ///
    /// Asked *before* them once the gesture is this scroller's: claimed is
    /// claimed, nothing below can take it back, and a drag that went on
    /// walking the subtree it is scrolling would pay for every widget in it
    /// once a frame.
    ///
    /// Why the tree carries the answer rather than `Handled` is on
    /// `Tree::a_scroller_is_dragging_its_content`.
    pub(super) fn claim_the_content_drag(
        &mut self,
        tree: &mut Tree,
        id: WidgetId,
        hit: &HitContext,
        event: &Event,
        now: EventInstant,
    ) -> Option<EventResponse> {
        match event {
            Event::MouseMove {
                at: Some(at),
                pointer: PointerKind::Finger,
                ..
            } => {
                // A scroller below took it, so stop watching the press. A
                // watch kept alive would claim the moment the finger wandered
                // outside this box, where the children are no longer asked at
                // all.
                if tree.a_scroller_below_took_the_drag() {
                    self.scroll_mut().scroll_state.content_drag = None;
                    return None;
                }
                let axis = self.scroll_axis;
                let was = self.scroll_data().scroll_state.content_drag?;
                let mut drag = ContentDrag {
                    last: hit.rebase(*at),
                    ..was
                };
                let travel = drag.travel(axis);
                let slop = tree.touch_slop();
                let crossed_here = !was.scrolling && travel >= slop;
                drag.scrolling |= crossed_here;
                if !drag.scrolling {
                    self.scroll_mut().scroll_state.content_drag = Some(drag);
                    return None;
                }

                // What this move is worth. Ordinarily the step since the last
                // one; on the move that crosses the slop, the part of the
                // travel beyond it — the slop is spent, and the rest is
                // already scroll.
                //
                // Not the whole move, which would jump the content by the
                // threshold, and not nothing either: a compositor coalesces
                // motion to one event per frame (`push_event`), so a fast
                // swipe crosses the slop and a hundred pixels in the same
                // event, and dropping all of it would leave the content
                // trailing the finger by that distance for the rest of the
                // gesture. Android subtracts the slop from the first delta for
                // this reason.
                let (dx, dy) = if crossed_here {
                    self.take_the_press_back(tree, id);
                    self.scroll_mut().scroll_state.begin_gesture();
                    let beyond = (travel - slop) / travel;
                    let (ox, oy) =
                        axis.along(drag.last.x - was.origin.x, drag.last.y - was.origin.y);
                    (ox * beyond, oy * beyond)
                } else {
                    (drag.last.x - was.last.x, drag.last.y - was.last.y)
                };
                self.scroll_mut().scroll_state.content_drag = Some(drag);

                // The content follows the finger: down the glass is back up
                // the list. A move the content cannot answer — a finger held
                // past the end — asks for no frame, as the wheel path does not
                // either.
                if self.apply_scroll(-dx, -dy, ScrollSource::Finger, now) {
                    request_job(id, JobRequest::Paint);
                }
                tree.a_scroller_is_dragging_its_content();
                Some(EventResponse::Handled)
            }

            _ => None,
        }
    }

    /// Whether this scroller has anywhere to go on the axes it scrolls.
    ///
    /// A declaration is not an overflow: a list that happens to fit must not
    /// take a tap away from what is in it, and a drag it cannot answer is one
    /// it should never have claimed. The wheel path says the same thing by
    /// consuming only what `apply_scroll` moved.
    fn has_room_to_scroll(&self) -> bool {
        if self.scroll_axis == ScrollAxis::None {
            return false;
        }
        let state = &self.scroll_data().scroll_state;
        let (x, y) = self
            .scroll_axis
            .along(state.max_scroll_x(), state.max_scroll_y());
        x > 0.0 || y > 0.0
    }

    /// The finger lifted: the glide begins here, and asks for the frames to
    /// run it if it has any speed to spend.
    ///
    /// One place, because a touchpad's `ScrollEnd` and a finger's release are
    /// the same moment told by two devices — and a change to what a lift does
    /// that reached only one of them would leave a flick coasting and a drag
    /// stopping dead. A touchpad's end comes here only from the scroller that
    /// owns it (`ScrollState::owns_gesture_end`); a finger's drag is owned by
    /// the scroller that claimed it, so its release needs no such test.
    pub(super) fn hand_off_to_momentum(
        &mut self,
        id: WidgetId,
        now: EventInstant,
    ) -> EventResponse {
        let sd = self.scroll_mut();
        sd.scroll_state.end_gesture(now);
        if sd.scroll_state.should_apply_momentum() {
            request_job(id, JobRequest::Animation(RequiredJob::Paint));
        }
        EventResponse::Handled
    }

    /// The press this scroller just took from its children is void: tell them
    /// so, and give up its own hover and press with it — a finger that is
    /// scrolling is not hovering anything, and nothing under it is being held
    /// down.
    ///
    /// `MouseLeave` is how a press ends without activating anything —
    /// `pointer_left` drops `PRESSED` and cancels the ripple rather than
    /// completing it, and the `MouseUp` arm's `is_pressed` guard is what makes
    /// the real release that follows fire nothing. It is the same event the
    /// compositor's own `wl_touch.cancel` is folded into, for the same reason.
    fn take_the_press_back(&mut self, tree: &mut Tree, id: WidgetId) {
        for &child_id in self.children_source.get() {
            tree.with_widget_mut(child_id, |child, child_id, tree| {
                child.event(tree, child_id, &Event::MouseLeave)
            });
        }
        self.pointer_left(tree, id);
    }

    /// A key that scrolls, and whether it moved anything: an arrow by a line
    /// along its own axis, Page Up or Page Down by a viewport height, Home or
    /// End to the start or end of the vertical axis — the horizontal one on a
    /// scroller that has only that. A scroller at its end lets the key go on to
    /// the next one out, as Chromium's scroll chain does. With Ctrl, Alt or
    /// Super held the key is somebody else's shortcut, as Tab's default is.
    pub(super) fn scroll_by_key(
        &mut self,
        key: Key,
        modifiers: Modifiers,
        at: EventInstant,
    ) -> bool {
        if self.scroll_axis == ScrollAxis::None || modifiers.holds_a_shortcut() {
            return false;
        }
        let page = self.scroll_data().scroll_state.viewport_height;
        let horizontal_only = self.scroll_axis == ScrollAxis::Horizontal;
        // An infinite delta is the end itself, once `apply_scroll` clamps it.
        let to_an_end = |delta: f32| {
            if horizontal_only {
                (delta, 0.0)
            } else {
                (0.0, delta)
            }
        };
        let (delta_x, delta_y) = match key {
            Key::Up => (0.0, -SCROLL_PIXELS_PER_LINE),
            Key::Down => (0.0, SCROLL_PIXELS_PER_LINE),
            Key::Left => (-SCROLL_PIXELS_PER_LINE, 0.0),
            Key::Right => (SCROLL_PIXELS_PER_LINE, 0.0),
            Key::PageUp => (0.0, -page),
            Key::PageDown => (0.0, page),
            Key::Home => to_an_end(f32::NEG_INFINITY),
            Key::End => to_an_end(f32::INFINITY),
            _ => return false,
        };
        self.apply_scroll(delta_x, delta_y, ScrollSource::Wheel, at)
    }

    /// Apply scroll delta and return true if any scrolling occurred
    pub(super) fn apply_scroll(
        &mut self,
        delta_x: f32,
        delta_y: f32,
        source: ScrollSource,
        at: crate::clock::EventInstant,
    ) -> bool {
        let axis = self.scroll_axis;
        let sd = self.scroll_mut();
        let old_x = sd.scroll_state.offset_x;
        let old_y = sd.scroll_state.offset_y;

        match axis {
            ScrollAxis::Vertical => {
                sd.scroll_state.offset_y =
                    (sd.scroll_state.offset_y + delta_y).clamp(0.0, sd.scroll_state.max_scroll_y());
            }
            ScrollAxis::Horizontal => {
                sd.scroll_state.offset_x =
                    (sd.scroll_state.offset_x + delta_x).clamp(0.0, sd.scroll_state.max_scroll_x());
            }
            ScrollAxis::Both => {
                sd.scroll_state.offset_x =
                    (sd.scroll_state.offset_x + delta_x).clamp(0.0, sd.scroll_state.max_scroll_x());
                sd.scroll_state.offset_y =
                    (sd.scroll_state.offset_y + delta_y).clamp(0.0, sd.scroll_state.max_scroll_y());
            }
            ScrollAxis::None => return false,
        }

        // Only a continuous source has a gesture to measure. Both of them do,
        // and both end with an `axis_stop`; a wheel has neither.
        if source.is_continuous() {
            let dt_ms = sd
                .scroll_state
                .last_scroll_time
                .map(|t| at.duration_since(t).as_secs_f32() * 1000.0);
            let (sample_x, sample_y) = axis.along(delta_x, delta_y);
            sd.scroll_state
                .record_gesture_sample(sample_x, sample_y, dt_ms);
            sd.scroll_state.last_scroll_time = Some(at);
        }

        let moved = old_x != sd.scroll_state.offset_x || old_y != sd.scroll_state.offset_y;
        if source.is_continuous() {
            sd.scroll_state.note_sample(axis, delta_x, delta_y, moved);
        }
        moved
    }
}

/// Where a scrollbar's hover widening turns about: a vertical bar grows
/// leftwards from its right edge, a horizontal one upwards from its bottom.
fn scrollbar_scale_pivot(axis: ScrollbarAxis) -> Pivot {
    match axis {
        ScrollbarAxis::Vertical => Pivot::RIGHT,
        ScrollbarAxis::Horizontal => Pivot::BOTTOM,
    }
}

/// The widening itself: across the axis the bar runs along, never along it.
fn scrollbar_scale_transform(axis: ScrollbarAxis, scale: f32) -> Transform {
    match axis {
        ScrollbarAxis::Vertical => Transform::scale_xy(scale, 1.0),
        ScrollbarAxis::Horizontal => Transform::scale_xy(1.0, scale),
    }
}

/// The transform a scrollbar container is painted with: where it sits, and the
/// widening turned about its outer edge.
///
/// The scale is applied here rather than declared on the track and handle, so
/// their own bounds stay the resting strip however wide they are drawn. What
/// undoes it is `Container::forward_to_handle`, about the same point — which is
/// the only reason the width a hover adds can answer a press at all.
fn scrollbar_paint_transform(
    axis: ScrollbarAxis,
    scale: f32,
    position: (f32, f32),
    local: Rect,
) -> Transform {
    let (pivot_x, pivot_y) = scrollbar_scale_pivot(axis).resolve(local);
    Transform::translate(position.0, position.1)
        .then(&Transform::translate(pivot_x, pivot_y))
        .then(&scrollbar_scale_transform(axis, scale))
        .then(&Transform::translate(-pivot_x, -pivot_y))
}

/// The handle's interactive rect: its extent along the scroll axis, widened
/// across the axis to the hit area (which spans the hover-expanded width).
fn widen_across_axis(axis: ScrollbarAxis, handle: Rect, hit_area: Rect) -> Rect {
    match axis {
        ScrollbarAxis::Vertical => Rect::new(hit_area.x, handle.y, hit_area.width, handle.height),
        ScrollbarAxis::Horizontal => Rect::new(handle.x, hit_area.y, handle.width, hit_area.height),
    }
}
