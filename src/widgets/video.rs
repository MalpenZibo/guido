//! The [`video`] widget: a file that plays where an image would stand.

use std::path::PathBuf;
use std::time::Duration;

use super::image::{ContentFit, fitted_size};
use super::widget::{Rect, Widget};
use crate::finite::FiniteOr;
use crate::layout::{Constraints, Size};
use crate::reactive::owner::under_scope;
use crate::reactive::{
    IntoSignal, Memo, OwnerId, Prop, RwSignal, Signal, create_effect, create_memo, create_signal,
    create_stored, current_owner,
};
use crate::renderer::PaintContext;
use crate::tree::{LayoutCtx, Tree, WidgetId};
use crate::video::VideoState;
use crate::video::frame::{VideoFrame, VideoStream};
use crate::video::player::{Command, Controls, Event, Idle, controls};

/// A video, drawn as an [`image`](super::image()) is. See [`video`].
///
/// It is told what to do by its properties, which all take a signal, and by
/// the [`VideoHandle`] it gives out, which also says how far it has got.
pub struct Video {
    /// What starts it, until something has.
    idle: Option<Unstarted>,
    playing: Prop<bool>,
    looped: Prop<bool>,
    muted: Prop<bool>,
    volume: Prop<f32>,
    content_fit: Prop<ContentFit>,
    /// Read under layout tracking, and used again by paint on the same frame.
    cached_content_fit: ContentFit,
    /// The frame being shown. Read by paint alone: a new one repaints this
    /// widget and lays nothing out.
    frame: Signal<Option<VideoFrame>>,
    /// Its size, which layout follows and which a new frame rarely changes.
    /// Nothing, before there is one.
    size: Memo<(f32, f32)>,
    state: RwSignal<VideoState>,
    duration: RwSignal<Option<Duration>>,
    stream: VideoStream,
    controls: Controls,
    /// The scope it was built in, which its effects belong to.
    scope: Option<OwnerId>,
}

/// A player, the file it is to open and where its frames go, waiting for the
/// widget to be in a tree.
struct Unstarted {
    path: Signal<PathBuf>,
    player: Idle,
    frame: RwSignal<Option<VideoFrame>>,
}

/// A video, played from a file where an [`image`](super::image()) would stand:
/// silent, playing from the start, and stopping on its last frame, until it is
/// told otherwise.
///
/// It needs the `video` feature, and GStreamer with the plugins that read the
/// file: a file it cannot play shows nothing and says why in
/// [`VideoHandle::state`].
///
/// ```no_run
/// # use guido::prelude::*;
/// // A clip behind a panel, for as long as the panel is there.
/// container().width(fill()).height(fill()).child(
///     video("./intro.mp4").looped(true).content_fit(ContentFit::Cover),
/// );
/// ```
///
/// The size comes from the container, as an image's does. With none it is the
/// video's own, which is nothing until its first frame.
///
/// [`handle`](Video::handle) says how far it has got, and moves it:
///
/// ```no_run
/// # use guido::prelude::*;
/// # use std::time::Duration;
/// let playing = create_signal(true);
/// let clip = video("./intro.mp4").playing(playing).muted(false).volume(0.8);
/// let handle = clip.handle();
/// let state = handle.state();
///
/// container()
///     .layout(Flex::column())
///     .child(clip)
///     .child(text(move || match state.get() {
///         VideoState::Failed(why) => why.to_string(),
///         _ => format!("{}s", handle.position().get().as_secs()),
///     }))
///     .child(
///         container()
///             .on_click(move || handle.seek(Duration::ZERO))
///             .child(text("Start over")),
///     );
/// ```
pub fn video<M>(path: impl IntoSignal<PathBuf, M>) -> Video {
    Video::new(path)
}

/// What a [`Video`] is doing, and a way to move it. `Copy`, so it can be
/// taken before the widget is handed to its parent and used in as many
/// closures as need it.
#[derive(Clone, Copy)]
pub struct VideoHandle {
    state: RwSignal<VideoState>,
    position: Memo<Duration>,
    duration: RwSignal<Option<Duration>>,
    controls: Signal<Controls>,
}

impl VideoHandle {
    /// Whether it is loading, playing, paused, at its end, or broken.
    pub fn state(&self) -> Signal<VideoState> {
        self.state.read_only()
    }

    /// How far into the video the frame being shown is.
    pub fn position(&self) -> Signal<Duration> {
        self.position.into_signal()
    }

    /// How long the video is, once it is open and if the file says.
    pub fn duration(&self) -> Signal<Option<Duration>> {
        self.duration.read_only()
    }

    /// Show the frame at `to`, and go on from there if it is playing. One that
    /// had ended plays again.
    ///
    /// Cheap to call often: while one seek is under way only the last place
    /// asked for is remembered, so a slider can call this as it is dragged.
    /// Called before the video is shown, it is where it starts.
    pub fn seek(&self, to: Duration) {
        if self.controls.is_live() {
            self.controls.with_untracked(|c| c.send(Command::Seek(to)));
        }
    }
}

impl Video {
    /// See [`video`].
    pub fn new<M>(path: impl IntoSignal<PathBuf, M>) -> Self {
        let (controls, player) = controls();
        let frame = create_signal(None);
        let idle = Unstarted {
            path: path.into_signal(),
            player,
            frame,
        };
        Self::of(frame.read_only(), Some(idle), controls)
    }

    /// One that shows the frames a test writes, and has no player.
    #[cfg(feature = "testing")]
    pub(crate) fn of_frames(frames: Signal<Option<VideoFrame>>) -> Self {
        Self::of(frames, None, controls().0)
    }

    fn of(frame: Signal<Option<VideoFrame>>, idle: Option<Unstarted>, controls: Controls) -> Self {
        Self {
            idle,
            playing: Prop::Unset,
            looped: Prop::Unset,
            muted: Prop::Unset,
            volume: Prop::Unset,
            content_fit: Prop::Unset,
            cached_content_fit: ContentFit::default(),
            frame,
            size: create_memo(move || {
                frame.with(|f| f.as_ref().map_or((0.0, 0.0), VideoFrame::natural_size))
            }),
            state: create_signal(VideoState::Loading),
            duration: create_signal(None),
            stream: VideoStream::default(),
            controls,
            scope: current_owner(),
        }
    }

    /// Whether it moves. It does unless told otherwise; stopped, it shows the
    /// frame it stopped on, and started again after its end it starts over.
    pub fn playing<M>(mut self, playing: impl IntoSignal<bool, M>) -> Self {
        self.playing = playing.into_prop();
        self
    }

    /// Whether it goes back to its start at its end, rather than stopping on
    /// its last frame.
    pub fn looped<M>(mut self, looped: impl IntoSignal<bool, M>) -> Self {
        self.looped = looped.into_prop();
        self
    }

    /// Whether it is silent, which it is unless told otherwise.
    ///
    /// The audio of a video that starts muted is not decoded at all. The first
    /// time it is unmuted its file is opened again where it had got to, and the
    /// picture holds still for a moment.
    pub fn muted<M>(mut self, muted: impl IntoSignal<bool, M>) -> Self {
        self.muted = muted.into_prop();
        self
    }

    /// How loud it is when it is not muted, from 0 to 1.
    pub fn volume<M>(mut self, volume: impl IntoSignal<f32, M>) -> Self {
        self.volume = volume.into_prop();
        self
    }

    /// How the frames are fitted to the box, as
    /// [`Image::content_fit`](super::Image::content_fit).
    pub fn content_fit<M>(mut self, fit: impl IntoSignal<ContentFit, M>) -> Self {
        self.content_fit = fit.into_prop();
        self
    }

    /// What says how far it has got, and moves it.
    pub fn handle(&self) -> VideoHandle {
        let frame = self.frame;
        VideoHandle {
            state: self.state,
            position: create_memo(move || {
                frame.with(|f| f.as_ref().map_or(Duration::ZERO, VideoFrame::at))
            }),
            duration: self.duration,
            controls: create_stored(self.controls.clone()),
        }
    }

    /// Send the player what `read` says, now and whenever that changes.
    fn follow(&self, read: impl Fn() -> Command + 'static) {
        let controls = self.controls.clone();
        create_effect(move || controls.send(read()));
    }

    /// Tell the player what the properties say, now and as they change.
    ///
    /// Effects and not layout reads: a video told to stop as it is hidden has
    /// to hear it, and nothing lays out what is hidden.
    fn direct(&self, path: Signal<PathBuf>, id: WidgetId) {
        let (playing, looped, muted, volume) = (self.playing, self.looped, self.muted, self.volume);
        self.follow(move || Command::Play(playing.get_or(true)));
        self.follow(move || Command::Loop(looped.get_or(false)));
        self.follow(move || Command::Mute(muted.get_or(true)));
        self.follow(move || {
            Command::Volume(volume.get_finite_or(1.0, id, "volume").clamp(0.0, 1.0))
        });
        // Last, so it is opened knowing the rest.
        self.follow(move || Command::Open(path.get()));
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        self.controls.send(Command::Quit);
    }
}

impl Widget for Video {
    /// The moment it joins a tree, which is when it starts: one built and
    /// thrown away opens no file.
    fn register_children(&mut self, _tree: &mut Tree, id: WidgetId) {
        let Some(Unstarted {
            path,
            player,
            frame,
        }) = self.idle.take()
        else {
            return;
        };
        let (frame, state, duration) =
            (frame.writer(), self.state.writer(), self.duration.writer());
        player.start(move |event| match event {
            Event::Frame(next) => frame.set(next),
            Event::State(next) => state.set(next),
            Event::Duration(next) => duration.set(next),
        });
        // A surface registers its tree outside its scope, so the effects would
        // not go with the widget without naming the one it was built in.
        under_scope(self.scope, || self.direct(path, id));
    }

    fn layout(&mut self, ctx: &mut LayoutCtx, constraints: Constraints) -> Size {
        let id = ctx.id();
        ctx.tree().set_relayout_boundary(id, false);
        self.cached_content_fit = self.content_fit.get_or(ContentFit::default());
        fitted_size(self.cached_content_fit, self.size.get(), &constraints)
    }

    fn paint(&self, ctx: &mut PaintContext) {
        let size = ctx.tree().cached_size(ctx.id()).unwrap_or_default();
        if let Some(frame) = self.frame.get() {
            ctx.push_video(
                self.stream.clone(),
                frame,
                Rect::new(0.0, 0.0, size.width, size.height),
                self.cached_content_fit,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A video whose player is the test.
    fn directed(mut video: Video) -> (Video, Idle) {
        let Unstarted { path, player, .. } = video.idle.take().expect("not started");
        assert_eq!(
            player.asked(),
            [],
            "asked something before it was in a tree"
        );
        let id = Tree::new().register(Box::new(crate::widgets::container()));
        video.direct(path, id);
        (video, player)
    }

    #[test]
    fn a_bare_one_plays_once_and_in_silence() {
        let (_video, player) = directed(video("a.mp4"));
        assert_eq!(
            player.asked(),
            [
                Command::Play(true),
                Command::Loop(false),
                Command::Mute(true),
                Command::Volume(1.0),
                Command::Open("a.mp4".into()),
            ]
        );
    }

    #[test]
    fn each_property_is_heard_as_it_changes_and_alone() {
        let path = create_signal(PathBuf::from("a.mp4"));
        let (playing, looped, muted) = (
            create_signal(true),
            create_signal(false),
            create_signal(true),
        );
        let volume = create_signal(0.5);
        let (video, player) = directed(
            video(path)
                .playing(playing)
                .looped(looped)
                .muted(muted)
                .volume(volume),
        );
        player.asked();

        playing.set(false);
        assert_eq!(player.asked(), [Command::Play(false)]);
        looped.set(true);
        assert_eq!(player.asked(), [Command::Loop(true)]);
        muted.set(false);
        assert_eq!(player.asked(), [Command::Mute(false)]);
        for (asked, heard) in [(0.25, 0.25), (7.0, 1.0), (-1.0, 0.0), (f32::NAN, 1.0)] {
            volume.set(asked);
            assert_eq!(player.asked(), [Command::Volume(heard)]);
        }
        path.set("b.mp4".into());
        assert_eq!(player.asked(), [Command::Open("b.mp4".into())]);

        let handle = video.handle();
        handle.seek(Duration::from_secs(3));
        assert_eq!(player.asked(), [Command::Seek(Duration::from_secs(3))]);

        drop(video);
        assert_eq!(player.asked(), [Command::Quit]);
    }

    /// With nothing to size it and no frame yet, it takes no room; given a
    /// box to fill, it takes it from the start.
    #[test]
    fn before_its_first_frame_it_has_only_the_room_it_is_given() {
        let sized = |fit, constraints| fitted_size(fit, (0.0, 0.0), &constraints);
        let loose = Constraints::new(0.0, 0.0, 200.0, 100.0);
        let tight = Constraints::new(200.0, 100.0, 200.0, 100.0);
        assert_eq!(sized(ContentFit::Contain, loose), Size::new(0.0, 0.0));
        assert_eq!(sized(ContentFit::None, loose), Size::new(0.0, 0.0));
        assert_eq!(sized(ContentFit::Contain, tight), Size::new(200.0, 100.0));
        assert_eq!(sized(ContentFit::Cover, loose), Size::new(200.0, 100.0));
    }
}
