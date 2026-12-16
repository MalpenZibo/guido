//! An application driven without a compositor.
//!
//! `App::run` needs a Wayland connection to do anything at all: it dials the
//! compositor, waits for a configure, and only then is there a surface to draw
//! on. So everything the application does with what the compositor says — input
//! routing, the frame's phases, what the surface asks for in return — could only
//! be watched by a person running an example and looking.
//!
//! [`Headless`] is the other caller. It holds the same tree, the same renderer
//! and the same frame path, with a recorder where the compositor was: it answers
//! for as many surfaces as the loop will carry, keeps what each was asked, and
//! never talks to anything. A test says what the compositor said and then reads
//! both halves — what the widgets became, and what each surface asked for.
//!
//! The connection has a half of its own, and the recorder answers for that
//! too: [`Headless::connect_output`] plugs a monitor in,
//! [`disconnect_output`](Headless::disconnect_output) takes it away, and
//! [`grant_lock`](Headless::grant_lock) and
//! [`finish_lock`](Headless::finish_lock) answer the session lock the
//! application asked for. Outputs and the lock were watched by a person with
//! a spare screen until #424.
//!
//! Surfaces declared before the loop runs come from [`Headless::surface`], the
//! way `App::add_surface` declares them. After it is running they come from
//! guido's own `spawn_surface` and go away through `surface_handle(id).close()`,
//! and [`Headless::step`] is what drains the command either one queues — so a
//! test spawns a surface the way an application does, not the way a harness
//! would let it.
//!
//! It is not a compositor and cannot be. What it proves is guido's half; what
//! niri does with an exclusive zone of 50 is still a question no test here can
//! settle.

use std::time::Instant;

use crate::outputs::{self, OutputId, OutputInfo};
use crate::platform::LockEvent;
use crate::platform::outputs::OutputRegistry;
use crate::reactive;
use crate::renderer::{GpuContext, RenderTarget, Renderer};
use crate::surface::{SurfaceConfig, SurfaceId};
use crate::surface_manager::{ManagedSurface, SurfaceManager};
use crate::tree::{Tree, WidgetId};
use crate::widgets::{Event, MouseButton, Rect, Widget};
use crate::{Frame, LoopContext, Platform, Surface, iterate};

/// The compositor's half of one surface: what it has said, and what it has
/// been asked for.
#[derive(Default)]
struct RecordedSurface {
    /// The surface this one hangs from, for a popup. On the surface rather than
    /// in a map beside it, so a parent link cannot outlive its surface — which
    /// is also where `WaylandState` keeps it.
    parent: Option<SurfaceId>,
    /// Whether this popup took an explicit grab. Kept because
    /// `conflicting_grab_popups` cannot be answered without it, and a recorder
    /// that throws it away leaves that path with no sensor at all.
    grab: bool,
    /// The rectangle a popup was anchored to when it was made.
    anchor_rect: Option<crate::widgets::Rect>,
    /// What a popup sized to its content on some axis pins when it is
    /// measured, or `None` for a surface whose size is its own.
    content_pins: Option<(Option<u32>, Option<u32>)>,
    /// Every size a content-sized popup asked to be repositioned to, oldest
    /// first.
    popup_sizes_asked: Vec<(u32, u32)>,
    /// The size asked for and not yet configured, which is not asked again,
    /// as the Wayland platform keeps it.
    pending_popup_size: Option<(u32, u32)>,
    width: u32,
    height: u32,
    scale: f32,
    configured: bool,
    events: Vec<(Instant, Event)>,
    /// The same pacing state the Wayland surface keeps, told the same things:
    /// a frame committed, a callback come back.
    pacing: crate::surface::FramePacing,
    /// The compositor is not sending this surface its frame callbacks — the
    /// output it is on is off, or it is hidden. Unset, every step begins with
    /// the callback for the frame before it, as a compositor showing each
    /// frame promptly would.
    callbacks_held: bool,
    exclusive_zones: Vec<i32>,
    exclusive_edges: Vec<Option<crate::surface::Edge>>,
    /// Every margin asked for, oldest first.
    margins: Vec<crate::surface::Margin>,
    /// Every input region asked for, oldest first. Kept whole rather than
    /// resolved, because "no region at all" and "a region holding nothing" are
    /// opposite instructions that a list of rectangles cannot tell apart.
    input_regions: Vec<Option<Vec<Rect>>>,
    /// Every derived region published, oldest first — the base a surface takes
    /// input in, and what the frame declared about it.
    input_requests: Vec<crate::region::InputRegionRequest>,
    /// Every blur region the loop handed over, oldest first — an empty one is
    /// a withdrawal, and is kept.
    blur_regions: Vec<Vec<Rect>>,
    sizes_asked: Vec<(u32, u32)>,
    /// Every buffer commit that latched a new size, oldest first: the size, and
    /// the logical size the buffer stands for — the destination declared on
    /// that commit — or `None` where the buffer is the size it was before.
    size_commits: Vec<SizeCommit>,
    /// The destination declared since the last buffer commit.
    pending_destination: Option<(u32, u32)>,
    /// The new size asked for since the last buffer, which the next one
    /// latches: a resize rides the frame drawn at it, as on Wayland.
    pending_size: Option<(u32, u32)>,
    /// Every logical size the surface declared its buffer stands for, oldest
    /// first. A list, because what is asserted is that one was declared for
    /// each buffer the frame path resolved and never for a frame that resolved
    /// the same one again.
    viewport_destinations: Vec<(u32, u32)>,
    /// Every damage rectangle reported, oldest first, in buffer pixels: one
    /// per frame presented.
    damage: Vec<(i32, i32, i32, i32)>,
    /// Every place a buffer smaller than the surface was put, oldest first,
    /// in logical surface coordinates.
    buffer_origins: Vec<(i32, i32)>,
    frame_callbacks: u32,
}

/// The compositor's half of the session lock: whether it is holding a grant,
/// what it has been asked to cover, and what it has said about it.
#[derive(Default)]
struct RecordedLock {
    /// Whether a lock object exists: asked for, and not yet handed back. What
    /// refuses a second request, as `active_lock.is_some()` does on a
    /// compositor.
    asked: bool,
    /// Whether the compositor has granted it. Asking does not make it so — the
    /// grant is a thing the compositor says, and here the test says it,
    /// through [`Headless::grant_lock`].
    granted: bool,
    /// Every lock surface asked for, oldest first: the id, the output it was
    /// to cover, and whether it was accepted. Refused asks are kept, because a
    /// refusal that repeats is #422 — a monitor that has gone being asked for
    /// a cover sixty times a second — and only the asks can show it.
    requests: Vec<(SurfaceId, OutputId, bool)>,
    events: Vec<LockEvent>,
}

/// The compositor's half of a *connection*: every surface it holds, the
/// monitors it is advertising, the lock it has granted, and the order it was
/// told to build and tear surfaces down in.
///
/// Lists rather than counts, because the order is what is asserted.
#[derive(Default)]
struct Recorder {
    surfaces: rustc_hash::FxHashMap<SurfaceId, RecordedSurface>,
    created: Vec<SurfaceId>,
    destroyed: Vec<SurfaceId>,
    /// The connectors the compositor is advertising, in the order they were
    /// plugged in — the globals, in `OutputRegistry`'s terms.
    connectors: Vec<String>,
    /// Which of them has which id, and the only place one is minted. The same
    /// registry `WaylandState` keys by `ObjectId`, keyed here by connector
    /// name: the id policy has one definition, so a harness cannot go on
    /// agreeing with itself after the real one has changed.
    outputs: OutputRegistry<String>,
    lock: RecordedLock,
    /// Every cursor shape the seat was handed, oldest first. A list, because a
    /// shape asked for again on each enter is the thing asserted, and a last
    /// value cannot count.
    cursors: Vec<crate::reactive::CursorIcon>,
    /// What the seat offers as the clipboard and as the primary selection:
    /// another application's copy, or the application's own, handed back the
    /// way a compositor hands a new selection to every client.
    clipboard: Option<String>,
    primary: Option<String>,
    /// Every read the seat was asked for, oldest first.
    selection_reads: Vec<crate::reactive::SelectionKind>,
    /// The physical size of every render target the loop built, per surface,
    /// oldest first. A resize is not a build, so a target built at one scale
    /// and grown to another shows here as the first size only.
    targets_built: std::cell::RefCell<rustc_hash::FxHashMap<SurfaceId, Vec<(u32, u32)>>>,
    /// The compositor has no `wl_subcompositor` or no `wp_viewporter`, so a
    /// buffer is always the whole surface.
    without_subsurfaces: bool,
}

impl Recorder {
    /// A new selection, and what the application is told of it.
    fn offer(&mut self, kind: crate::reactive::SelectionKind, text: String) {
        *self.selection(kind) = Some(text);
        if kind == crate::reactive::SelectionKind::Clipboard {
            crate::reactive::clipboard::set_clipboard_offered(true);
        }
    }

    fn selection(&mut self, kind: crate::reactive::SelectionKind) -> &mut Option<String> {
        match kind {
            crate::reactive::SelectionKind::Clipboard => &mut self.clipboard,
            crate::reactive::SelectionKind::Primary => &mut self.primary,
        }
    }

    fn get(&self, id: SurfaceId) -> &RecordedSurface {
        self.surfaces.get(&id).unwrap_or_else(|| missing(id))
    }

    fn get_mut(&mut self, id: SurfaceId) -> &mut RecordedSurface {
        self.surfaces.get_mut(&id).unwrap_or_else(|| missing(id))
    }

    /// Advertise a monitor, as `new_output` does: mint it an id, then publish
    /// the list.
    fn connect_output(&mut self, name: &str) -> OutputId {
        self.connectors.push(name.to_string());
        let id = self.outputs.add(name.to_string());
        self.publish_outputs();
        id
    }

    /// Take one away, as `output_destroyed` does: forget the mapping, drop
    /// what pointed at it, publish what is left.
    ///
    /// The mapping goes before the global, and the list is published in
    /// between, because that is the order a compositor does it in: when
    /// `output_destroyed` drops the mapping, sctk's `outputs()` still holds
    /// the dying `wl_output` for one more round. That gap is where #422's
    /// phantom was minted, so a recorder that closed it by hand would be
    /// publishing a list nothing had to filter.
    fn disconnect_output(&mut self, id: OutputId) {
        let Some(at) = self
            .connectors
            .iter()
            .position(|name| self.outputs.id_for(name) == Some(id))
        else {
            return;
        };
        self.outputs.remove(&self.connectors[at]);
        outputs::output_removed(id);
        self.publish_outputs();
        self.connectors.remove(at);
    }

    /// Rebuild the reactive list from the registry, as `sync_outputs` does.
    ///
    /// Through `outputs::sync_outputs`, which is the Wayland handler's own way
    /// in — outputs never reach `Platform`, so a recorder that writes the
    /// signal plays the same part rather than a new one.
    fn publish_outputs(&self) {
        outputs::sync_outputs(self.outputs.connected(
            self.connectors.iter().map(|name| (name.clone(), name)),
            |name, id| Some(OutputInfo::named(id, name)),
        ));
    }
}

/// A buffer commit that latched a new size: the size asked for, and the
/// logical size the buffer stands for, or `None` where it is the size it was.
pub type SizeCommit = ((u32, u32), Option<(u32, u32)>);

/// The two ways to name a surface that is not there, said once.
fn missing(id: SurfaceId) -> ! {
    panic!("surface {id:?} was never declared, or has been closed")
}

impl Surface for &mut RecordedSurface {
    fn open_frame(&mut self) -> Option<Frame> {
        if !self.configured {
            return None;
        }
        Some(Frame {
            events: std::mem::take(&mut self.events),
            scale_factor: self.scale,
            width: self.width,
            height: self.height,
            pacing: self.pacing,
        })
    }

    fn pacing(&self) -> crate::surface::FramePacing {
        self.pacing
    }

    fn configured_size(&self) -> Option<(u32, u32)> {
        self.configured.then_some((self.width, self.height))
    }

    fn scale_factor(&self) -> f32 {
        self.scale
    }

    /// As `WaylandState::set_surface_size` does: a size that changes the one
    /// drawn at is drawn at from the next frame on, and rides its commit.
    fn set_size(&mut self, width: u32, height: u32) {
        self.sizes_asked.push((width, height));
        let drawn = (self.width, self.height);
        if width > 0 {
            self.width = width;
        }
        if height > 0 {
            self.height = height;
        }
        if (self.width, self.height) != drawn {
            self.pending_size = Some((width, height));
        }
    }

    fn set_reservation(&mut self, reservation: crate::surface::Reservation) {
        self.exclusive_zones.push(reservation.zone);
        self.exclusive_edges.push(reservation.edge);
    }

    fn set_margin(&mut self, margin: crate::surface::Margin) {
        self.margins.push(margin);
    }

    fn popup_content_pins(&self) -> Option<(Option<u32>, Option<u32>)> {
        self.content_pins
    }

    /// As `WaylandState::reposition_popup_if_changed` answers it: nothing for
    /// the size it has, or the one it is already waiting on.
    fn reposition_popup_if_changed(&mut self, size: (u32, u32)) {
        if (self.width, self.height) == size || self.pending_popup_size == Some(size) {
            return;
        }
        self.popup_sizes_asked.push(size);
        self.pending_popup_size = Some(size);
    }

    /// A compositor with `wp_viewporter`: without one the loop's declaration
    /// goes nowhere and the recorder would be keeping an empty list.
    fn set_viewport_destination(&mut self, width: u32, height: u32) {
        self.viewport_destinations.push((width, height));
        self.pending_destination = Some((width, height));
    }

    fn set_input_region(&mut self, rects: Option<&[Rect]>) {
        self.input_regions.push(rects.map(<[Rect]>::to_vec));
    }

    fn sync_input_region(&mut self, request: &crate::region::InputRegionRequest, _commit: bool) {
        self.input_requests.push(request.clone());
    }

    fn has_published_blur(&self) -> bool {
        self.blur_regions
            .last()
            .is_some_and(|rects| !rects.is_empty())
    }

    fn sync_blur_region(&mut self, rects: Vec<crate::region::RegionRect>, _commit: bool) {
        self.blur_regions.push(
            rects
                .iter()
                .map(|r| Rect::new(r.x as f32, r.y as f32, r.width as f32, r.height as f32))
                .collect(),
        );
    }

    fn request_frame_callback(&mut self) {
        self.frame_callbacks += 1;
    }

    fn damage(&mut self, x: i32, y: i32, width: i32, height: i32) {
        self.damage.push((x, y, width, height));
    }

    fn place_buffer(&mut self, x: i32, y: i32) {
        self.buffer_origins.push((x, y));
    }

    fn mark_frame_callback_pending(&mut self) {
        self.pacing.committed();
        let buffer = self.pending_destination.take();
        if let Some(size) = self.pending_size.take() {
            self.size_commits.push((size, buffer));
        }
    }
}

impl Platform for Recorder {
    type Surface<'a> = &'a mut RecordedSurface;

    fn surface(&mut self, id: SurfaceId) -> Option<&mut RecordedSurface> {
        self.surfaces.get_mut(&id)
    }

    /// A compositor with `ext-background-effect-v1`: without it the loop never
    /// asks for a blur region, and the recorder would have nothing to keep.
    fn supports_blur_region(&self) -> bool {
        true
    }

    fn supports_content_buffer(&self) -> bool {
        !self.without_subsurfaces
    }

    fn create_surface(&mut self, id: SurfaceId, config: &crate::surface::SurfaceConfig) {
        // The same function the layer-shell path uses, so what a surface says
        // at birth cannot differ between the two.
        let declared = crate::surface::initial_declaration(config);
        self.created.push(id);
        self.surfaces.insert(
            id,
            RecordedSurface {
                scale: 1.0,
                sizes_asked: vec![declared.asked],
                exclusive_zones: vec![declared.reservation.zone],
                exclusive_edges: vec![declared.reservation.edge],
                margins: vec![declared.margin],
                input_regions: Vec::from_iter(declared.input_region.map(Some)),
                ..Default::default()
            },
        );
    }

    /// A popup is a surface that knows what it hangs from. The size is the
    /// compositor's answer, so it arrives configured, and at the scale of 1
    /// with it — a real one would wait a round trip, and nothing here is
    /// waiting for anything.
    ///
    /// Refused, as the Wayland platform refuses it, when the parent is gone.
    fn create_popup(
        &mut self,
        id: SurfaceId,
        parent: SurfaceId,
        config: &crate::surface::PopupConfig,
        size: (u32, u32),
    ) -> bool {
        if !self.surfaces.contains_key(&parent) {
            return false;
        }
        self.created.push(id);
        self.surfaces.insert(
            id,
            RecordedSurface {
                parent: Some(parent),
                grab: config.grab,
                anchor_rect: Some(config.anchor_rect),
                content_pins: config.content_pins(),
                width: size.0,
                height: size.1,
                scale: 1.0,
                configured: true,
                ..Default::default()
            },
        );
        true
    }

    /// Recorded only for a surface it holds: the Wayland platform sends
    /// nothing for an id it no longer has, so neither does this.
    fn destroy_surface(&mut self, id: SurfaceId) {
        if self.surfaces.remove(&id).is_some() {
            self.destroyed.push(id);
        }
    }

    /// The same rule the Wayland platform answers with — the recorder's job is
    /// to know who hangs from whom, not to have an opinion about the order.
    fn popup_descendants_bottom_up(&self, root: SurfaceId) -> Vec<SurfaceId> {
        crate::descendants_bottom_up(
            root,
            self.surfaces
                .iter()
                .filter_map(|(id, surface)| surface.parent.map(|parent| (*id, parent))),
        )
    }

    /// Likewise: which popups hold a grab is the recorder's to know, what to do
    /// about it is not.
    fn conflicting_grab_popups(&self, new_parent: SurfaceId) -> Vec<SurfaceId> {
        crate::conflicting_grabs(
            new_parent,
            self.surfaces.iter().filter_map(|(id, surface)| {
                surface.parent.map(|parent| (*id, parent, surface.grab))
            }),
        )
    }

    /// A compositor with `ext-session-lock-v1` and no other lock client, which
    /// refuses a second request the way the real one does. The lock is asked
    /// for here and granted later, by [`Headless::grant_lock`] — the round
    /// trip is the reason `LockState::Locking` exists.
    fn start_session_lock(&mut self) -> bool {
        if self.lock.asked {
            return false;
        }
        self.lock.asked = true;
        true
    }

    /// Cover one output. The two refusals are the compositor's own: no lock
    /// to hang the surface on, and a monitor that is not there — the second is
    /// what a lock asking for a departed output's cover runs into, over and
    /// over, and it is kept rather than merely refused.
    fn create_lock_surface(&mut self, id: SurfaceId, output: OutputId) -> bool {
        let accepted = self.lock.asked
            && self
                .connectors
                .iter()
                .any(|name| self.outputs.id_for(name) == Some(output));
        self.lock.requests.push((id, output, accepted));
        if !accepted {
            return false;
        }
        self.created.push(id);
        // Born with no size, as a lock surface is: that arrives with the
        // compositor's configure. Its scale is 1 until the compositor sends
        // one, as every Wayland surface's is.
        self.surfaces.insert(
            id,
            RecordedSurface {
                scale: 1.0,
                ..Default::default()
            },
        );
        true
    }

    fn set_cursor(&mut self, cursor: crate::reactive::CursorIcon) {
        self.cursors.push(cursor);
    }

    fn set_clipboard(&mut self, text: String) {
        self.offer(crate::reactive::SelectionKind::Clipboard, text);
    }

    fn set_primary(&mut self, text: String) {
        self.offer(crate::reactive::SelectionKind::Primary, text);
    }

    /// Answered at once: the reader thread and its pipe are the half a
    /// recorder cannot stand in for.
    fn read_selection(&mut self, kind: crate::reactive::SelectionKind, token: u64) {
        self.selection_reads.push(kind);
        let offered = self.selection(kind).clone();
        crate::reactive::clipboard::answer_paste(token, offered);
    }

    fn take_lock_events(&mut self) -> Vec<LockEvent> {
        std::mem::take(&mut self.lock.events)
    }

    /// The lock object goes back with the session, as `unlock_and_destroy`
    /// hands it back — and no `Finished` follows a clean unlock.
    fn unlock_session(&mut self) {
        self.lock.asked = false;
        self.lock.granted = false;
    }

    fn create_render_target(
        &self,
        id: SurfaceId,
        gpu: &crate::renderer::GpuContext,
        size: (u32, u32),
    ) -> Option<crate::renderer::RenderTarget> {
        self.targets_built
            .borrow_mut()
            .entry(id)
            .or_default()
            .push(size);
        Some(crate::renderer::RenderTarget::offscreen(
            gpu, size.0, size.1,
        ))
    }
}

/// One application and its surfaces, stepped by hand.
pub struct Headless {
    gpu: crate::renderer::GpuSlot,
    tree: Tree,
    renderer: Option<Renderer>,
    surfaces: SurfaceManager,
    host: Recorder,
    layout_roots: rustc_hash::FxHashMap<WidgetId, Vec<WidgetId>>,
    quit_on_last_surface: bool,
    /// What numbers a press, as `InputState` holds one for the seat.
    clicks: crate::platform::clicks::ClickCounter,
    /// Where the portal given to `appearance_portal` tells its first answer.
    #[cfg(feature = "appearance")]
    appearance_answer: Option<std::sync::mpsc::Receiver<crate::appearance::Appearance>>,
}

/// One device for the whole test binary.
///
/// An instance, an adapter request and a queue, and every application in a
/// process can share one set. It outlives them all because a `wgpu::Device` is
/// cheapest when nothing has to decide when to stop holding it, and a test
/// binary ends soon enough for that to be the whole of the lifetime question.
///
/// One device is not most of what starting an application costs. Measured on
/// lavapipe: 48ms here, against 76ms to build the `Renderer` that every
/// application needs one of anyway. So this is a fifth off a test binary, not an
/// order of magnitude.
///
/// The absence of an adapter is cached too: without that, a machine with no GPU
/// re-discovers it once per test, which is the slow way to skip.
fn shared_device() -> Option<&'static GpuContext> {
    static GPU: std::sync::OnceLock<Option<GpuContext>> = std::sync::OnceLock::new();
    GPU.get_or_init(GpuContext::try_new).as_ref()
}

impl Headless {
    /// `None` where there is no GPU adapter at all — a frame has to land
    /// somewhere, and the somewhere is a texture this allocates.
    pub fn new() -> Option<Self> {
        let gpu = crate::renderer::GpuSlot::Shared(shared_device()?);
        // The application's own scope, as `App::run` makes one: what outlives
        // every widget — a decoded image's entry, a global signal — is filed
        // under it rather than under whichever widget asked first.
        reactive::create_root_owner();
        Some(Self {
            gpu,
            tree: Tree::new(),
            renderer: None,
            surfaces: SurfaceManager::new(),
            host: Recorder::default(),
            layout_roots: rustc_hash::FxHashMap::default(),
            quit_on_last_surface: true,
            clicks: Default::default(),
            #[cfg(feature = "appearance")]
            appearance_answer: None,
        })
    }

    /// [`Headless::new`] for a test: `None` without an adapter, after saying so
    /// on stderr, and a panic instead where `GUIDO_GPU_REQUIRED` is set.
    ///
    /// A test that skips without an adapter passes on a machine that has none,
    /// CI's among them, without having run. Setting the variable in the job
    /// that has one makes such a skip a failure there:
    ///
    /// ```no_run
    /// # use guido::testing::Headless;
    /// let Some(mut app) = Headless::new_or_skip() else {
    ///     return;
    /// };
    /// ```
    pub fn new_or_skip() -> Option<Self> {
        crate::or_skip(Self::new())
    }

    /// Hold a device of this application's own, made and let go as
    /// `App::run` does, rather than the one every application in a test
    /// binary shares and nothing lets go of.
    pub fn own_gpu(&mut self) {
        self.gpu_memory(crate::GpuMemory::default());
    }

    /// What [`App::gpu_memory`](crate::App::gpu_memory) says: how the device
    /// reserves its memory. The device is then this application's own, as
    /// with [`own_gpu`](Self::own_gpu), because the one a test binary shares
    /// was made before anybody could ask.
    pub fn gpu_memory(&mut self, memory: crate::GpuMemory) {
        self.gpu = crate::renderer::GpuSlot::lazy(memory);
    }

    /// Stand where a machine without a usable Vulkan adapter stands.
    pub fn without_gpu(&mut self) {
        self.gpu = crate::renderer::GpuSlot::Absent;
    }

    /// Say what the desktop prefers, as the portal would: an effect that reads
    /// [`appearance`](crate::appearance::appearance) runs again, as on a
    /// change.
    ///
    /// Until a test calls this or [`appearance_portal`](Self::appearance_portal),
    /// a headless app reads [`Appearance::default`](crate::appearance::Appearance)
    /// and asks no desktop, so it reads the same on every machine.
    pub fn set_appearance(&mut self, appearance: crate::appearance::Appearance) {
        crate::appearance::set_appearance(appearance);
    }

    /// Answer [`appearance`](crate::appearance::appearance) from a Settings
    /// portal served on the other end of `stream`, rather than the session
    /// bus's.
    ///
    /// # Panics
    ///
    /// If `appearance()` is listening already: both would write.
    #[cfg(feature = "appearance")]
    pub fn appearance_portal(&mut self, stream: std::os::unix::net::UnixStream) {
        use crate::appearance::portal;
        assert!(portal::start_peer(), "appearance() is listening already");
        self.appearance_answer = Some(portal::listen(
            zbus::connection::Builder::unix_stream(stream).p2p().build(),
        ));
    }

    /// Wait for the first answer of the portal given to
    /// [`appearance_portal`](Self::appearance_portal), for `timeout` at most,
    /// as `App::run` does before its first frame under
    /// [`App::appearance_timeout`](crate::App::appearance_timeout).
    #[cfg(feature = "appearance")]
    pub fn wait_for_appearance(&mut self, timeout: std::time::Duration) {
        crate::appearance::FirstAnswer::new(self.appearance_answer.take(), timeout).wait();
    }

    /// Stand where a compositor without subsurfaces stands: a buffer that
    /// would cover only the content covers the whole surface instead.
    pub fn without_subsurfaces(&mut self) {
        self.host.without_subsurfaces = true;
    }

    /// Whether the compositor was ever asked to lock the session.
    pub fn lock_asked(&self) -> bool {
        self.host.lock.asked
    }

    /// Whether a device and a renderer are held right now.
    pub fn holds_gpu(&self) -> bool {
        self.gpu.held().is_some() && self.renderer.is_some()
    }

    /// What [`App::quit_on_last_surface`](crate::App::quit_on_last_surface)
    /// says: whether closing the last surface ends the loop.
    pub fn quit_on_last_surface(&mut self, quit: bool) {
        self.quit_on_last_surface = quit;
    }

    /// Declare a surface before the loop runs, as `App::add_surface` does.
    ///
    /// The id it returns is what `spawn_popup` wants for a parent, and what
    /// every accessor here is asked about.
    pub fn surface<W, F>(&mut self, config: SurfaceConfig, widget_fn: F) -> SurfaceId
    where
        W: Widget + 'static,
        F: FnOnce() -> W,
    {
        let id = SurfaceId::next();

        // Through the trait, not beside it: a fixed-size bar declares its
        // reservation once, at birth, and if the driver wrote that number down
        // itself the recorder would be holding an answer rather than a request.
        self.host.create_surface(id, &config);
        self.surfaces.add(ManagedSurface::build(
            id,
            config,
            || Box::new(widget_fn()),
            &mut self.tree,
        ));
        id
    }

    /// Plug a monitor in, under the connector name it would report. Returns
    /// the id it was minted, which is what
    /// [`SurfaceConfig::output`](crate::surface::SurfaceConfig::output) pins a
    /// surface to and what [`disconnect_output`](Self::disconnect_output)
    /// takes back.
    ///
    /// The id is the compositor's to hand out rather than the caller's, which
    /// is why this takes a name and not the whole [`OutputInfo`]: ids are
    /// minted once and never reused, and an application that could choose one
    /// could choose one that has already been a monitor.
    pub fn connect_output(&mut self, name: &str) -> OutputId {
        self.host.connect_output(name)
    }

    /// Unplug one. The reactive list loses it, and so does everything that
    /// said which output a surface was on.
    pub fn disconnect_output(&mut self, id: OutputId) {
        self.host.disconnect_output(id)
    }

    /// Say the compositor mapped a surface onto an output, which is what a
    /// `wl_surface` enter event says and what
    /// [`surface_output`](crate::outputs::surface_output) reports afterwards.
    pub fn enter_output(&mut self, surface: SurfaceId, output: OutputId) {
        outputs::surface_entered_output(surface, output);
    }

    /// Say what the compositor confirmed for one surface: its size, and the
    /// scale it sent with it. Until a surface is configured there is no size to
    /// draw at and [`step`](Self::step) does nothing for it — which is what an
    /// unconfigured surface does in the real loop.
    pub fn configure(&mut self, id: SurfaceId, width: u32, height: u32, scale: f32) {
        self.configure_size(id, width, height);
        self.send_scale(id, scale);
    }

    /// Configure a surface's size, and nothing about its scale. If none has
    /// been sent, it is drawn at 1, the scale Wayland defines a surface to have
    /// before it is told one; one that arrives later is a scale change.
    pub fn configure_size(&mut self, id: SurfaceId, width: u32, height: u32) {
        let surface = self.host.get_mut(id);
        surface.width = width;
        surface.height = height;
        surface.configured = true;
        surface.pending_popup_size = None;
    }

    /// Stop sending one surface its frame callbacks, as a compositor does for
    /// a surface whose output is off. What it has committed stays unshown, and
    /// the loop has to wait for it rather than draw past it.
    pub fn hold_frame_callbacks(&mut self, id: SurfaceId) {
        self.host.get_mut(id).callbacks_held = true;
    }

    /// Send them again: the next [`step`](Self::step) begins with the one that
    /// was held.
    pub fn release_frame_callbacks(&mut self, id: SurfaceId) {
        self.host.get_mut(id).callbacks_held = false;
    }

    /// How long `App::run` would sleep before its next iteration, were this its
    /// loop: `None` blocks until the compositor or a ping says something.
    ///
    /// Asked of the function the loop asks, with one thing left out — a wake
    /// request, whose flag is process-wide and so, in a test binary, as likely
    /// to be another application's as this one's.
    pub fn next_wait(&mut self) -> Option<std::time::Duration> {
        crate::loop_timeout(
            &mut self.host,
            &self.surfaces,
            &self.gpu,
            false,
            Instant::now(),
        )
    }

    /// Send a surface the scale to draw at, as `preferred_buffer_scale` or a
    /// fractional scale does — before it is configured, or after.
    pub fn send_scale(&mut self, id: SurfaceId, scale: f32) {
        let surface = self.host.get_mut(id);
        surface.scale = scale;
    }

    /// Queue a press and a release at a point on one surface, in logical
    /// coordinates: the compositor's, which a surface's zoom is not in.
    ///
    /// They are delivered by the next [`step`](Self::step), because that is when
    /// the frame that carries them opens — the same order the compositor's own
    /// events arrive in.
    pub fn click(&mut self, id: SurfaceId, x: f32, y: f32) {
        let now = Instant::now();
        self.event_at(id, Event::mouse_down(x, y, MouseButton::Left), now);
        self.event_at(id, Event::mouse_up(x, y, MouseButton::Left), now);
    }

    /// Queue any event for one surface, at a moment you name — so a gesture
    /// can be played through the application at the speed it is meant to
    /// have. A widget handed it reads that moment from
    /// [`Tree::event_instant`](crate::tree::Tree::event_instant).
    ///
    /// Delivered by the next [`step`](Self::step), in the order queued, as
    /// [`click`](Self::click)'s are.
    ///
    /// A press is counted here, as the platform counts a compositor's: its
    /// `count` says which press of a run it is, measured against the presses
    /// queued before it, and whatever count it was queued with is replaced.
    pub fn event_at(&mut self, id: SurfaceId, mut event: Event, at: Instant) {
        self.clicks.observe(id, at, &mut event);
        self.host.get_mut(id).events.push((at, event));
    }

    /// One frame: open it, route what is queued, measure, paint, present.
    ///
    /// Returns why the loop ended, or `None` if it did not: closing the last
    /// surface is `Some(ExitReason::Quit)`. Nothing here stops a test stepping
    /// again afterwards, and nothing good comes of it — the real loop returns.
    ///
    /// The moment is the caller's, so an animation can be walked through
    /// without sleeping.
    pub fn step(&mut self) -> Option<crate::ExitReason> {
        self.step_at(Instant::now())
    }

    /// [`step`](Self::step), at a moment you name.
    pub fn step_at(&mut self, at: Instant) -> Option<crate::ExitReason> {
        // The compositor's half of the frame before: what it was shown, it
        // says it has shown — unless it has been told to hold its tongue.
        for surface in self.host.surfaces.values_mut() {
            if !surface.callbacks_held && surface.pacing.callback_pending() {
                surface.pacing.callback_done();
            }
        }
        let ctx = LoopContext {
            wayland_state: &mut self.host,
            surface_manager: &mut self.surfaces,
            gpu: &mut self.gpu,
            renderer: &mut self.renderer,
            quit_on_last_surface: self.quit_on_last_surface,
        };
        iterate(ctx, &mut self.tree, &mut self.layout_roots, Some(at))
    }

    fn root(&self, id: SurfaceId) -> WidgetId {
        self.surfaces
            .get(id)
            .unwrap_or_else(|| missing(id))
            .widget_id
    }

    fn target(&self, id: SurfaceId) -> &RenderTarget {
        self.surfaces
            .get(id)
            .and_then(|s| s.wgpu_surface.as_ref())
            .expect("no target; step once after configuring")
    }

    /// The name of the adapter every surface here draws with.
    ///
    /// A harness that measures has to be able to say what produced the number:
    /// the same frame costs one thing on a GPU and another on lavapipe, and a
    /// timing that does not name its adapter is a claim about neither.
    pub fn adapter_name(&self) -> &str {
        self.gpu.held().map_or("", |gpu| &gpu.adapter_info.name)
    }

    /// The size a surface's root widget was measured at, in the surface's own
    /// pixels: the compositor's over its zoom.
    pub fn root_size(&self, id: SurfaceId) -> (f32, f32) {
        let bounds = self.tree.get_bounds(self.root(id)).unwrap_or_default();
        (bounds.width, bounds.height)
    }

    /// The size of the buffer a surface's last frame was drawn into, in
    /// physical pixels — the size the compositor gave it times the scale of its
    /// output.
    pub fn physical_size(&self, id: SurfaceId) -> (u32, u32) {
        let target = self.target(id);
        (target.width(), target.height())
    }

    /// Every reservation a surface has asked for, oldest first. A frame that
    /// republishes one it already sent is not the same as one that says nothing,
    /// and only a list can tell them apart.
    pub fn exclusive_zones_asked(&self, id: SurfaceId) -> &[i32] {
        &self.host.get(id).exclusive_zones
    }

    /// Every margin asked for, oldest first.
    pub fn margins_asked(&self, id: SurfaceId) -> &[crate::surface::Margin] {
        &self.host.get(id).margins
    }

    /// The edge each of those reservations was asked to apply to, in step with
    /// them: `None` where none was sent, and the one the anchor gives stands.
    pub fn exclusive_edges_asked(&self, id: SurfaceId) -> &[Option<crate::surface::Edge>] {
        &self.host.get(id).exclusive_edges
    }

    /// Every input region a surface has asked for, oldest first. `None` is the
    /// whole surface, and an empty list is a surface that takes no input at
    /// all.
    pub fn input_regions_asked(&self, id: SurfaceId) -> &[Option<Vec<Rect>>] {
        &self.host.get(id).input_regions
    }

    /// Whether input reaches a point of a surface, by the reading the
    /// compositor gives the last region it was handed: the area the surface
    /// takes, then every declaration the frame made, in order.
    ///
    /// A surface whose tree has never declared anything takes input
    /// everywhere, which is what it asked for by saying nothing.
    pub fn input_reaches(&self, id: SurfaceId, x: f32, y: f32) -> bool {
        let (x, y) = (x.floor() as i32, y.floor() as i32);
        let surface = self.host.get(id);

        // Before the tree has declared anything, the answer is whatever the
        // surface itself asked for at birth or through a handle — which is
        // "everywhere" only when it asked for nothing.
        let Some(request) = surface.input_requests.last() else {
            return match surface.input_regions.last() {
                None | Some(None) => true,
                Some(Some(rects)) => rects.iter().any(|r| r.contains(x as f32, y as f32)),
            };
        };

        // The compositor's reading of the program it was handed: the
        // area the surface takes, then every declaration in order.
        // Here rather than beside the type, because nothing the library
        // does asks this question — only a test does.
        let mut takes = request.base.iter().any(|r| r.contains(x, y));
        for op in &request.ops {
            if op.rect.contains(x, y) {
                takes = op.takes;
            }
        }
        takes
    }

    /// How many times a surface has published a derived input region. A frame
    /// that changes nothing must not add to this.
    pub fn input_regions_published(&self, id: SurfaceId) -> usize {
        self.host.get(id).input_requests.len()
    }

    /// Every place a surface put a buffer smaller than itself, oldest first,
    /// in logical surface coordinates: one for each time it moved.
    pub fn buffer_origins(&self, id: SurfaceId) -> &[(i32, i32)] {
        &self.host.get(id).buffer_origins
    }

    /// Every blur region a surface was handed, oldest first, in logical
    /// pixels. An empty one withdraws the last.
    ///
    /// Every call, not every change: a frame that repaints under an unchanged
    /// blur hands it over again, and it is the platform that drops the repeat.
    pub fn blur_regions_asked(&self, id: SurfaceId) -> &[Vec<Rect>] {
        &self.host.get(id).blur_regions
    }

    /// The rectangle a popup was anchored to when it was made, on its parent
    /// surface, in the compositor's pixels.
    pub fn popup_anchor_rect(&self, id: SurfaceId) -> Option<Rect> {
        self.host.get(id).anchor_rect
    }

    /// Every size a content-sized popup asked to be repositioned to, oldest
    /// first.
    pub fn popup_sizes_asked(&self, id: SurfaceId) -> &[(u32, u32)] {
        &self.host.get(id).popup_sizes_asked
    }

    /// The sizes a surface has asked for, oldest first.
    pub fn sizes_asked(&self, id: SurfaceId) -> &[(u32, u32)] {
        &self.host.get(id).sizes_asked
    }

    /// Every buffer commit that latched a new size, oldest first, with the
    /// logical size the buffer stands for, or `None` where it is the size it
    /// was before: the compositor placing the box for the new size around the
    /// buffer it already shows (#900).
    pub fn size_commits(&self, id: SurfaceId) -> &[SizeCommit] {
        &self.host.get(id).size_commits
    }

    /// Every logical size a surface has declared its buffer stands for, oldest
    /// first — what a `wp_viewport` destination says, beside the buffer
    /// [`physical_size`](Self::physical_size) reports. The two are what a
    /// compositor reads together, and a test that reads only one of them
    /// cannot see them disagree.
    pub fn viewport_destinations(&self, id: SurfaceId) -> &[(u32, u32)] {
        &self.host.get(id).viewport_destinations
    }

    /// The physical size of every render target built for a surface, oldest
    /// first. A target the loop resized is not built again, so a surface drawn
    /// at its scale from the start shows one entry, at that scale.
    pub fn targets_built(&self, id: SurfaceId) -> Vec<(u32, u32)> {
        self.host
            .targets_built
            .borrow()
            .get(&id)
            .cloned()
            .unwrap_or_default()
    }

    /// Every damage rectangle a surface reported, oldest first: `(x, y,
    /// width, height)` in buffer pixels, as `wl_surface.damage_buffer` takes
    /// it.
    pub fn damage_reported(&self, id: SurfaceId) -> &[(i32, i32, i32, i32)] {
        &self.host.get(id).damage
    }

    /// How many frames a surface has presented and had its callback re-armed.
    pub fn frames_presented(&self, id: SurfaceId) -> u32 {
        self.host.get(id).frame_callbacks
    }

    /// Every surface the compositor was told to build, oldest first — including
    /// the ones an application spawned at runtime, and popups.
    pub fn surfaces_created(&self) -> &[SurfaceId] {
        &self.host.created
    }

    /// Every surface the compositor was told to tear down, in the order it was
    /// told.
    pub fn surfaces_destroyed(&self) -> &[SurfaceId] {
        &self.host.destroyed
    }

    /// The surfaces the application itself still holds, in the order the ids
    /// were handed out — what the next frame would draw on.
    ///
    /// The other half of [`surfaces_destroyed`](Self::surfaces_destroyed): a
    /// surface the compositor was told to destroy and the application goes on
    /// holding is abandoned rather than torn down, and only these two
    /// together can say so.
    pub fn surfaces_live(&self) -> Vec<SurfaceId> {
        let mut ids: Vec<SurfaceId> = self.surfaces.ids().collect();
        ids.sort_by_key(SurfaceId::raw);
        ids
    }

    /// Every cursor shape the seat was asked for, oldest first. The seat's and
    /// not a surface's: a shape goes out against the pointer's latest enter,
    /// whichever surface that was.
    pub fn cursors_asked(&self) -> &[crate::reactive::CursorIcon] {
        &self.host.cursors
    }

    /// Another application copies `text`: the seat now offers it as `kind`.
    /// Nothing is read until the application pastes.
    pub fn offer_selection(&mut self, kind: crate::reactive::SelectionKind, text: &str) {
        self.host.offer(kind, text.to_owned());
    }

    /// Every selection read the application asked the seat for, oldest first.
    pub fn selection_reads(&self) -> &[crate::reactive::SelectionKind] {
        &self.host.selection_reads
    }

    /// Say the compositor granted the lock the application asked for, which is
    /// what `ext_session_lock_v1.locked` says. Until it does, the application
    /// sits in [`LockState::Locking`](crate::session_lock::LockState::Locking),
    /// with its lock surfaces already asked for — a compositor answers a round
    /// trip later, may wait for those surfaces to draw first, and may refuse
    /// through [`finish_lock`](Self::finish_lock).
    pub fn grant_lock(&mut self) {
        self.host.lock.granted = true;
        self.host.lock.events.push(LockEvent::Locked);
    }

    /// Say the compositor ended the lock, which is what
    /// `ext_session_lock_v1.finished` says: sent in place of `locked` when it
    /// refuses, or later when the lock ends without the application's unlock.
    /// Either way the lock object is gone, as `finished` clears `active_lock`.
    pub fn finish_lock(&mut self) {
        crate::Platform::unlock_session(&mut self.host);
        self.host.lock.events.push(LockEvent::Finished);
    }

    /// Whether the compositor is holding a lock grant. The application's own
    /// view of it is [`session_locked`](crate::session_lock::session_locked);
    /// this is the half that says the unlock reached the compositor.
    pub fn is_locked(&self) -> bool {
        self.host.lock.granted
    }

    /// Every lock surface the compositor was asked for, oldest first: the id,
    /// the output it was to cover, and whether it was accepted. Refused asks
    /// are in it, because a refusal that repeats is the whole of what #422
    /// looked like from here.
    pub fn lock_surface_requests(&self) -> &[(SurfaceId, OutputId, bool)] {
        &self.host.lock.requests
    }

    /// The lock surfaces it accepted, oldest first — the asks above, less the
    /// refusals.
    pub fn lock_surfaces_created(&self) -> Vec<(SurfaceId, OutputId)> {
        self.host
            .lock
            .requests
            .iter()
            .filter(|(_, _, accepted)| *accepted)
            .map(|(id, output, _)| (*id, *output))
            .collect()
    }

    /// The colour at one pixel of a surface's last frame, in physical
    /// coordinates.
    pub fn read_pixel(&self, id: SurfaceId, x: u32, y: u32) -> [u8; 4] {
        match self.target(id) {
            RenderTarget::Offscreen(offscreen) => offscreen.read_pixel(x, y),
            RenderTarget::Swapchain(_) => panic!("a headless surface has no swapchain"),
        }
    }

    /// A surface's whole last frame, RGBA row by row in physical pixels — for
    /// comparing two frames rather than sampling points of one.
    pub fn read_frame(&self, id: SurfaceId) -> Vec<u8> {
        match self.target(id) {
            RenderTarget::Offscreen(offscreen) => offscreen.read_pixels(),
            RenderTarget::Swapchain(_) => panic!("a headless surface has no swapchain"),
        }
    }

    /// Hold this application's image decodes until the hold is released or
    /// dropped, so a frame can be stepped while a raster source is still
    /// pending — which otherwise depends on how fast the worker is.
    pub fn hold_image_decodes(&self) -> DecodeHold {
        crate::image_decode::hold()
    }

    /// Block until every image decode this application started has finished
    /// and queued its result. The result is applied by the next
    /// [`step`](Self::step), as the loop applies any background write.
    ///
    /// Panics if the decodes are held.
    pub fn wait_for_image_decodes(&self) {
        crate::image_decode::wait();
    }

    /// How many image decodes this application has started.
    pub fn image_decodes_started(&self) -> u64 {
        crate::image_decode::started()
    }

    /// How many bytes of decoded pixels the image cache is holding — the
    /// pixels waiting for the renderer, which lets go of them once uploaded.
    pub fn image_bytes_held(&self) -> usize {
        crate::image_decode::held_bytes()
    }

    /// How many image textures the renderer holds.
    pub fn image_textures(&self) -> usize {
        self.renderer
            .as_ref()
            .map_or(0, |renderer| renderer.image_textures())
    }

    /// How many textures the renderer holds for layers — drawn into, blurred
    /// into, or waiting in the pool for one.
    pub fn layer_textures(&self) -> usize {
        self.renderer
            .as_ref()
            .map_or(0, |renderer| renderer.layer_textures())
    }

    /// Drop every texture the renderer holds for layers, as a release would,
    /// so a test can ask what a frame does with a layer it lays down from a
    /// texture that is gone.
    pub fn forget_layer_textures(&mut self) {
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.forget_layer_textures();
        }
    }

    /// How many textures the renderer holds for texts it draws as quads —
    /// turned, scaled, or cut by a shape their box does not cut like.
    pub fn text_textures(&self) -> usize {
        self.renderer
            .as_ref()
            .map_or(0, |renderer| renderer.text_textures())
    }

    /// How many atlas pages the renderer holds small images on.
    pub fn image_atlas_pages(&self) -> usize {
        self.renderer
            .as_ref()
            .map_or(0, |renderer| renderer.image_atlas_pages())
    }

    /// What the videos drawn so far have cost the GPU.
    #[cfg(feature = "video")]
    pub fn video_counts(&self) -> VideoCounts {
        self.renderer
            .as_ref()
            .map_or_else(Default::default, |renderer| renderer.video_counts())
    }

    /// Drop every image texture the renderer holds, as eviction would, so a
    /// test can ask what happens when one that was uploaded is needed again.
    pub fn forget_image_textures(&mut self) {
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.forget_image_textures();
        }
    }
}

pub use crate::image_decode::DecodeHold;
#[cfg(feature = "video")]
pub use crate::renderer::VideoCounts;
#[cfg(feature = "video")]
pub use crate::video::frame::{VideoColour, VideoFrame, VideoMatrix, VideoOrientation};

/// A [`video`](crate::widgets::video()) that shows the frames `frames` holds
/// and opens no file, so what a frame becomes can be tested without a decoder.
#[cfg(feature = "video")]
pub fn video_frames<M>(
    frames: impl crate::reactive::IntoSignal<Option<VideoFrame>, M>,
) -> crate::widgets::Video {
    crate::widgets::Video::of_frames(frames.into_signal())
}

/// Block until every image decode and SVG raster this thread's application
/// started has finished, and say how many it has started in all — for a test
/// that drives a `Renderer` itself rather than a [`Headless`]: a count that
/// moved across a frame is a frame that asked for pixels, which wait in the
/// decode cache for the next frame to upload them.
pub fn finish_image_decodes() -> u64 {
    crate::image_decode::wait();
    crate::image_decode::started()
}

#[cfg(test)]
mod new_or_skip {
    use super::Headless;

    /// It skips only where `new` has nothing to give: one that always said
    /// `None` would skip every test that asks it, green, on an adapter too.
    #[test]
    fn gives_an_application_wherever_new_does() {
        let has_adapter = Headless::new().is_some();
        assert_eq!(Headless::new_or_skip().is_some(), has_adapter);
    }
}

#[cfg(test)]
mod the_two_refusals_the_loop_cannot_reach {
    use super::*;

    /// A cover is refused without a lock to hang it on, and refused for a
    /// monitor that is not there.
    ///
    /// Beside the recorder rather than in `tests/headless_app.rs` because the
    /// loop reaches neither: it asks for a cover only while a lock is
    /// held, and only for an output the list holds. What makes them
    /// load-bearing anyway is the case where the list and the registry
    /// disagree — the second refusal is what #422's phantom ran into, sixty
    /// times a second.
    #[test]
    fn a_cover_is_refused_without_a_lock_and_for_a_monitor_that_is_not_there() {
        let mut recorder = Recorder::default();
        let screen = recorder.connect_output("eDP-1");
        let phantom = OutputId::from_raw(9);

        assert!(
            !recorder.create_lock_surface(SurfaceId::next(), screen),
            "no lock has been asked for yet"
        );

        assert!(recorder.start_session_lock());
        assert!(
            !recorder.create_lock_surface(SurfaceId::next(), phantom),
            "an output the registry never gave that id to"
        );
        assert!(
            recorder.create_lock_surface(SurfaceId::next(), screen),
            "and the monitor that is really there is covered"
        );

        let accepted: Vec<bool> = recorder
            .lock
            .requests
            .iter()
            .map(|(_, _, accepted)| *accepted)
            .collect();
        assert_eq!(
            accepted,
            [false, false, true],
            "every ask is kept, refused or not"
        );
    }
}

/// An application forgets what it left on its thread, so the next one there
/// starts clean — `reset_thread_state`, the same sequence `App::drop` runs and
/// in the same place.
///
/// `App` has done this since it existed; `Headless` never did, because every
/// test in `tests/` builds one application and cargo gives each test a thread
/// of its own, so no second application ever ran on a thread that had already
/// held one. `benches/scroll_list` is the first caller that does, and the worst
/// of what it inherited was the `Unregister` jobs a dropped tree queues: the
/// next application's widgets are handed the same ids, and answer to them. Its
/// list of two hundred rows painted two children a frame.
///
/// What it does *not* do is clear the process-wide half — the wake flag and
/// the ingress sender. `App::drop` may, because a program has one application;
/// this must not, because a test binary runs several at once and clearing them
/// reaches into somebody else's. The background writes this application's
/// workers queued are its own, and go with it.
impl Drop for Headless {
    fn drop(&mut self) {
        // The surfaces first. Each disposes its reactive owner as it goes, and
        // an owner disposed after the arena is wiped names somebody else's
        // signals.
        drop(std::mem::take(&mut self.surfaces));
        // And the renderer, whose textures report their eviction to the image
        // cache as they go: dropped after the reset, those reports would be
        // left for the next application on this thread to act on.
        drop(self.renderer.take());
        crate::reset_thread_state(&mut self.tree);
    }
}

#[cfg(test)]
mod one_device_for_the_binary {
    use super::*;

    /// Two applications in one process are handed the same context, so the
    /// second pays nothing for an adapter. Without it #275's list of scenarios
    /// is a list of Vulkan devices.
    ///
    /// The identity is not observable through [`Headless`]'s public surface,
    /// which is why this is a unit test rather than one in
    /// `tests/headless_app.rs`: an accessor added so a test could look would
    /// outlive the test.
    #[test]
    fn two_applications_are_handed_the_same_device() {
        let Some(first) = Headless::new_or_skip() else {
            return;
        };
        let second = Headless::new().expect("the first one had an adapter");

        assert!(
            std::ptr::eq(first.gpu.held().unwrap(), second.gpu.held().unwrap()),
            "a second application built a context of its own"
        );
    }
}

#[cfg(test)]
mod the_next_application_on_this_thread {
    use super::*;
    use crate::layout::Flex;
    use crate::widgets::{Color, container};

    /// The list two applications in a row each put on a surface, white on a
    /// black surface so that a row which is there and a row which is not are
    /// one pixel apart.
    fn rows() -> impl Widget + 'static {
        container()
            .layout(Flex::column())
            .children((0..200).map(|_| {
                container()
                    .width(40.0)
                    .height(10.0)
                    .background(Color::WHITE)
            }))
    }

    /// A second application does not inherit the first one's teardown.
    ///
    /// Dropping a tree queues an `Unregister` job per widget, and the next
    /// application's widgets are handed the same ids: without the reset, the
    /// second application's rows were unregistered by the first's departure
    /// before they had drawn once, and its surface came up black. Every test in
    /// `tests/` builds one application, and cargo gives each test a thread of
    /// its own, so nothing asked this until a benchmark played one script
    /// twice.
    #[test]
    fn does_not_inherit_the_last_one_tearing_its_widgets_down() {
        let Some(mut first) = Headless::new_or_skip() else {
            return;
        };
        let white = drew_a_row(&mut first);
        assert_eq!(white, [255, 255, 255, 255], "the first application's row");
        drop(first);

        let mut second = Headless::new().expect("the first one had an adapter");
        assert_eq!(
            drew_a_row(&mut second),
            white,
            "the second application's row is not the one the first one drew"
        );
    }

    /// One surface, one frame, and the colour where the third row should be.
    fn drew_a_row(app: &mut Headless) -> [u8; 4] {
        let id = app.surface(
            SurfaceConfig::new()
                .width(100)
                .height(200)
                .background_color(Color::BLACK),
            rows,
        );
        app.configure(id, 100, 200, 1.0);
        app.step();
        app.read_pixel(id, 20, 25)
    }
}

#[cfg(test)]
mod the_hover_after_a_frame {
    use super::*;
    use crate::layout::Flex;
    use crate::reactive::{CursorIcon, RwSignal, create_signal};
    use crate::widgets::{Scroll, ScrollSource, container};
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    type Heard = Rc<RefCell<Vec<(usize, bool)>>>;

    /// The pointer arrives at `(x, y)` on `id`, and the frame that follows is
    /// drawn.
    fn rest_at(app: &mut Headless, id: SurfaceId, x: f32, y: f32) {
        let now = Instant::now();
        app.event_at(id, Event::mouse_enter(x, y), now);
        app.event_at(id, Event::mouse_move(x, y), now);
        app.step();
    }

    /// Four 100×50 rows in a 100×100 scroller, each saying when it is
    /// hovered; row 0 asks for the hand, and takes the focus.
    fn rows_with_a_hand(app: &mut Headless, heard: &Heard) -> SurfaceId {
        let rows_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(100), move || {
            let rows = (0..4).map(|n| {
                let heard = rows_heard.clone();
                let row = container()
                    .width(100.0)
                    .height(50.0)
                    .focusable(n == 0)
                    .on_hover(move |hovered| heard.borrow_mut().push((n, hovered)));
                if n == 0 {
                    row.cursor(CursorIcon::Pointer).into_any()
                } else {
                    row.into_any()
                }
            });
            container()
                .width(100.0)
                .height(100.0)
                .scroll(Scroll::vertical())
                .child(container().layout(Flex::column()).children(rows))
        });
        app.configure(id, 100, 100, 1.0);
        app.step();
        id
    }

    /// Two 100×50 rows in a column, the first as tall as `tall`, each saying
    /// when it is hovered, with the pointer resting on the second; a click on
    /// the second calls `clicked`.
    fn column(
        app: &mut Headless,
        heard: &Heard,
        tall: RwSignal<f32>,
        clicked: impl Fn() + 'static,
    ) -> SurfaceId {
        let rows_heard = heard.clone();
        let clicked = Rc::new(clicked);
        let id = app.surface(SurfaceConfig::new().width(100).height(200), move || {
            let say = |n: usize| {
                let heard = rows_heard.clone();
                move |hovered| heard.borrow_mut().push((n, hovered))
            };
            let clicked = clicked.clone();
            container()
                .layout(Flex::column())
                .child(container().width(100.0).height(tall).on_hover(say(0)))
                .child(
                    container()
                        .width(100.0)
                        .height(50.0)
                        .on_hover(say(1))
                        .on_click(move || clicked()),
                )
        });
        app.configure(id, 100, 200, 1.0);
        app.step();
        rest_at(app, id, 50.0, 75.0);
        assert_eq!(heard.take(), [(1, true)], "the pointer rests on row 1");
        id
    }

    /// A wheel step under a still pointer, and once the frame is drawn the
    /// hover and the cursor are worked out where the pointer is (#842). Row 0
    /// shows the hand; row 1, now under the pointer, shows none.
    #[test]
    fn moves_with_what_a_scroll_moved() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let id = rows_with_a_hand(&mut app, &heard);
        rest_at(&mut app, id, 50.0, 25.0);
        assert_eq!(heard.take(), [(0, true)], "the pointer rests on row 0");
        assert_eq!(app.cursors_asked().last(), Some(&CursorIcon::Pointer));

        app.event_at(
            id,
            Event::scroll(50.0, 25.0, 0.0, 50.0, ScrollSource::Wheel),
            Instant::now(),
        );
        app.step();
        assert_eq!(heard.take(), [(0, false), (1, true)]);
        assert_eq!(app.cursors_asked().last(), Some(&CursorIcon::Default));
    }

    /// Not only a scroll: a row above the pointer that grows pushes the row
    /// under it down, and the hover goes to what is under the pointer now.
    #[test]
    fn moves_with_what_a_layout_moved() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let tall = create_signal(50.0f32);
        column(&mut app, &heard, tall, || {});
        tall.set(100.0);
        app.step();
        assert_eq!(heard.take(), [(1, false), (0, true)]);
    }

    /// A row that grows under the pointer, in a box that does not: only its
    /// size changed, and that is enough.
    #[test]
    fn moves_with_a_row_that_grows_under_it() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let tall = create_signal(50.0f32);
        let row_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(200), move || {
            let heard = row_heard.clone();
            container().width(100.0).height(200.0).child(
                container()
                    .width(100.0)
                    .height(tall)
                    .on_hover(move |hovered| heard.borrow_mut().push((0, hovered))),
            )
        });
        app.configure(id, 100, 200, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 75.0);
        assert!(heard.take().is_empty(), "the pointer rests below the row");
        tall.set(100.0);
        app.step();
        assert_eq!(heard.take(), [(0, true)]);
    }

    /// A row pushed under the pointer without changing size: only where it
    /// is changed, and that is enough.
    #[test]
    fn moves_with_a_row_pushed_under_it() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let above = create_signal(0.0f32);
        let row_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(200), move || {
            let heard = row_heard.clone();
            container()
                .width(100.0)
                .height(200.0)
                .padding(move || crate::widgets::Padding::default().with_top(above.get()))
                .child(
                    container()
                        .width(100.0)
                        .height(50.0)
                        .on_hover(move |hovered| heard.borrow_mut().push((0, hovered))),
                )
        });
        app.configure(id, 100, 200, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 75.0);
        assert!(heard.take().is_empty(), "the pointer rests below the row");
        above.set(50.0);
        app.step();
        assert_eq!(heard.take(), [(0, true)]);
    }

    /// A child built where the pointer is: nothing moved, something appeared.
    #[test]
    fn moves_to_a_child_built_under_it() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let shown = create_signal(false);
        let child_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(200), move || {
            let heard = child_heard.clone();
            container().width(100.0).height(200.0).child(move || {
                let heard = heard.clone();
                shown.get().then(|| {
                    container()
                        .width(100.0)
                        .height(50.0)
                        .on_hover(move |hovered| heard.borrow_mut().push((0, hovered)))
                })
            })
        });
        app.configure(id, 100, 200, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 25.0);
        shown.set(true);
        app.step();
        assert_eq!(heard.take(), [(0, true)]);
    }

    /// A surface that changed size may have moved under the pointer — one
    /// anchored at its bottom grows upwards — so the point it last had is not
    /// trusted: the hover waits for the pointer to say where it is.
    #[test]
    fn waits_after_a_resize_for_the_pointer_to_say_where_it_is() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let tall = create_signal(50.0f32);
        let id = column(&mut app, &heard, tall, || {});
        app.configure(id, 100, 300, 1.0);
        app.step();
        tall.set(100.0);
        app.step();
        assert!(heard.take().is_empty(), "nothing at a point not trusted");
        app.event_at(id, Event::mouse_move(50.0, 75.0), Instant::now());
        app.step();
        assert_eq!(
            heard.take(),
            [(1, false), (0, true)],
            "until the pointer says"
        );
    }

    /// A surface that asked to close takes no more input (#675), and the
    /// hover worked out again is input of a kind: the row that grew under the
    /// pointer as the dialog went hears nothing.
    #[test]
    fn is_not_worked_out_on_a_surface_that_asked_to_close() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let tall = create_signal(50.0f32);
        let me: Rc<Cell<Option<SurfaceId>>> = Rc::default();
        let closing = me.clone();
        let id = column(&mut app, &heard, tall, move || {
            tall.set(100.0);
            if let Some(id) = closing.get() {
                crate::surface::surface_handle(id).close();
            }
        });
        me.set(Some(id));
        app.click(id, 50.0, 75.0);
        app.step();
        assert!(
            heard.take().is_empty(),
            "row 0 grew under the pointer, unheard"
        );
    }

    /// What a removal uncovers: nothing moved or changed size, but the
    /// overlay that covered the row is gone, and the row hears its hover.
    #[test]
    fn moves_to_what_a_removal_uncovers() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let shown = create_signal(true);
        let base_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(100), move || {
            let heard = base_heard.clone();
            container()
                .width(100.0)
                .height(50.0)
                .layout(crate::layout::ZStack::new())
                .child(
                    container()
                        .width(100.0)
                        .height(50.0)
                        .on_hover(move |hovered| heard.borrow_mut().push((0, hovered))),
                )
                .child(move || {
                    shown.get().then(|| {
                        container()
                            .width(100.0)
                            .height(50.0)
                            .background(crate::widgets::Color::RED)
                    })
                })
        });
        app.configure(id, 100, 100, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 25.0);
        assert!(heard.take().is_empty(), "the overlay covers the row");
        shown.set(false);
        app.step();
        assert_eq!(heard.take(), [(0, true)]);
    }

    /// The same overlay playing an exit stops taking events as the exit
    /// starts, and the row hears its hover then, not when the exit ends.
    #[test]
    fn moves_to_what_an_exit_uncovers_as_it_starts() {
        use crate::animation::{Animate, TimingFunction, Transition};
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let shown = create_signal(true);
        let base_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(100), move || {
            let heard = base_heard.clone();
            container()
                .width(100.0)
                .height(50.0)
                .layout(crate::layout::ZStack::new())
                .child(
                    container()
                        .width(100.0)
                        .height(50.0)
                        .on_hover(move |hovered| heard.borrow_mut().push((0, hovered))),
                )
                .child(move || {
                    shown.get().then(|| {
                        container()
                            .width(100.0)
                            .height(50.0)
                            .background(crate::widgets::Color::RED)
                            .opacity(
                                1.0.transition(Transition::new(1000.0, TimingFunction::Linear))
                                    .exiting_to(0.0),
                            )
                    })
                })
        });
        app.configure(id, 100, 100, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 25.0);
        assert!(heard.take().is_empty(), "the overlay covers the row");
        shown.set(false);
        app.step();
        assert_eq!(heard.take(), [(0, true)]);
    }

    /// A list scrolled to its end that loses a row is clamped back in layout,
    /// and what that pulls under the pointer hears its hover.
    #[test]
    fn moves_with_a_scroll_clamped_by_content_that_shrank() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let rows = create_signal(vec![0usize, 1, 2]);
        let rows_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(100), move || {
            let heard = rows_heard.clone();
            container()
                .width(100.0)
                .height(100.0)
                .scroll(Scroll::vertical())
                .layout(Flex::column())
                .children(crate::widgets::keyed(
                    move || rows.get(),
                    |n| *n,
                    move |n| {
                        let heard = heard.clone();
                        container()
                            .width(100.0)
                            .height(50.0)
                            .on_hover(move |hovered| heard.borrow_mut().push((n, hovered)))
                    },
                ))
        });
        app.configure(id, 100, 100, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 25.0);
        app.event_at(
            id,
            Event::scroll(50.0, 25.0, 0.0, 50.0, ScrollSource::Wheel),
            Instant::now(),
        );
        app.step();
        assert_eq!(
            heard.take(),
            [(0, true), (0, false), (1, true)],
            "scrolled to the end"
        );
        rows.set(vec![0, 1]);
        app.step();
        assert_eq!(heard.take(), [(1, false), (0, true)]);
    }

    /// Rows that slide to a new order are drawn where they were while the
    /// slide runs, and the hover is worked out where they are drawn: the
    /// slide only draws them elsewhere, which marks nothing (#842), so the
    /// hover follows the rows when the pointer next moves.
    #[test]
    fn moves_with_a_slide_when_the_pointer_moves() {
        use crate::animation::{TimingFunction, Transition};
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let order = create_signal(vec![0usize, 1]);
        let rows_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(100), move || {
            let heard = rows_heard.clone();
            container()
                .layout(Flex::column())
                .children(crate::widgets::keyed(
                    move || order.get(),
                    |n| *n,
                    move |n| {
                        let heard = heard.clone();
                        container()
                            .width(100.0)
                            .height(50.0)
                            .animate_position(Transition::new(200.0, TimingFunction::Linear))
                            .on_hover(move |hovered| heard.borrow_mut().push((n, hovered)))
                    },
                ))
        });
        app.configure(id, 100, 100, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 25.0);
        assert_eq!(heard.take(), [(0, true)], "the pointer rests on row 0");
        order.set(vec![1, 0]);
        let mut at = Instant::now();
        for _ in 0..20 {
            at += std::time::Duration::from_millis(16);
            app.step_at(at);
        }
        assert!(heard.borrow().is_empty(), "landed, and nothing heard");
        app.event_at(id, Event::mouse_move(50.0, 26.0), at);
        app.step_at(at);
        assert_eq!(
            heard.take(),
            [(0, false), (1, true)],
            "until the pointer moves"
        );
    }

    /// The release that ends a chord works out what the held button put off,
    /// with no frame of its own. The compositor's callback is held, so the
    /// step takes the input and draws nothing: whatever is heard, the release
    /// worked out. A wake request from another test in the binary, which is
    /// process-wide, could otherwise draw a frame here.
    #[test]
    fn is_worked_out_at_a_release_that_draws_nothing() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let tall = create_signal(50.0f32);
        let id = column(&mut app, &heard, tall, || {});
        app.event_at(
            id,
            Event::mouse_down(50.0, 75.0, crate::widgets::MouseButton::Right),
            Instant::now(),
        );
        app.step();
        tall.set(100.0);
        app.step();
        assert!(heard.borrow().is_empty(), "nothing with the button down");
        let drawn = app.frames_presented(id);
        app.hold_frame_callbacks(id);
        app.event_at(
            id,
            Event::mouse_up(50.0, 75.0, crate::widgets::MouseButton::Right),
            Instant::now(),
        );
        app.step();
        assert_eq!(app.frames_presented(id), drawn, "the release drew nothing");
        assert_eq!(heard.take(), [(1, false), (0, true)], "and worked it out");
    }

    /// Unless the click the release made asked for the surface to close: the
    /// dismissed surface hears nothing more (#675).
    #[test]
    fn is_not_worked_out_at_a_release_whose_click_closes() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let tall = create_signal(50.0f32);
        let me: Rc<Cell<Option<SurfaceId>>> = Rc::default();
        let closing = me.clone();
        let rows_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(200), move || {
            let say = |n: usize| {
                let heard = rows_heard.clone();
                move |hovered| heard.borrow_mut().push((n, hovered))
            };
            let closing = closing.clone();
            container()
                .layout(Flex::column())
                .on_click(move || {
                    if let Some(id) = closing.get() {
                        crate::surface::surface_handle(id).close();
                    }
                })
                .child(container().width(100.0).height(tall).on_hover(say(0)))
                .child(container().width(100.0).height(50.0).on_hover(say(1)))
        });
        me.set(Some(id));
        app.configure(id, 100, 200, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 75.0);
        assert_eq!(heard.take(), [(1, true)], "the pointer rests on row 1");
        app.event_at(
            id,
            Event::mouse_down(50.0, 75.0, crate::widgets::MouseButton::Left),
            Instant::now(),
        );
        app.step();
        tall.set(100.0);
        app.step();
        app.event_at(
            id,
            Event::mouse_up(50.0, 75.0, crate::widgets::MouseButton::Left),
            Instant::now(),
        );
        app.step();
        assert!(heard.take().is_empty(), "the closing surface heard nothing");
    }

    /// A content-sized surface resized in the frame its content changed may
    /// have moved under the pointer, as one anchored at its bottom does: the
    /// point it had is not trusted, as after a configure.
    #[test]
    fn waits_after_its_own_content_resizes_the_surface() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let tall = create_signal(50.0f32);
        let rows_heard = heard.clone();
        let id = app.surface(
            SurfaceConfig::new()
                .width(100)
                .height(crate::surface::content()),
            move || {
                let say = |n: usize| {
                    let heard = rows_heard.clone();
                    move |hovered| heard.borrow_mut().push((n, hovered))
                };
                container()
                    .layout(Flex::column())
                    .child(container().width(100.0).height(tall).on_hover(say(0)))
                    .child(container().width(100.0).height(50.0).on_hover(say(1)))
            },
        );
        app.configure(id, 100, 100, 1.0);
        app.step();
        app.step();
        rest_at(&mut app, id, 50.0, 75.0);
        assert_eq!(heard.take(), [(1, true)], "the pointer rests on row 1");
        tall.set(100.0);
        app.step();
        app.step();
        assert!(heard.take().is_empty(), "nothing at a point not trusted");
    }

    /// A hover style that lifts the box draws it elsewhere and marks
    /// nothing; but a layout elsewhere on the surface works the hover out
    /// from where the box is drawn, lifted. A pointer resting in the strip the
    /// lift uncovered then loses the hover, and the next such layout gives it
    /// back.
    #[test]
    fn a_lifted_box_is_worked_out_where_it_is_drawn() {
        use crate::widgets::Stateful;
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let below = create_signal(10.0f32);
        let card_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(200).height(100), move || {
            let heard = card_heard.clone();
            container()
                .layout(Flex::column())
                .padding(20.0)
                .child(
                    container()
                        .width(100.0)
                        .height(50.0)
                        .background(crate::widgets::Color::RED)
                        .when_hovered(|s| s.translate(crate::transform::Translate::new(0.0, -4.0)))
                        .on_hover(move |hovered| heard.borrow_mut().push((0, hovered))),
                )
                .child(container().width(100.0).height(below))
        });
        app.configure(id, 200, 100, 1.0);
        app.step();
        // The box spans 20..70 at rest and 16..66 lifted.
        app.event_at(id, Event::mouse_move(50.0, 68.0), Instant::now());
        app.step();
        assert_eq!(heard.take(), [(0, true)], "hovered, and lifted");
        below.set(12.0);
        app.step();
        assert_eq!(heard.take(), [(0, false)], "worked out where it was drawn");
        below.set(10.0);
        app.step();
        assert_eq!(heard.take(), [(0, true)], "and back where it rests");
    }

    /// A key that scrolls, after a click: the release said nothing that
    /// outlives it, so the key is worked out after its frame, cursor and all.
    #[test]
    fn moves_the_cursor_with_a_key_that_scrolls_after_a_click() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let id = rows_with_a_hand(&mut app, &heard);
        rest_at(&mut app, id, 50.0, 25.0);
        app.click(id, 50.0, 25.0);
        app.step();
        assert_eq!(heard.take(), [(0, true)], "row 0 is hovered, and focused");
        assert_eq!(app.cursors_asked().last(), Some(&CursorIcon::Pointer));
        app.event_at(
            id,
            Event::KeyDown {
                key: crate::widgets::Key::Down,
                modifiers: crate::widgets::Modifiers::default(),
                repeat: false,
            },
            Instant::now(),
        );
        app.step();
        assert_eq!(heard.take(), [(0, false), (1, true)]);
        assert_eq!(app.cursors_asked().last(), Some(&CursorIcon::Default));
    }

    /// A release a driver sends with no position, ending a held button's
    /// chord: what the button put off is worked out where the pointer rests,
    /// cursor and all. With the callback held, so that the release is the
    /// only thing that can do it: no frame follows.
    #[test]
    fn moves_the_cursor_at_a_release_with_no_position() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let id = rows_with_a_hand(&mut app, &heard);
        rest_at(&mut app, id, 50.0, 25.0);
        assert_eq!(heard.take(), [(0, true)], "the pointer rests on row 0");
        assert_eq!(app.cursors_asked().last(), Some(&CursorIcon::Pointer));
        let now = Instant::now();
        app.event_at(
            id,
            Event::mouse_down(50.0, 25.0, crate::widgets::MouseButton::Right),
            now,
        );
        app.event_at(
            id,
            Event::scroll(50.0, 25.0, 0.0, 50.0, ScrollSource::Wheel),
            now,
        );
        app.step();
        assert!(heard.borrow().is_empty(), "nothing with the button down");
        app.hold_frame_callbacks(id);
        app.event_at(
            id,
            Event::MouseUp {
                at: None,
                button: crate::widgets::MouseButton::Right,
            },
            Instant::now(),
        );
        app.step();
        assert_eq!(heard.take(), [(0, false), (1, true)]);
        assert_eq!(app.cursors_asked().last(), Some(&CursorIcon::Default));
    }

    /// A row brought back while its exit plays takes events again, and is
    /// what is under the pointer where it covers.
    #[test]
    fn moves_to_a_row_brought_back_mid_exit() {
        use crate::animation::{Animate, TimingFunction, Transition};
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let items = create_signal(vec![0usize]);
        let (base_heard, over_heard) = (heard.clone(), heard.clone());
        let id = app.surface(SurfaceConfig::new().width(100).height(100), move || {
            let base_heard = base_heard.clone();
            let over_heard = over_heard.clone();
            container()
                .width(100.0)
                .height(50.0)
                .layout(crate::layout::ZStack::new())
                .child(
                    container()
                        .width(100.0)
                        .height(50.0)
                        .on_hover(move |hovered| base_heard.borrow_mut().push((0, hovered))),
                )
                .children(crate::widgets::keyed(
                    move || items.get(),
                    |k| *k,
                    move |_| {
                        let heard = over_heard.clone();
                        container()
                            .width(100.0)
                            .height(50.0)
                            .background(crate::widgets::Color::RED)
                            .opacity(
                                1.0.transition(Transition::new(1000.0, TimingFunction::Linear))
                                    .exiting_to(0.0),
                            )
                            .on_hover(move |hovered| heard.borrow_mut().push((1, hovered)))
                    },
                ))
        });
        app.configure(id, 100, 100, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 25.0);
        assert_eq!(
            heard.take(),
            [(1, true)],
            "the pointer rests on the overlay"
        );
        let mut at = Instant::now();
        items.set(vec![]);
        for _ in 0..2 {
            at += std::time::Duration::from_millis(16);
            app.step_at(at);
        }
        assert_eq!(heard.take(), [(1, false), (0, true)], "its exit began");
        items.set(vec![0]);
        for _ in 0..3 {
            at += std::time::Duration::from_millis(16);
            app.step_at(at);
        }
        assert_eq!(
            heard.take(),
            [(0, false), (1, true)],
            "and it is back on top"
        );
    }

    /// A list scrolled to its end whose bottom padding shrinks is clamped
    /// back in layout, moving its rows under the pointer though no row
    /// changed size or went.
    #[test]
    fn moves_with_a_scroll_clamped_by_padding_that_shrank() {
        clamped_by_padding_that_shrank(Scroll::vertical());
    }

    /// The same with no scrollbar: the clamp says so itself, with no handle
    /// laid out anew to say it for it.
    #[test]
    fn moves_with_a_scroll_clamped_by_padding_that_shrank_with_no_scrollbar() {
        clamped_by_padding_that_shrank(
            Scroll::vertical().visibility(crate::widgets::ScrollbarVisibility::Hidden),
        );
    }

    fn clamped_by_padding_that_shrank(scroll: Scroll) {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let heard: Heard = Rc::default();
        let bottom = create_signal(50.0f32);
        let rows_heard = heard.clone();
        let id = app.surface(SurfaceConfig::new().width(100).height(100), move || {
            let heard = rows_heard.clone();
            let rows = (0..3).map(move |n| {
                let heard = heard.clone();
                container()
                    .width(100.0)
                    .height(50.0)
                    .on_hover(move |hovered| heard.borrow_mut().push((n, hovered)))
                    .into_any()
            });
            container()
                .width(100.0)
                .height(100.0)
                .padding(move || crate::widgets::Padding::default().with_bottom(bottom.get()))
                .scroll(scroll)
                .child(container().layout(Flex::column()).children(rows))
        });
        app.configure(id, 100, 100, 1.0);
        app.step();
        rest_at(&mut app, id, 50.0, 25.0);
        app.event_at(
            id,
            Event::scroll(50.0, 25.0, 0.0, 100.0, ScrollSource::Wheel),
            Instant::now(),
        );
        app.step();
        assert_eq!(
            heard.take(),
            [(0, true), (0, false), (2, true)],
            "at the end"
        );
        bottom.set(0.0);
        app.step();
        assert_eq!(heard.take(), [(2, false), (1, true)]);
    }
}

#[cfg(test)]
mod the_device_it_holds {
    use super::*;
    use crate::GpuMemory;
    use crate::renderer::GpuSlot;

    /// A test of an application that chose its GPU memory draws on a device
    /// made as that application's own loop would make it.
    #[test]
    fn is_made_as_the_application_chose() {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        app.gpu_memory(GpuMemory::Fast);
        assert!(matches!(
            app.gpu,
            GpuSlot::Lazy {
                memory: GpuMemory::Fast,
                ..
            }
        ));
    }
}

#[cfg(test)]
mod what_a_frame_asks_of_its_refs {
    use super::*;
    use crate::layout::Flex;
    use crate::reactive::{RwSignal, create_signal};
    use crate::transform::Translate;
    use crate::widget_ref::{WidgetRef, create_untracked_widget_ref, create_widget_ref};
    use crate::widgets::{Color, Container, Scroll, ScrollSource, container};

    /// `inner` at the bottom of `depth` plain containers, in a 200x200
    /// scroller over 400 of content.
    fn scrolled(depth: usize, inner: Container) -> Container {
        let deep = (0..depth).fold(inner, |widget, _| container().child(widget));
        container()
            .width(200.0)
            .height(200.0)
            .scroll(Scroll::vertical())
            .child(
                container()
                    .layout(Flex::column())
                    .child(container().height(100.0))
                    .child(deep)
                    .child(container().height(300.0)),
            )
    }

    fn surface(view: impl Fn() -> Container + 'static) -> Option<(Headless, SurfaceId)> {
        let mut app = Headless::new_or_skip()?;
        let id = app.surface(SurfaceConfig::new().width(200).height(200), view);
        app.configure(id, 200, 200, 1.0);
        app.step();
        Some((app, id))
    }

    fn scroll_by(app: &mut Headless, id: SurfaceId, dy: f32) {
        let now = Instant::now();
        app.event_at(id, Event::mouse_enter(100.0, 100.0), now);
        app.event_at(
            id,
            Event::scroll(100.0, 100.0, 0.0, dy, ScrollSource::Wheel),
            now,
        );
        app.step();
    }

    fn asked(app: &Headless) -> usize {
        app.tree.take_placements_asked()
    }

    /// A hover fade repaints a row and moves nothing: nobody is asked where
    /// they are. A scroll moves every row, and the ref follows it.
    #[test]
    fn a_frame_that_moves_nothing_asks_no_ref_where_it_is() {
        let card = create_widget_ref();
        let tint: RwSignal<Color> = create_signal(Color::WHITE);
        let Some((mut app, id)) = surface(move || {
            scrolled(
                3,
                container().height(40.0).background(tint).widget_ref(card),
            )
        }) else {
            return;
        };
        asked(&app);

        tint.set(Color::BLACK);
        app.step();
        assert_eq!(asked(&app), 0, "a colour moves nothing");
        assert_eq!(card.rect().get_untracked().y, 100.0);

        scroll_by(&mut app, id, 30.0);
        assert!(asked(&app) > 0, "a scroll moves it");
        assert_eq!(card.rect().get_untracked().y, 70.0);
    }

    /// A transform that goes back to none moves the widget as surely as one
    /// that leaves it, and a widget that stays transformed while its colour
    /// changes moves nowhere.
    #[test]
    fn a_ref_follows_a_transform_there_and_back() {
        let card = create_widget_ref();
        let shift = create_signal(Translate::new(10.0, 0.0));
        let tint: RwSignal<Color> = create_signal(Color::WHITE);
        let Some((mut app, _)) = surface(move || {
            scrolled(
                0,
                container()
                    .height(40.0)
                    .translate(shift)
                    .background(tint)
                    .widget_ref(card),
            )
        }) else {
            return;
        };
        assert_eq!(card.rect().get_untracked().x, 10.0);
        asked(&app);

        tint.set(Color::BLACK);
        app.step();
        assert_eq!(asked(&app), 0, "still where it was");

        shift.set(Translate::new(0.0, 0.0));
        app.step();
        assert_eq!(card.rect().get_untracked().x, 0.0, "and back");
    }

    /// A spinner beside a ref moves nothing the ref is in: no frame of it
    /// asks the ref where it is.
    #[test]
    fn a_transform_beside_a_ref_asks_nothing() {
        let card = create_widget_ref();
        let spin = create_signal(Translate::new(0.0, 0.0));
        let Some((mut app, _)) = surface(move || {
            scrolled(
                0,
                container()
                    .layout(Flex::column())
                    .child(container().height(40.0).widget_ref(card))
                    .child(container().height(20.0).translate(spin)),
            )
        }) else {
            return;
        };
        asked(&app);
        spin.set(Translate::new(5.0, 0.0));
        app.step();
        assert_eq!(asked(&app), 0);
    }

    /// Two refs side by side share every ancestor but their own: a frame asks
    /// each of those once, not once for each ref below it.
    #[test]
    fn refs_that_share_their_ancestors_ask_each_once() {
        let asked_for = |refs: usize| {
            let handles: Vec<WidgetRef> = (0..refs).map(|_| create_widget_ref()).collect();
            let (mut app, id) = surface(move || {
                let column = handles
                    .iter()
                    .fold(container().layout(Flex::column()), |column, &handle| {
                        column.child(container().height(20.0).widget_ref(handle))
                    });
                scrolled(10, column)
            })?;
            asked(&app);
            scroll_by(&mut app, id, 30.0);
            Some(asked(&app))
        };
        let (Some(one), Some(two)) = (asked_for(1), asked_for(2)) else {
            return;
        };
        assert_eq!(two, one + 1, "the second ref adds only itself");
    }

    /// A popup anchored to a widget drawn with a transform reads where it is
    /// as the refs do: as a snapshot, not as a read the debug build reports.
    #[cfg(debug_assertions)]
    #[test]
    fn a_popup_anchored_to_a_moved_widget_reads_it_as_a_snapshot() {
        let button = create_untracked_widget_ref();
        let shift = create_signal(Translate::new(10.0, 0.0));
        let Some((app, _)) = surface(move || {
            scrolled(
                0,
                container().height(40.0).translate(shift).widget_ref(button),
            )
        }) else {
            return;
        };
        let widget = button.widget().expect("laid out");
        let parent = app.tree.surface_root_of(widget).expect("on a surface");
        let mut config = crate::surface::PopupConfig::new().anchor_widget(button);

        let before = crate::reactive::diagnostics::report_count();
        config.resolve_anchor(&app.tree, parent, 1.0);
        assert_eq!(crate::reactive::diagnostics::report_count(), before);
        assert_eq!(config.anchor_rect.x, 10.0, "where it is drawn");
    }

    /// A ref kept only to name its widget is never asked where it is, and
    /// still names it.
    #[test]
    fn an_untracked_ref_is_asked_nothing_and_still_names_its_widget() {
        let label = create_untracked_widget_ref();
        let Some((mut app, id)) =
            surface(move || scrolled(3, container().height(40.0).widget_ref(label)))
        else {
            return;
        };
        asked(&app);
        scroll_by(&mut app, id, 30.0);
        assert_eq!(asked(&app), 0);
        assert!(label.widget().is_some(), "it names the widget it is on");
    }
}
