//! ZStack layout that stacks children on top of each other.

use crate::reactive::{IntoSignal, Prop};
#[cfg(test)]
use crate::tree::Tree;
use crate::tree::{LayoutCtx, WidgetId};
use crate::widgets::LayoutHints;

use super::{Alignment, Constraints, Layout, Size};

/// Layout that places all children at the same position, stacking them along
/// the Z axis. Later children appear on top, and a pointer event is offered to
/// them first: one that draws or listens where the point is covers the ones
/// beneath it, and one that only lays out does not.
///
/// # Sizing
///
/// The stack takes the size of its largest child — but a child that declares
/// [`fill()`](super::fill) on an axis **follows** the stack instead of leading
/// it: it never contributes to that axis, and it is laid out against the size
/// the other children established.
///
/// That is how a decoration is sized to its sibling without measuring
/// anything:
///
/// ```
/// use guido::prelude::*;
///
/// container()
///     .layout(ZStack::new())
///     // Background: exactly as wide and tall as the label below
///     .child(container().width(fill()).height(fill()).background(Color::RED))
///     // Content: leads, so the stack is as big as this text
///     .child(text("hello"));
/// ```
///
/// Both axes are decided independently, which is what makes the common bar
/// case work: a child with only `.height(fill())` still leads the width.
///
/// When *every* child fills an axis there is nothing to follow, and the stack
/// takes all the space it was offered on that axis — or, on an axis with no
/// maximum, the size of its largest child.
///
/// A hidden child takes no part in any of this, as it takes no space in a
/// [`Flex`](super::Flex): a stack whose only leader is hidden has nothing to
/// follow either. Nor does a child
/// [out of flow](crate::widgets::Container::out_of_flow), which is how a
/// panel wider than its island comes out of it without widening the stack.
///
/// A child on its way out — removed from a dynamic children list and playing
/// the exit it declared with
/// [`exiting_to`](crate::animation::Animated::exiting_to) — leads only an axis
/// no staying child leads. So a stack that sizes to its content starts moving
/// toward the view that replaces the leaving one on the first frame after the
/// swap, and a view removed with nothing in its place fades out at the size it
/// had. The leaving child is still laid out at its own size, placed by its
/// alignment and painted, and a leaving follower still follows the stack's
/// size. When the exit settles nothing moves, since nothing was following it.
///
/// # Positioning
///
/// Every child is placed by an [`Alignment`]: the stack's own, set with
/// [`align`](Self::align), or one the child declares for itself with
/// [`align_self`](crate::widgets::Container::align_self). The stack's is the
/// top start until it says otherwise, and a child that says nothing takes the
/// stack's — so a stack nobody aligns puts every child at its origin.
///
/// ```
/// use guido::prelude::*;
///
/// container()
///     .layout(ZStack::new().align(Alignment::CENTER))
///     // Leads: the stack is as big as this, and it fills the stack
///     .child(container().width(40).height(40).background(Color::BLUE))
///     // Centred over it, as the stack says
///     .child(text("3"))
///     // A badge on the top-right corner, as it says itself
///     .child(
///         container()
///             .width(8)
///             .height(8)
///             .corners(4)
///             .background(Color::RED)
///             .align_self(Alignment::TOP_END),
///     );
/// ```
///
/// A child is offered up to the stack's size and held to none of it, as
/// Flutter's `Stack` does by default, so even in a stack with an exact size a
/// child that sizes to its content keeps that size. A child narrower than the
/// stack has free space to be placed in, and the alignment says where; a child
/// that follows the stack on an axis is laid out at the stack's size there, so
/// it has none and stays where the stack is. A child larger than the stack on
/// an axis is shared out the same way, so `CENTER` overhangs both edges
/// equally, as Flutter's `Stack` and SwiftUI's `ZStack` do. A child is larger
/// than the stack where its length is [`natural()`](super::natural), since
/// every other length is cut to what the stack offers:
///
/// ```
/// use guido::prelude::*;
///
/// container()
///     .width(100)
///     .overflow(Overflow::Hidden)
///     .layout(ZStack::new().align(Alignment::CENTER))
///     // 160 wide in a stack of 100: 30 past each side, cut off there
///     .child(
///         container()
///             .width(natural())
///             .child(container().width(160).height(20)),
///     );
/// ```
#[derive(Default)]
pub struct ZStack {
    align: Prop<Alignment>,
    /// Scratch buffer for per-child fill hints, reused across layouts.
    hints: Vec<LayoutHints>,
}

impl ZStack {
    /// Create a new z-stack layout
    pub fn new() -> Self {
        Self::default()
    }

    /// Where every child sits in the stack, unless it declares its own with
    /// [`align_self`](crate::widgets::Container::align_self). Top start by
    /// default.
    pub fn align<M>(mut self, alignment: impl IntoSignal<Alignment, M>) -> Self {
        self.align = alignment.into_prop();
        self
    }
}

impl Layout for ZStack {
    fn layout(
        &mut self,
        ctx: &mut LayoutCtx,
        children: &[WidgetId],
        constraints: Constraints,
        origin: (f32, f32),
    ) -> Size {
        self.hints.clear();
        self.hints.extend(children.iter().map(|&child_id| {
            let tree = ctx.tree_ref();
            let mut hints = tree
                .with_widget(child_id, |w| w.layout_hints())
                .unwrap_or_default();
            // Leaving the stack is being removed from it. A child exiting
            // because a row around the stack was removed leaves with the
            // stack, and goes on leading it (#891).
            hints.leaving =
                hints.leaving && tree.row_of(child_id).is_none_or(|row| row == child_id);
            hints
        }));

        // Pass 1: children that don't fill an axis establish the stack size on
        // that axis. A child that fills both can only follow, so it is left
        // for pass 2 — laying it out here would just be thrown away.
        //
        // A child on its way out leads only where nothing staying does, so
        // the stack moves toward the view that replaces it at once, and keeps
        // its size when nothing does.
        let (mut staying, mut leaving) = (Leaders::default(), Leaders::default());
        // An axis with no maximum and nothing to lead it has no space to take
        // either, and the stack is as big as its children there — so a child
        // that fills both axes has to be measured after all. A hidden child
        // leads nothing.
        let unled = |max: f32, leads: fn(&LayoutHints) -> bool| {
            !max.is_finite() && !self.hints.iter().any(|h| !h.hidden && leads(h))
        };
        let measure_followers = unled(constraints.max_width, |h| !h.fill_width)
            || unled(constraints.max_height, |h| !h.fill_height);
        let mut largest = Size::zero();
        // Leaders are offered the stack's size, not held to it.
        let loose = Constraints::loose(constraints.max_size());

        for (i, &child_id) in children.iter().enumerate() {
            let hints = self.hints[i];
            if hints.fill_width && hints.fill_height && !measure_followers {
                continue;
            }
            // A child that follows on an axis is placed in pass 2, once the
            // stack's size is known, so here it is read — unless this pass
            // last placed it where the stack first offers it, the guess being
            // that it will be again. Pass 2 finds it placed when it is, and
            // lays out nothing. One never placed is read: a follower is more
            // often given the stack's size than what the stack was offered.
            let follows = hints.fill_width || hints.fill_height;
            let tree = ctx.tree_ref();
            let child_size = if follows
                && (tree.left_its_first_offer(child_id) || tree.placed_under(child_id).is_none())
            {
                ctx.measure_child(child_id, loose)
            } else {
                ctx.layout_child(child_id, loose)
            };
            let Some(child_size) = child_size else {
                continue;
            };
            // Laid out all the same, so it hears its visibility change; but
            // hidden is `display: none`, and it leads nothing.
            if hints.hidden {
                continue;
            }
            largest.width = largest.width.max(child_size.width);
            largest.height = largest.height.max(child_size.height);
            let leaders = if hints.leaving {
                &mut leaving
            } else {
                &mut staying
            };
            leaders.lead(child_size, hints);
        }
        let led = staying.or(leaving);

        // Nothing leads this axis: there is no sibling size to follow, so the
        // stack takes the space it was offered — or, with none to offer, the
        // size of its children.
        let unled_extent = |max: f32, largest: f32| if max.is_finite() { max } else { largest };
        let stack = Size::new(
            led.width
                .unwrap_or_else(|| unled_extent(constraints.max_width, largest.width)),
            led.height
                .unwrap_or_else(|| unled_extent(constraints.max_height, largest.height)),
        );
        let size = constraints.constrain(stack);

        // Pass 2: followers are placed against the stack size — tight on the
        // axes they fill, loose on the axes they lead.
        for (i, &child_id) in children.iter().enumerate() {
            let hints = self.hints[i];
            if !hints.fill_width && !hints.fill_height {
                continue;
            }
            // A child that leads one axis was read in pass 1 at what the
            // stack was offered. Only a change on the axis it follows can
            // alter its layout: on the axis it leads, the max shrinks at most
            // down to the size it reported, which cannot change a layout that
            // already fit. So unless that changed it is placed as it was read.
            let leads_an_axis = !hints.fill_width || !hints.fill_height;
            let followed_size_changed = (hints.fill_width && size.width != constraints.max_width)
                || (hints.fill_height && size.height != constraints.max_height);
            let placed_under = if leads_an_axis && !followed_size_changed {
                loose
            } else {
                Constraints::following(hints, size, size)
            };
            ctx.tree().note_first_offer(child_id, loose, placed_under);
            ctx.layout_child(child_id, placed_under);
        }

        // A follower was laid out at the stack's size on the axes it fills,
        // so there is no free space for a plain alignment to share there.
        //
        // The children are drawn over one another, so each needs all of its
        // own: the stack is as small as the largest of them can be.
        let stack_align = self.align.get_or(Alignment::default());
        let mut least = Size::zero();
        for (i, &child_id) in children.iter().enumerate() {
            let child_size = ctx.tree_ref().cached_size(child_id).unwrap_or_default();
            let (dx, dy) = self.hints[i]
                .align_self
                .unwrap_or(stack_align)
                .offset(size, child_size);
            ctx.tree()
                .set_origin(child_id, origin.0 + dx, origin.1 + dy);
            // Nor does a leaving child hold open the least it can be, where
            // something staying leads.
            let child = ctx.tree_ref().minimum(child_id).unwrap_or_default();
            let leaving = self.hints[i].leaving;
            if !(leaving && staying.width.is_some()) {
                least.width = least.width.max(child.width);
            }
            if !(leaving && staying.height.is_some()) {
                least.height = least.height.max(child.height);
            }
        }
        ctx.set_minimum(least);

        size
    }

    fn lone_child(&self) -> Alignment {
        self.align.get_or(Alignment::default())
    }
}

/// The size the children that lead an axis give the stack there, on the axes
/// any of them led.
#[derive(Default, Clone, Copy)]
struct Leaders {
    width: Option<f32>,
    height: Option<f32>,
}

impl Leaders {
    /// A child of `size` leads every axis it does not fill.
    fn lead(&mut self, size: Size, hints: LayoutHints) {
        let grow = |led: Option<f32>, by: f32| Some(led.map_or(by, |led| led.max(by)));
        if !hints.fill_width {
            self.width = grow(self.width, size.width);
        }
        if !hints.fill_height {
            self.height = grow(self.height, size.height);
        }
    }

    /// These leaders, and `others` on an axis none of these led.
    fn or(self, others: Self) -> Self {
        Self {
            width: self.width.or(others.width),
            height: self.height.or(others.height),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Alignment, Flex, fill};
    use crate::widgets::container;

    /// Lay out `widget` and return the tree plus the root id.
    fn layout_root(
        widget: crate::widgets::Container,
        constraints: Constraints,
    ) -> (Tree, WidgetId) {
        let mut tree = Tree::new();
        let id = tree.register(Box::new(widget));
        tree.with_widget_mut(id, |w, id, tree| w.register_children(tree, id));
        tree.layout_widget(id, constraints);
        (tree, id)
    }

    fn child_size(tree: &Tree, root: WidgetId, index: usize) -> Size {
        let child = tree.get_children(root)[index];
        tree.cached_size(child).expect("child was laid out")
    }

    /// A stack is as small as the least of its children allows, and no
    /// smaller: they are drawn over one another, so each needs all of its own.
    #[test]
    fn a_stack_records_its_largest_minimum() {
        let offered = Constraints::new(0.0, 0.0, 400.0, 400.0);
        let (tree, root) = layout_root(
            container()
                .layout(ZStack::new())
                .child(container().width(30.0).height(50.0))
                .child(container().width(50.0).height(20.0)),
            offered,
        );
        assert_eq!(tree.minimum(root), Some(Size::new(50.0, 50.0)));
    }

    /// A filling child follows the size its sibling established instead of
    /// expanding to all the available space — the whole point of the layout:
    /// decorations sized to their sibling without a measure round-trip.
    #[test]
    fn filling_child_follows_its_sibling() {
        let root = container()
            .layout(ZStack::new())
            .child(container().width(fill()).height(fill()))
            .child(container().width(80).height(20));

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, 400.0));

        assert_eq!(tree.cached_size(id), Some(Size::new(80.0, 20.0)));
        assert_eq!(
            child_size(&tree, id, 0),
            Size::new(80.0, 20.0),
            "the follower must take the leader's size, not the 400x400 offered"
        );
        assert_eq!(tree.get_origin(tree.get_children(id)[0]), Some((0.0, 0.0)));
        assert_eq!(tree.get_origin(tree.get_children(id)[1]), Some((0.0, 0.0)));
    }

    /// Axes are decided independently: the bar case, where the content fills
    /// the bar height yet still dictates the width of the visualizer behind
    /// it.
    #[test]
    fn axes_are_decided_independently() {
        let root = container()
            .layout(ZStack::new())
            // Background follows both axes
            .child(container().width(fill()).height(fill()))
            // Content fills the bar height but leads the width
            .child(container().width(60).height(fill()));

        // Tight height (a bar row), loose width
        let (tree, id) = layout_root(root, Constraints::new(0.0, 34.0, 400.0, 34.0));

        assert_eq!(tree.cached_size(id), Some(Size::new(60.0, 34.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(60.0, 34.0));
        assert_eq!(child_size(&tree, id, 1), Size::new(60.0, 34.0));
    }

    /// With no leader on an axis there is no sibling size to follow, so the
    /// stack keeps the pre-follow behaviour: it takes what it was offered.
    #[test]
    fn all_followers_fall_back_to_the_available_space() {
        let root = container()
            .layout(ZStack::new())
            .child(container().width(fill()).height(fill()))
            .child(container().width(fill()).height(fill()));

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, 200.0));

        assert_eq!(tree.cached_size(id), Some(Size::new(400.0, 200.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(400.0, 200.0));
        assert_eq!(child_size(&tree, id, 1), Size::new(400.0, 200.0));
    }

    /// A hidden child takes no space, as `display: none` takes none: it does
    /// not lead the stack, so the stack and its follower keep what was offered.
    #[test]
    fn a_hidden_child_takes_no_part_in_the_size() {
        let root = container()
            .layout(ZStack::new())
            .child(container().width(fill()).height(fill()))
            .child(container().visible(false).width(10).height(10));

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, 200.0));

        assert_eq!(tree.cached_size(id), Some(Size::new(400.0, 200.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(400.0, 200.0));
    }

    /// On an axis with no maximum a hidden child is no leader either, so the
    /// follower is measured and the stack is as tall as its content.
    #[test]
    fn a_hidden_child_does_not_lead_an_unbounded_axis() {
        let root = container()
            .layout(ZStack::new())
            .child(
                container()
                    .width(fill())
                    .height(fill())
                    .child(container().width(20).height(30)),
            )
            .child(container().visible(false).width(10).height(10));

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, f32::INFINITY));

        assert_eq!(tree.cached_size(id), Some(Size::new(400.0, 30.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(400.0, 30.0));
    }

    /// The hidden child is still laid out, so showing it is heard: the stack
    /// follows the overlay while it shows, and the space offered while not.
    #[test]
    fn an_overlay_shown_and_hidden_again_leads_only_while_shown() {
        let shown = crate::reactive::create_signal(false);
        let mut tree = Tree::new();
        let root = tree.register(Box::new(
            container()
                .layout(ZStack::new())
                .child(container().width(fill()).height(fill()))
                .child(container().visible(shown).width(10).height(10)),
        ));
        tree.with_widget_mut(root, |w, id, t| w.register_children(t, id));
        let frame = |tree: &mut Tree| {
            crate::jobs::pump_and_layout(tree, root, Constraints::new(0.0, 0.0, 400.0, 200.0))
                .expect("the root is registered")
        };

        assert_eq!(frame(&mut tree), Size::new(400.0, 200.0));
        shown.set(true);
        assert_eq!(frame(&mut tree), Size::new(10.0, 10.0));
        shown.set(false);
        assert_eq!(frame(&mut tree), Size::new(400.0, 200.0));
    }

    /// `widget`, with a 300 ms fade to play when it is removed.
    fn fading(widget: crate::widgets::Container) -> crate::widgets::Container {
        use crate::animation::{Animate, TimingFunction, Transition};
        widget.opacity(
            1.0f32
                .transition(Transition::new(300.0, TimingFunction::Linear))
                .exiting_to(0.0f32),
        )
    }

    /// A box of `width` × `height` that fades out when it is removed.
    fn leaving(width: f32, height: f32) -> crate::widgets::Container {
        fading(container().width(width).height(height))
    }

    /// Ask the root's `index`th child what the reconciler asks it, inside a
    /// frame, and lay the stack out again at `constraints`.
    fn reconcile_child(
        tree: &mut Tree,
        root: WidgetId,
        index: usize,
        constraints: Constraints,
        ask: impl FnOnce(&mut dyn crate::widgets::Widget, WidgetId, &mut Tree),
    ) {
        let child = tree.get_children(root)[index];
        tree.set_frame_instant(Some(std::time::Instant::now()));
        tree.with_widget_mut(child, |w, id, t| ask(w, id, t));
        tree.set_frame_instant(None);
        tree.mark_needs_layout(root);
        tree.layout_widget(root, constraints);
    }

    /// Begin the exit of the root's `index`th child, as the reconciler does
    /// when its key goes.
    fn leave(tree: &mut Tree, root: WidgetId, index: usize, constraints: Constraints) {
        reconcile_child(tree, root, index, constraints, |w, id, t| {
            assert!(w.begin_exit(t, id), "the child declares an exit");
        });
    }

    /// A child on its way out does not hold the stack open: the stack is the
    /// size of the child that stays, and the leaving one keeps its own size,
    /// placed by the stack's alignment against the stack's new size.
    #[test]
    fn a_leaving_child_does_not_lead_the_size() {
        let offered = Constraints::new(0.0, 0.0, 400.0, 400.0);
        let (mut tree, id) = layout_root(
            container()
                .layout(ZStack::new().align(Alignment::TOP_CENTER))
                .child(leaving(300.0, 40.0))
                .child(container().width(100).height(30)),
            offered,
        );
        assert_eq!(tree.cached_size(id), Some(Size::new(300.0, 40.0)));

        leave(&mut tree, id, 0, offered);
        assert_eq!(tree.cached_size(id), Some(Size::new(100.0, 30.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(300.0, 40.0));
        assert_eq!(
            tree.get_origin(tree.get_children(id)[0]),
            Some((-100.0, 0.0))
        );
        assert_eq!(
            tree.minimum(id),
            Some(Size::new(100.0, 30.0)),
            "and it holds no minimum open either"
        );
    }

    /// With nothing staying, what is leaving is all there is to be sized by:
    /// the stack keeps its size, so the view fades out where it was.
    #[test]
    fn a_stack_whose_only_children_are_leaving_keeps_its_size() {
        let offered = Constraints::new(0.0, 0.0, 400.0, 400.0);
        let (mut tree, id) = layout_root(
            container()
                .layout(ZStack::new())
                .child(container().width(fill()).height(fill()))
                .child(leaving(300.0, 40.0)),
            offered,
        );
        leave(&mut tree, id, 1, offered);
        assert_eq!(tree.cached_size(id), Some(Size::new(300.0, 40.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(300.0, 40.0));
        assert_eq!(tree.minimum(id), Some(Size::new(300.0, 40.0)));
    }

    /// The fallback is per axis: a staying child that fills the height leads
    /// only the width, so the leaving one still leads the height.
    #[test]
    fn a_leaving_child_leads_only_the_axis_nothing_staying_leads() {
        let offered = Constraints::new(0.0, 0.0, 400.0, 400.0);
        let (mut tree, id) = layout_root(
            container()
                .layout(ZStack::new())
                .child(leaving(300.0, 40.0))
                .child(container().width(100).height(fill())),
            offered,
        );
        leave(&mut tree, id, 0, offered);
        assert_eq!(tree.cached_size(id), Some(Size::new(100.0, 40.0)));
        assert_eq!(child_size(&tree, id, 1), Size::new(100.0, 40.0));
    }

    /// A leaving follower still follows: a background on its way out shrinks
    /// with the stack rather than holding the size it had.
    #[test]
    fn a_leaving_follower_follows_the_new_size() {
        let offered = Constraints::new(0.0, 0.0, 400.0, 400.0);
        let (mut tree, id) = layout_root(
            container()
                .layout(ZStack::new())
                .child(fading(container().width(fill()).height(fill())))
                .child(leaving(300.0, 40.0))
                .child(container().width(100).height(30)),
            offered,
        );
        assert_eq!(child_size(&tree, id, 0), Size::new(300.0, 40.0));
        leave(&mut tree, id, 0, offered);
        leave(&mut tree, id, 1, offered);
        assert_eq!(tree.cached_size(id), Some(Size::new(100.0, 30.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(100.0, 30.0));
    }

    /// A child whose exit is cancelled is staying again, and leads again.
    #[test]
    fn a_child_whose_exit_is_cancelled_leads_again() {
        let offered = Constraints::new(0.0, 0.0, 400.0, 400.0);
        let (mut tree, id) = layout_root(
            container()
                .layout(ZStack::new())
                .child(leaving(300.0, 40.0))
                .child(container().width(100).height(30)),
            offered,
        );
        leave(&mut tree, id, 0, offered);
        assert_eq!(tree.cached_size(id), Some(Size::new(100.0, 30.0)));

        reconcile_child(&mut tree, id, 0, offered, |w, id, t| w.cancel_exit(t, id));
        assert_eq!(tree.cached_size(id), Some(Size::new(300.0, 40.0)));
    }

    /// Any widget that is exiting is leaving, not only a container: the
    /// default hints say so, so a widget of its own needs nothing more.
    #[test]
    fn a_widget_of_its_own_that_is_exiting_does_not_lead() {
        struct Exiting;
        impl crate::widgets::Widget for Exiting {
            fn layout(&mut self, _: &mut LayoutCtx, _: Constraints) -> Size {
                Size::new(300.0, 40.0)
            }
            fn paint(&self, _: &mut crate::renderer::PaintContext) {}
            fn is_exiting(&self) -> bool {
                true
            }
        }
        let (tree, id) = layout_root(
            container()
                .layout(ZStack::new())
                .child(Exiting)
                .child(container().width(100).height(30)),
            Constraints::new(0.0, 0.0, 400.0, 400.0),
        );
        assert_eq!(tree.cached_size(id), Some(Size::new(100.0, 30.0)));
    }

    /// A visible child that measures nothing still leads: being empty is not
    /// being hidden, and the stack follows it down to zero.
    #[test]
    fn a_visible_empty_child_still_leads() {
        let root = container()
            .layout(ZStack::new())
            .child(container().width(fill()).height(fill()))
            .child(container().width(0).height(0));

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, 200.0));

        assert_eq!(tree.cached_size(id), Some(Size::new(0.0, 0.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(0.0, 0.0));
    }

    /// A follower that fills both axes can position content inside the stack
    /// with its own layout — a badge pinned to the leader's right edge.
    #[test]
    fn follower_can_align_inside_the_stack() {
        let root = container()
            .layout(ZStack::new())
            .child(container().width(50).height(50))
            .child(
                container()
                    .width(fill())
                    .height(fill())
                    .layout(Flex::row().main_alignment(crate::layout::MainAlignment::End))
                    .child(container().width(4).height(4)),
            );

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, 400.0));

        assert_eq!(tree.cached_size(id), Some(Size::new(50.0, 50.0)));
        let follower = tree.get_children(id)[1];
        let badge = tree.get_children(follower)[0];
        assert_eq!(
            tree.get_origin(badge),
            Some((46.0, 0.0)),
            "the badge should sit at the right edge of the 50px leader"
        );
    }

    /// A follower is held to the stack only on the axes it fills: on the one
    /// it leads it keeps its own size, however tall the stack has to be.
    #[test]
    fn a_follower_keeps_its_own_size_on_the_axis_it_leads() {
        let root = container()
            .layout(ZStack::new())
            .child(container().width(200).height(20))
            .child(container().width(fill()).child(container().height(30)));

        let (tree, id) = layout_root(root, Constraints::new(0.0, 110.0, 400.0, 400.0));

        assert_eq!(tree.cached_size(id), Some(Size::new(200.0, 110.0)));
        assert_eq!(child_size(&tree, id, 1), Size::new(200.0, 30.0));
    }

    /// With no leader on an axis that has no maximum there is no space to
    /// take either, so the stack is as big as its children on that axis — and
    /// every follower is then laid out at that size.
    #[test]
    fn all_followers_on_an_unbounded_axis_take_their_childrens_size() {
        let root = container()
            .layout(ZStack::new())
            .child(
                container()
                    .width(fill())
                    .height(fill())
                    .child(container().width(20).height(30)),
            )
            .child(
                container()
                    .width(fill())
                    .height(fill())
                    .child(container().width(10).height(40)),
            );

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, f32::INFINITY));

        assert_eq!(tree.cached_size(id), Some(Size::new(400.0, 40.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(400.0, 40.0));
        assert_eq!(child_size(&tree, id, 1), Size::new(400.0, 40.0));
    }

    /// A leader on an unbounded axis is still followed: a background behind a
    /// label in scrolled content is as tall as the label, not its own content.
    #[test]
    fn a_follower_on_an_unbounded_axis_still_follows_its_leader() {
        let root = container()
            .layout(ZStack::new())
            .child(container().width(fill()).height(fill()))
            .child(container().width(80).height(20));

        let (tree, id) = layout_root(root, Constraints::new(0.0, 0.0, 400.0, f32::INFINITY));

        assert_eq!(tree.cached_size(id), Some(Size::new(80.0, 20.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(80.0, 20.0));
    }

    /// Lay `root` out at 400×400 a frame at a time, pumping what a write
    /// scheduled, and answer its size and where its `index`th child is.
    fn per_frame(
        root: crate::widgets::Container,
        index: usize,
    ) -> impl FnMut() -> (Size, (f32, f32)) {
        let mut tree = Tree::new();
        let id = tree.register(Box::new(root));
        tree.with_widget_mut(id, |w, id, t| w.register_children(t, id));
        move || {
            let size = crate::jobs::pump_and_layout(
                &mut tree,
                id,
                Constraints::new(0.0, 0.0, 400.0, 400.0),
            )
            .expect("the root is registered");
            let child = tree.get_children(id)[index];
            (size, tree.get_origin(child).expect("laid out"))
        }
    }

    /// The alignment a child declares is a property like any other: a write
    /// moves the child on the next frame.
    #[test]
    fn a_child_moves_when_its_own_alignment_changes() {
        let alignment = crate::reactive::create_signal(Alignment::TOP_START);
        let mut frame = per_frame(
            container()
                .width(100)
                .height(60)
                .layout(ZStack::new())
                .child(container().width(40).height(20).align_self(alignment)),
            0,
        );
        assert_eq!(frame().1, (0.0, 0.0));
        alignment.set(Alignment::BOTTOM_END);
        assert_eq!(frame().1, (60.0, 40.0));
    }

    /// And so is the stack's.
    #[test]
    fn a_stack_moves_its_children_when_its_alignment_changes() {
        let alignment = crate::reactive::create_signal(Alignment::TOP_START);
        let mut frame = per_frame(
            container()
                .width(100)
                .height(60)
                .layout(ZStack::new().align(alignment))
                .child(container().width(40).height(20)),
            0,
        );
        assert_eq!(frame().1, (0.0, 0.0));
        alignment.set(Alignment::CENTER);
        assert_eq!(frame().1, (30.0, 20.0));
    }

    /// Being out of flow is a property like any other: a write takes the
    /// child out of the stack's size on the next frame, and puts it back.
    #[test]
    fn a_stack_resizes_when_a_child_goes_out_of_flow() {
        let out = crate::reactive::create_signal(false);
        let mut frame = per_frame(
            container()
                .layout(ZStack::new())
                .child(container().width(100).height(30))
                .child(container().width(300).height(200).out_of_flow(out)),
            1,
        );
        assert_eq!(frame().0, Size::new(300.0, 200.0));
        out.set(true);
        assert_eq!(frame().0, Size::new(100.0, 30.0));
        out.set(false);
        assert_eq!(frame().0, Size::new(300.0, 200.0));
    }

    /// The island and the panel that comes out of it, in a stack offered
    /// 400×400: the island leads, the panel is out of flow.
    fn island_and_panel(island: crate::widgets::Container) -> crate::widgets::Container {
        container()
            .layout(ZStack::new().align(Alignment::TOP_CENTER))
            .child(island)
            .child(container().width(300).height(200).out_of_flow(true))
    }

    /// An out-of-flow child takes no part in the stack's size or minimum: the
    /// stack is the island's, and the panel keeps its own size, centred over
    /// it and overflowing both sides.
    #[test]
    fn an_out_of_flow_child_takes_no_part_in_the_size() {
        let (tree, id) = layout_root(
            island_and_panel(container().width(100).height(30)),
            Constraints::new(0.0, 0.0, 400.0, 400.0),
        );
        assert_eq!(tree.cached_size(id), Some(Size::new(100.0, 30.0)));
        assert_eq!(tree.minimum(id), Some(Size::new(100.0, 30.0)));
        assert_eq!(child_size(&tree, id, 1), Size::new(300.0, 200.0));
        assert_eq!(
            tree.get_origin(tree.get_children(id)[1]),
            Some((-100.0, 0.0))
        );
    }

    /// The stack follows the island in the layout that changes it, with no
    /// size read back from a frame before.
    #[test]
    fn the_stack_follows_its_island_in_one_layout() {
        let width = crate::reactive::create_signal(100.0f32);
        let mut frame = per_frame(
            island_and_panel(container().width(move || width.get()).height(30)),
            1,
        );
        assert_eq!(frame(), (Size::new(100.0, 30.0), (-100.0, 0.0)));
        width.set(200.0);
        assert_eq!(frame(), (Size::new(200.0, 30.0), (-50.0, 0.0)));
    }

    /// An out-of-flow child that fills an axis takes the stack's size there,
    /// as a follower does, and still leads nothing.
    #[test]
    fn an_out_of_flow_child_that_fills_follows_the_stack() {
        let (tree, id) = layout_root(
            container()
                .layout(ZStack::new())
                .child(container().width(100).height(30))
                .child(container().width(fill()).height(120).out_of_flow(true)),
            Constraints::new(0.0, 0.0, 400.0, 400.0),
        );
        assert_eq!(tree.cached_size(id), Some(Size::new(100.0, 30.0)));
        assert_eq!(child_size(&tree, id, 1), Size::new(100.0, 120.0));
    }

    /// With nothing in flow, an axis with no maximum has nothing to measure:
    /// the stack is empty there, as a box holding only absolutely positioned
    /// children is in CSS.
    #[test]
    fn a_stack_of_nothing_in_flow_is_empty_on_an_unbounded_axis() {
        let (tree, id) = layout_root(
            container()
                .layout(ZStack::new())
                .child(container().width(300).height(200).out_of_flow(true)),
            Constraints::new(0.0, 0.0, f32::INFINITY, f32::INFINITY),
        );
        assert_eq!(tree.cached_size(id), Some(Size::new(0.0, 0.0)));
        assert_eq!(child_size(&tree, id, 0), Size::new(300.0, 200.0));
    }

    /// A child that fills one axis and leads the other is placed once: at the
    /// size the stack takes from its leaders, not first at what it was
    /// offered and then again.
    #[test]
    fn a_follower_that_leads_an_axis_is_placed_once() {
        use crate::layout::counted::counted;
        let (inside, counts) = counted(10.0, 10.0, 30.0);
        let mut tree = Tree::new();
        let root = tree.register(Box::new(
            container()
                .layout(ZStack::new())
                .child(container().width(40.0).height(20.0))
                .child(container().width(fill()).child(inside)),
        ));
        tree.with_widget_mut(root, |w, id, t| w.register_children(t, id));
        let frame = |tree: &mut Tree| {
            crate::jobs::pump_and_layout(tree, root, Constraints::new(0.0, 0.0, 400.0, 400.0))
        };
        frame(&mut tree);

        let follower = tree.get_children(root)[1];
        let bounds = tree
            .get_surface_relative_bounds(follower)
            .expect("laid out");
        assert_eq!((bounds.width, bounds.height), (40.0, 30.0));
        assert_eq!(counts.placed.get(), 1, "placed once");

        counts.reset();
        tree.mark_needs_layout(root);
        frame(&mut tree);
        assert_eq!(
            counts.ran.get(),
            0,
            "laid out again, unchanged, it is not run"
        );
    }

    /// A follower whose stack is offered a width that changes every frame,
    /// and takes all of it, is laid out once a frame, as it was before the
    /// stack read its followers: what it was offered last frame is not this
    /// frame's offer, but it was placed at that offer all the same.
    #[test]
    fn a_follower_of_a_stack_whose_offer_moves_is_laid_out_once_a_frame() {
        use crate::layout::counted::counted;
        let (inside, counts) = counted(10.0, 10.0, 30.0);
        let mut tree = Tree::new();
        let root = tree.register(Box::new(
            container()
                .layout(ZStack::new())
                .child(container().width(40.0).height(20.0))
                .child(container().width(fill()).child(inside)),
        ));
        tree.with_widget_mut(root, |w, id, t| w.register_children(t, id));
        for (frame, width) in [400.0, 390.0, 380.0, 370.0].into_iter().enumerate() {
            counts.reset();
            crate::jobs::pump_and_layout(
                &mut tree,
                root,
                Constraints::new(width, 0.0, width, 400.0),
            );
            if frame > 0 {
                assert_eq!(counts.ran.get(), 1, "laid out once at {width}");
            }
        }
    }
}
