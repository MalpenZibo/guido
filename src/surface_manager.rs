//! Surface lifecycle management for Guido applications.
//!
//! This module provides types for managing the lifecycle of surfaces,
//! including GPU initialization and widget layout.

use rustc_hash::FxHashMap;

use crate::layout::{Constraints, Size};
use crate::reactive::owner::{OwnerId, dispose_owner_now, with_owner};
use crate::reactive::provide_context;
use crate::renderer::{
    CommandLayer, FlattenScratch, FlattenedCommand, GpuContext, RenderNode, RenderTarget,
};
use crate::surface::{SurfaceConfig, SurfaceId, layout_size, surface_handle};
use crate::transform::Transform;
use crate::tree::{Tree, WidgetId};
use crate::widgets::{Rect, Widget};
use crate::{Platform, Surface};

/// The smallest buffer there is, which a buffer covering only the content
/// starts as and comes down to when nothing is drawn.
pub(crate) const ONE_PIXEL: Rect = Rect {
    x: 0.0,
    y: 0.0,
    width: 1.0,
    height: 1.0,
};

/// A surface with unified GPU lifecycle management.
///
/// This combines the widget tree, GPU surface state, and configuration
/// into a single struct that manages the surface's entire lifecycle.
pub struct ManagedSurface {
    /// The unique identifier for this surface
    pub id: SurfaceId,
    /// What the application asked for, in the surface's own pixels. Changed
    /// through [`declare`](Self::declare), which keeps `config` with it.
    declared: SurfaceConfig,
    /// The same in the compositor's pixels, which is what every request and
    /// every measure is made in. The two are one at a zoom of 1.
    pub config: SurfaceConfig,
    /// The root widget ID (widget is stored in the tree)
    pub widget_id: WidgetId,
    /// Owner for reactive primitives created in the widget factory
    owner_id: OwnerId,
    /// Where this surface's frames land (None until GPU init).
    pub wgpu_surface: Option<RenderTarget>,
    /// The scale the surface is drawn at: its output's times its zoom. The last
    /// frame's until `resolve_geometry` has taken this one's, which is how a
    /// change is seen.
    pub scale: f32,
    /// The zoom the tree was last laid out at, which is the one the events that
    /// arrive before the next layout are read at.
    pub previous_zoom: f32,
    /// Root render node (reused across frames to avoid allocation)
    pub root_node: RenderNode,
    /// Flattened commands buffer (reused across frames to avoid allocation)
    pub flattened_commands: Vec<FlattenedCommand>,
    /// Draw groups over `flattened_commands`, in draw order.
    pub command_layers: Vec<CommandLayer>,
    /// Where flatten builds those two before it fills them (reused across
    /// frames to avoid allocation)
    pub flatten_scratch: FlattenScratch,
    /// The region this surface last asked the compositor for, or `None` while
    /// no container has ever declared one.
    ///
    /// Kept here rather than in a platform so that both of them publish on the
    /// same rule: once, when it changes, and never for a surface whose tree has
    /// said nothing about input.
    pub input_region: Option<crate::region::InputRegionRequest>,
    /// The logical size this surface last declared its buffer stands for, or
    /// `None` while it has declared none.
    ///
    /// Here beside the reservation and the input region because it is the same
    /// kind of thing: a double-buffered request the compositor already holds,
    /// which a frame with nothing new to say must not send again.
    pub viewport_destination: Option<(u32, u32)>,
    /// The reservation this surface last asked the compositor for, starting
    /// with the one a layer surface is created with, so a number the compositor
    /// already has is not sent again. Popups and lock surfaces carry one too and
    /// never send it.
    pub reservation: Option<crate::surface::Reservation>,
    /// The size the content measure last asked for, or `None` before it has
    /// asked for one or since a resize asked for something else: what a shrink
    /// waits behind while the content is still on its way down. The size asked
    /// for rather than the size confirmed, because it is where the surface is
    /// going, and holding to a configure that has not caught up yet would ask
    /// for a size the surface has already left.
    pub content_size: Option<(u32, u32)>,
    /// Where the buffer goes, for a surface whose buffer covers only what it
    /// draws ([`BufferExtent::Content`] on a compositor that can place one):
    /// the box the last layout decided, in the compositor's coordinates and
    /// whole pixels. `None` for a buffer that is the whole surface.
    ///
    /// [`BufferExtent::Content`]: crate::surface::BufferExtent::Content
    pub content_buffer: Option<Rect>,
    /// Where the last buffer presented was placed, for one of those: a buffer
    /// that stays where it was is not placed again.
    pub placed_buffer: Option<(i32, i32)>,
    /// What that box has to hold besides what the frame draws: while anything
    /// is in flight, where the content is going and the box it already has.
    /// Left by the layout for the paint, which knows the rest, and in the same
    /// coordinates.
    pub content_floor: Option<Rect>,
}

impl ManagedSurface {
    /// Build a surface's widget tree in a scope of its own, owning what the
    /// factory creates, and declaring the surface's [`SurfaceHandle`] there so
    /// the tree can reach the surface it is in.
    ///
    /// [`SurfaceHandle`]: crate::surface::SurfaceHandle
    pub fn build(
        id: SurfaceId,
        config: SurfaceConfig,
        widget_fn: impl FnOnce() -> Box<dyn Widget>,
        tree: &mut Tree,
    ) -> Self {
        let (widget, owner_id) = with_owner(|| {
            provide_context(surface_handle(id));
            widget_fn()
        });
        Self::new(id, config, widget, owner_id, tree)
    }

    /// Create a new managed surface (wgpu_surface is None until GPU init).
    /// The root widget and its children are registered in the tree.
    fn new(
        id: SurfaceId,
        config: SurfaceConfig,
        widget: Box<dyn Widget>,
        owner_id: OwnerId,
        tree: &mut Tree,
    ) -> Self {
        let reservation = Some(crate::surface::initial_declaration(&config).reservation);

        // Register root widget - tree assigns the ID
        let widget_id = tree.register(widget);

        // Register children recursively with the assigned widget ID
        tree.with_widget_mut(widget_id, |widget, id, tree| {
            widget.register_children(tree, id);
        });

        Self {
            id,
            config: config.in_compositor_pixels(),
            declared: config,
            widget_id,
            owner_id,
            wgpu_surface: None,
            scale: 1.0,
            previous_zoom: 1.0,
            root_node: RenderNode::new(widget_id.as_u64()),
            flattened_commands: Vec::new(),
            command_layers: Vec::new(),
            flatten_scratch: FlattenScratch::default(),
            input_region: None,
            viewport_destination: None,
            reservation,
            content_size: None,
            content_buffer: None,
            placed_buffer: None,
            content_floor: None,
        }
    }

    /// Change what the application asked for, and what the compositor is asked
    /// for with it.
    pub fn declare(&mut self, change: impl FnOnce(&mut SurfaceConfig)) {
        change(&mut self.declared);
        self.config = self.declared.in_compositor_pixels();
    }

    /// How many of the compositor's pixels one of the surface's is.
    pub fn zoom(&self) -> f32 {
        self.declared.zoom
    }

    /// What the root is laid out in when the compositor has the surface at
    /// `size`.
    pub fn layout_size(&self, size: (u32, u32)) -> Size {
        layout_size(size, self.zoom())
    }

    /// The map from what was drawn, which is in the surface's pixels from the
    /// corner of its buffer, to the compositor's, from the surface's own: the
    /// two regions are the surface's whatever its buffer covers, so they reach
    /// past what it draws — a backdrop that takes a click anywhere, over pixels
    /// nothing was drawn into.
    pub fn drawn_to_surface(&self) -> Transform {
        let (x, y) = self.buffer_origin();
        Transform::translate(x as f32, y as f32).then(&Transform::scale(self.zoom()))
    }

    /// Where the surface's buffer starts in it, in the compositor's pixels: the
    /// corner a buffer covering only the content is placed at, and nothing for
    /// one that is the whole surface.
    pub fn buffer_origin(&self) -> (i32, i32) {
        self.content_buffer
            .map_or((0, 0), |buffer| (buffer.x as i32, buffer.y as i32))
    }

    /// Initialize GPU surface. Returns true if successful.
    ///
    /// `at` is the moment the first layout runs at — see
    /// [`Self::layout_widget`] for why it is the caller's to name.
    pub fn init_gpu<P: Platform>(
        &mut self,
        gpu_context: &GpuContext,
        platform: &P,
        (width, height): (u32, u32),
        scale_factor: f32,
        tree: &mut Tree,
        at: std::time::Instant,
    ) -> bool {
        if self.wgpu_surface.is_some() {
            return true; // Already initialized
        }

        // A buffer that covers only the content starts as a pixel, and the
        // first frame gives it the content's size: built at the surface's, it
        // would be the whole screen for one frame, which is what it is there
        // not to be.
        if self.config.buffer == crate::surface::BufferExtent::Content
            && platform.supports_content_buffer()
        {
            self.content_buffer = Some(ONE_PIXEL);
        }
        let buffer = self.buffer_rect(width, height);
        let (physical_width, physical_height) =
            crate::surface::buffer_size((buffer.width as u32, buffer.height as u32), scale_factor);

        log::info!(
            "Creating render target for {:?}: logical {}x{}, physical {}x{}, scale {}",
            self.id,
            width,
            height,
            physical_width,
            physical_height,
            scale_factor
        );

        let Some(target) =
            platform.create_render_target(self.id, gpu_context, (physical_width, physical_height))
        else {
            return false;
        };
        self.wgpu_surface = Some(target);
        self.scale = scale_factor * self.zoom();
        self.previous_zoom = self.zoom();

        // Perform initial layout
        self.layout_widget(tree, self.layout_size((width, height)), at);

        true
    }

    /// The part of the surface its buffer covers, for a frame of `width` by
    /// `height`, in logical surface coordinates.
    pub fn buffer_rect(&self, width: u32, height: u32) -> Rect {
        self.content_buffer
            .unwrap_or_else(|| Rect::new(0.0, 0.0, width as f32, height as f32))
    }

    /// Check if GPU is initialized.
    pub fn is_gpu_ready(&self) -> bool {
        self.wgpu_surface.is_some()
    }

    /// Perform widget layout in the given size, at the moment `at`.
    ///
    /// This is a surface's *first* layout, and a pass like any other: an enter
    /// animation is seeded here and advanced by the frame that follows, so the
    /// two have to be reading one clock. Undeclared, this one took the wall
    /// clock while the frame took the loop's `frame_at`, which on a bar is
    /// microseconds of nothing and to a driver that names its own instant is
    /// an enter already over before its first frame.
    pub fn layout_widget(&self, tree: &mut Tree, size: Size, at: std::time::Instant) {
        tree.set_frame_instant(Some(at));
        tree.layout_widget(self.widget_id, Constraints::loose(size));
        // Set root widget origin after layout
        tree.set_origin(self.widget_id, 0.0, 0.0);
        // The pass is over, and so is its instant — the rule `render_surface`
        // keeps for the same reason: a stale clock fails silently.
        tree.set_frame_instant(None);
    }
}

impl Drop for ManagedSurface {
    fn drop(&mut self) {
        dispose_owner_now(self.owner_id);
    }
}

/// Tear down a closed surface's widget tree synchronously.
///
/// Removing a `ManagedSurface` only disposes its reactive owner; without
/// this, the widget subtree stays registered in the [`Tree`] forever (a
/// leak that grows with every closed popup) and its signal subscribers
/// stay live — the next write to a subscribed signal reconciles a dead
/// dynamic child whose closure reads owner-disposed state and panics.
///
/// Widgets are unregistered children-first, so each Drop's deferred
/// Unregister requests target already-removed ids and no-op; any stale
/// queued job no-ops too because the ids fail the tree's generation check.
///
/// Call this BEFORE dropping the `ManagedSurface`: subscribers must be
/// gone before the owner (and the signals it holds) is disposed.
pub(crate) fn teardown_widget_subtree(tree: &mut Tree, root: WidgetId) {
    crate::jobs::teardown_widget_subtree(tree, root);
}

/// Manages all surfaces in the application.
pub struct SurfaceManager {
    surfaces: FxHashMap<SurfaceId, ManagedSurface>,
}

impl SurfaceManager {
    /// Create a new empty surface manager.
    pub fn new() -> Self {
        Self {
            surfaces: FxHashMap::default(),
        }
    }

    /// Add a surface.
    pub fn add(&mut self, surface: ManagedSurface) {
        self.surfaces.insert(surface.id, surface);
    }

    /// Remove a surface by ID.
    pub fn remove(&mut self, id: SurfaceId) -> Option<ManagedSurface> {
        self.surfaces.remove(&id)
    }

    /// Get a surface by ID.
    pub fn get(&self, id: SurfaceId) -> Option<&ManagedSurface> {
        self.surfaces.get(&id)
    }

    /// Get a mutable surface by ID.
    pub fn get_mut(&mut self, id: SurfaceId) -> Option<&mut ManagedSurface> {
        self.surfaces.get_mut(&id)
    }

    /// Iterate over all surface IDs.
    pub fn ids(&self) -> impl Iterator<Item = SurfaceId> + '_ {
        self.surfaces.keys().copied()
    }

    /// Check if empty.
    pub fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }

    /// First initialized wgpu surface, if any.
    ///
    /// Used to create the shared `Renderer` lazily: apps may start with zero
    /// surfaces and spawn them dynamically (e.g. one bar per output).
    pub fn first_gpu_surface(&self) -> Option<&RenderTarget> {
        self.surfaces.values().find_map(|s| s.wgpu_surface.as_ref())
    }

    /// Initialize GPU for surfaces that need it, laying each out at `at`.
    ///
    /// This iterates over all surfaces and initializes GPU for any
    /// that are configured in Wayland but don't yet have a wgpu surface.
    pub fn init_pending_gpu<P: Platform>(
        &mut self,
        gpu_context: &GpuContext,
        wayland_state: &mut P,
        tree: &mut Tree,
        at: std::time::Instant,
    ) {
        for (id, surface) in self.surfaces.iter_mut() {
            if surface.is_gpu_ready() {
                continue;
            }

            // A surface with no confirmed size has nothing to build a target
            // at. One with no scale yet is built at 1, the scale it has until
            // the compositor sends one, and its target is resized when one
            // comes.
            let facts = wayland_state
                .surface(*id)
                .and_then(|s| Some((s.configured_size()?, s.scale_factor())));
            let Some(((width, height), scale)) = facts else {
                continue;
            };
            surface.init_gpu(gpu_context, wayland_state, (width, height), scale, tree, at);
        }
    }
}

impl Default for SurfaceManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;
    use crate::layout::{Constraints, Size};
    use crate::reactive::owner::{dispose_owner_now as dispose, with_owner};
    use crate::reactive::{create_memo, create_signal};
    use crate::tree::LayoutCtx;
    use crate::widgets::Widget;
    use crate::widgets::children::ChildrenSource;
    use crate::widgets::into_child::{DynamicChild, IntoChild};

    struct TestWidget;
    impl Widget for TestWidget {
        fn layout(&mut self, _: &mut LayoutCtx, _: Constraints) -> Size {
            Size::zero()
        }
        fn paint(&self, _: &mut crate::renderer::PaintContext) {}
    }

    /// The surface-close crash scenario: a dynamic child reads a memo owned
    /// by the surface factory's owner scope; the surface closes (owner
    /// disposed); a later write to the tracked signal must NOT re-run the
    /// dead closure (which would read the disposed memo and panic) — and the
    /// subtree must actually leave the tree (the popup leak).
    #[test]
    fn teardown_clears_subscribers_and_empties_tree() {
        let mut tree = Tree::new();
        let parent = tree.register(Box::new(TestWidget));
        let mut source = ChildrenSource::default();
        source.set_container_id(parent);

        let sig = create_signal(0u64);
        let builds = Rc::new(Cell::new(0usize));

        // Mimic the surface factory: reactive state owned by a scope that
        // dies with the surface
        let (memo, owner_id) = with_owner(|| create_memo(move || sig.get() + 1));

        let counter = builds.clone();
        let closure = move || {
            let _ = memo.get();
            counter.set(counter.get() + 1);
            TestWidget
        };
        IntoChild::<DynamicChild>::add_to_container(closure, &mut source);
        source.reconcile_and_get(&mut tree);
        assert_eq!(builds.get(), 1);
        assert!(tree.widget_count() > 1);

        // Surface close: subtree teardown, THEN owner disposal
        teardown_widget_subtree(&mut tree, parent);
        dispose(owner_id);

        // The write that used to reconcile the dead child into a panic
        sig.set(1);
        source.reconcile_with_tracking(&mut tree);

        assert_eq!(builds.get(), 1, "dead closure must not re-run");
        assert_eq!(tree.widget_count(), 0, "subtree must leave the tree");
    }
}
