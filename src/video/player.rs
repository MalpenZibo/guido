//! The pipeline, and the thread that minds it.
//!
//! One thread a video, waiting on one channel for both what the widget asks
//! and what GStreamer says. Everything that can block — loading the plugins,
//! opening a file, a flushing seek, taking a pipeline down — blocks it and not
//! the frame. Frames do not go through it: GStreamer's own thread hands each
//! one over when its clock says it is due.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;

use super::VideoState;
use super::frame::{VideoFrame, VideoOrientation};

/// What a video can be told.
#[derive(Debug, PartialEq)]
pub(crate) enum Command {
    Open(PathBuf),
    Play(bool),
    Loop(bool),
    Mute(bool),
    /// From 0 to 1, as amplitude.
    Volume(f32),
    Seek(Duration),
    /// The widget is gone.
    Quit,
}

/// What a video says back, from whichever thread it happened on.
#[derive(Debug)]
pub(crate) enum Event {
    /// The frame to show from now on, or none: another file was opened.
    Frame(Option<VideoFrame>),
    State(VideoState),
    Duration(Option<Duration>),
}

enum Input {
    Command(Command),
    /// From the pipeline of that generation.
    Bus(u64, gst::Message),
}

/// The sending half. Commands sent before the player starts wait for it, and
/// ones sent after it quit go nowhere.
#[derive(Clone)]
pub(crate) struct Controls(Sender<Input>);

impl Controls {
    pub(crate) fn send(&self, command: Command) {
        let _ = self.0.send(Input::Command(command));
    }
}

/// A player that has not started.
pub(crate) struct Idle {
    inbox: Receiver<Input>,
    outbox: Sender<Input>,
}

pub(crate) fn controls() -> (Controls, Idle) {
    let (outbox, inbox) = channel();
    (Controls(outbox.clone()), Idle { inbox, outbox })
}

#[cfg(test)]
impl Idle {
    /// What has been asked since the last time, as nothing has started to
    /// answer it.
    pub(crate) fn asked(&self) -> Vec<Command> {
        self.inbox
            .try_iter()
            .filter_map(|input| match input {
                Input::Command(command) => Some(command),
                Input::Bus(..) => None,
            })
            .collect()
    }
}

type Emit = Arc<dyn Fn(Event) + Send + Sync>;

impl Idle {
    /// Run until [`Command::Quit`], telling `emit` what happens.
    pub(crate) fn start(self, emit: impl Fn(Event) + Send + Sync + 'static) {
        let emit: Emit = Arc::new(emit);
        let failed = emit.clone();
        let spawned = std::thread::Builder::new()
            .name("guido-video".into())
            .spawn(move || Player::new(self.outbox, emit).run(self.inbox));
        if let Err(error) = spawned {
            failed(Event::State(VideoState::Failed(error.to_string().into())));
        }
    }
}

struct Pipeline {
    playbin: gst::Element,
    /// Where its pictures arrive, which no decoder reaches if it has none.
    picture: gst_app::AppSink,
    /// The last thing it warned of, which is why it goes on without a picture
    /// if it does.
    warned: Option<String>,
    /// Whether it was built to decode the audio.
    audio: bool,
    /// Set while the frames it has are not the ones asked for, so a pipeline
    /// rebuilt partway through does not flash the first frame.
    hold: Arc<AtomicBool>,
    /// Whether it was last sent somewhere as a *segment*, whose end is said
    /// before it has been shown and without closing the stream. That is what
    /// lets a loop go round with no gap — see [`Player::go_round`].
    segment: bool,
    /// The last seek sent, which what it brings about is numbered with.
    sent: Option<gst::Seqnum>,
    /// Opening or seeking: it says when it has arrived.
    busy: bool,
    /// Whether it has opened, or failed to. Until then it is not closed: its
    /// threads are still putting it together, and take the locks that closing
    /// holds while it waits for them to end.
    opened: bool,
    ended: bool,
}

/// Keeps `element`, when it is what picks the decoders, from picking one for
/// sound. Without the `audio` flag a `playbin` decodes the track all the same,
/// to throw it away. The track is handed on as it is: passed over, it would be
/// reported as one there is no decoder for.
fn leave_audio_encoded(element: &gst::Element) {
    if element
        .factory()
        .is_none_or(|made| made.name() != "uridecodebin")
    {
        return;
    }
    let Some(answers) = gst::glib::Type::from_name("GstAutoplugSelectResult")
        .and_then(gst::glib::EnumClass::with_type)
    else {
        return;
    };
    let sound = gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_AUDIO;
    element.connect("autoplug-select", false, move |values| {
        let factory = values.get(3)?.get::<gst::ElementFactory>().ok()?;
        let is_sound = factory.has_type(sound);
        answers.to_value_by_nick(if is_sound { "expose" } else { "try" })
    });
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        if let Some(bus) = self.playbin.bus() {
            bus.unset_sync_handler();
        }
        let _ = self.playbin.set_state(gst::State::Null);
    }
}

impl Pipeline {
    fn has_picture(&self) -> bool {
        self.picture
            .static_pad("sink")
            .is_some_and(|pad| pad.has_current_caps())
    }

    fn position(&self) -> Option<Duration> {
        self.playbin
            .query_position::<gst::ClockTime>()
            .map(Duration::from)
    }

    /// Play from `to` to the end, if it can. The end is named because a
    /// segment has to have one, and a seek that leaves it alone keeps the last.
    fn send_to(&mut self, to: gst::ClockTime, flags: gst::SeekFlags) -> bool {
        let seek = gst::event::Seek::new(
            1.0,
            flags,
            gst::SeekType::Set,
            to,
            gst::SeekType::Set,
            gst::ClockTime::NONE,
        );
        // Before it is sent: what it brings about can be said before it
        // returns.
        self.sent = Some(seek.seqnum());
        self.playbin.send_event(seek)
    }
}

/// How long a pipeline is given to open before it is closed regardless.
const PATIENCE: Duration = Duration::from_secs(5);

struct Player {
    outbox: Sender<Input>,
    emit: Emit,
    path: PathBuf,
    /// Asked to open `path`, and not yet done it.
    opening: bool,
    quitting: bool,
    playing: bool,
    looped: bool,
    muted: bool,
    volume: f32,

    pipeline: Option<Pipeline>,
    generation: u64,
    /// Where to go next, as soon as the pipeline is not on its way somewhere.
    /// Only the last one asked for, so dragging a slider does not queue a seek
    /// for every place it passed.
    seek: Option<Duration>,
    /// The last state told, so that one is told once.
    said: Option<VideoState>,
}

impl Player {
    fn new(outbox: Sender<Input>, emit: Emit) -> Self {
        Self {
            outbox,
            emit,
            path: PathBuf::new(),
            opening: false,
            quitting: false,
            playing: true,
            looped: false,
            muted: true,
            volume: 1.0,
            pipeline: None,
            generation: 0,
            seek: None,
            said: None,
        }
    }

    fn run(mut self, inbox: Receiver<Input>) {
        loop {
            let going = if self.has_to_wait() {
                match inbox.recv_timeout(PATIENCE) {
                    Ok(input) => self.take(input, &inbox),
                    Err(_) => {
                        self.pipeline = None;
                        self.act()
                    }
                }
            } else {
                match inbox.recv() {
                    Ok(input) => self.take(input, &inbox),
                    Err(_) => false,
                }
            };
            if !going {
                return;
            }
        }
    }

    /// Take `first` and everything else waiting, then act on where they leave
    /// the video. `false` once it has quit.
    fn take(&mut self, first: Input, inbox: &Receiver<Input>) -> bool {
        for input in std::iter::once(first).chain(inbox.try_iter()) {
            match input {
                Input::Command(command) => self.obey(command),
                Input::Bus(generation, message) => self.hear(generation, &message),
            }
        }
        self.act()
    }

    /// Whether the pipeline is to go, and cannot yet.
    fn has_to_wait(&self) -> bool {
        (self.opening || self.quitting) && self.pipeline.as_ref().is_some_and(|p| !p.opened)
    }

    fn act(&mut self) -> bool {
        if self.has_to_wait() {
            if let Some(pipeline) = &self.pipeline {
                pipeline.hold.store(true, Ordering::Release);
            }
            return true;
        }
        if !self.quitting {
            self.settle();
        }
        !self.quitting
    }

    fn obey(&mut self, command: Command) {
        match command {
            Command::Open(path) => {
                // Where to go was said of the file before, unless there was
                // none: then it is where this one is to start.
                if !self.path.as_os_str().is_empty() {
                    self.seek = None;
                }
                self.path = path;
                self.opening = true;
            }
            Command::Play(playing) => {
                if playing && !self.playing {
                    self.start_over();
                }
                self.playing = playing;
            }
            Command::Loop(looped) => {
                self.looped = looped;
                if looped && self.playing {
                    self.start_over();
                }
            }
            Command::Mute(muted) => {
                self.muted = muted;
                if let Some(pipeline) = &self.pipeline {
                    pipeline.playbin.set_property("mute", muted);
                }
            }
            Command::Volume(volume) => {
                self.volume = volume;
                if let Some(pipeline) = &self.pipeline {
                    pipeline.playbin.set_property("volume", volume as f64);
                }
            }
            Command::Seek(to) => self.seek = Some(to),
            Command::Quit => self.quitting = true,
        }
    }

    /// Asked to move again after the end, it goes back to the start.
    fn start_over(&mut self) {
        if !self.opening && self.pipeline.as_ref().is_some_and(|p| p.ended) {
            self.seek = Some(Duration::ZERO);
        }
    }

    fn hear(&mut self, generation: u64, message: &gst::Message) {
        let Some(pipeline) = self
            .pipeline
            .as_mut()
            .filter(|_| self.generation == generation)
        else {
            return;
        };
        if matches!(
            message.type_(),
            gst::MessageType::AsyncDone | gst::MessageType::Eos | gst::MessageType::Error
        ) {
            pipeline.opened = true;
        }
        // It is on its way out, and what became of it is nobody's business.
        if self.opening || self.quitting {
            return;
        }
        match message.view() {
            // Its sound can be played, and is all there is.
            gst::MessageView::AsyncDone(_) if !pipeline.has_picture() => {
                let why = pipeline.warned.take();
                self.fail(why.unwrap_or_else(|| "there is no picture in it".into()));
            }
            gst::MessageView::AsyncDone(_) => {
                pipeline.busy = false;
                self.say_duration();
            }
            gst::MessageView::DurationChanged(_) => self.say_duration(),
            // By its number and not by whether the seek has arrived: a short
            // file is read to its end before its first frame is up.
            gst::MessageView::SegmentDone(_)
                if pipeline.sent == Some(message.seqnum()) && self.seek.is_none() =>
            {
                self.go_round();
            }
            // One posted before the seek that is under way is not the end of
            // what is being sought.
            gst::MessageView::Eos(_) if !pipeline.busy && self.seek.is_none() => {
                // A looped file comes here only if its format has no segments,
                // and then goes back the long way. Ended either way, until
                // that seek has been made: a file that cannot be sought stops
                // here rather than looping.
                pipeline.ended = true;
                if self.looped {
                    self.seek = Some(Duration::ZERO);
                }
            }
            gst::MessageView::ClockLost(_) => {
                let _ = pipeline.playbin.set_state(gst::State::Paused);
            }
            gst::MessageView::Warning(warning) => {
                pipeline.warned = Some(warning.error().to_string());
            }
            gst::MessageView::Error(error) => {
                if let Some(debug) = error.debug() {
                    log::debug!("video: {debug}");
                }
                self.fail(error.error().to_string());
            }
            _ => {}
        }
    }

    /// Go back to the start from the end of a segment, behind what is still to
    /// be shown: nothing is emptied, so the first frame follows the last as any
    /// frame follows another.
    fn go_round(&mut self) {
        if let Some(pipeline) = &mut self.pipeline
            && !pipeline.send_to(gst::ClockTime::ZERO, gst::SeekFlags::SEGMENT)
        {
            self.seek = Some(Duration::ZERO);
        }
    }

    /// Bring the pipeline to what is asked of it, unless it is on its way
    /// somewhere, and say what it is doing.
    fn settle(&mut self) {
        if std::mem::take(&mut self.opening) {
            self.pipeline = None;
            (self.emit)(Event::Frame(None));
            (self.emit)(Event::Duration(None));
            self.say(VideoState::Loading);
            self.open();
            return;
        }
        let Some(pipeline) = self.pipeline.as_mut().filter(|p| !p.busy) else {
            return;
        };
        // One that has ended is left alone until it is asked to move again.
        if !self.muted && !pipeline.audio && (!pipeline.ended || self.seek.is_some()) {
            self.seek = self.seek.or_else(|| pipeline.position());
            self.open();
            return;
        }
        // Whether the end is a segment's or the stream's is settled by the
        // seek before it, so a change of mind is a seek to where it stands.
        if pipeline.segment != self.looped && !pipeline.ended {
            self.seek = self.seek.or_else(|| pipeline.position());
        }
        if let Some(to) = self.seek.take() {
            let to = gst::ClockTime::try_from(to).unwrap_or(gst::ClockTime::ZERO);
            let whole = gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE;
            let mut flags = whole;
            flags.set(gst::SeekFlags::SEGMENT, self.looped);
            // Whether or not it can be done, so it is not tried for ever.
            pipeline.segment = self.looped;
            pipeline.hold.store(false, Ordering::Release);
            if pipeline.send_to(to, flags) || pipeline.send_to(to, whole) {
                pipeline.ended = false;
                pipeline.busy = true;
                return;
            }
            log::warn!("{} cannot be sought", self.path.display());
        }
        let target = if self.playing {
            gst::State::Playing
        } else {
            gst::State::Paused
        };
        if pipeline.playbin.set_state(target).is_err() {
            // What went wrong is on its way on the bus.
            return;
        }
        let state = match (pipeline.ended, self.playing) {
            (true, _) => VideoState::Ended,
            (false, true) => VideoState::Playing,
            (false, false) => VideoState::Paused,
        };
        self.say(state);
    }

    fn say(&mut self, state: VideoState) {
        if self.said.as_ref() != Some(&state) {
            self.said = Some(state.clone());
            (self.emit)(Event::State(state));
        }
    }

    fn say_duration(&self) {
        if let Some(pipeline) = &self.pipeline
            && let Some(duration) = pipeline.playbin.query_duration::<gst::ClockTime>()
        {
            (self.emit)(Event::Duration(Some(duration.into())));
        }
    }

    fn open(&mut self) {
        // The old one first: two would be two files open and two sounds.
        self.pipeline = None;
        self.generation += 1;
        match self.build() {
            Ok(pipeline) => self.pipeline = Some(pipeline),
            Err(error) => self.fail(error.to_string()),
        }
    }

    fn fail(&mut self, why: String) {
        log::warn!("{} cannot be played: {why}", self.path.display());
        self.pipeline = None;
        self.seek = None;
        self.say(VideoState::Failed(why.into()));
    }

    fn build(&self) -> Result<Pipeline, Box<dyn Error>> {
        gst::init()?;
        let uri = gst::glib::filename_to_uri(std::path::absolute(&self.path)?, None)?;
        let audio = !self.muted;
        let hold = Arc::new(AtomicBool::new(self.seek.is_some()));
        let picture = self.sink(hold.clone());

        // Not `playbin3`: in GStreamer 1.24, which Ubuntu 24.04 has, it can
        // crash or lock up as it is opened and closed.
        let playbin = gst::ElementFactory::make("playbin")
            .property("uri", &uri)
            .property("video-sink", &picture)
            .property("mute", self.muted)
            .property("volume", self.volume as f64)
            // Without `audio` no stream is opened on the sound server to carry
            // the track's silence.
            .property_from_str(
                "flags",
                if audio {
                    "video+deinterlace+audio+soft-volume"
                } else {
                    "video+deinterlace"
                },
            )
            .build()?;

        let pipeline = Pipeline {
            playbin,
            picture,
            warned: None,
            audio,
            hold,
            segment: false,
            sent: None,
            busy: true,
            opened: false,
            ended: false,
        };
        if !audio {
            pipeline.playbin.connect("element-setup", false, |values| {
                leave_audio_encoded(&values.get(1)?.get().ok()?);
                None
            });
        }
        if let Some(bus) = pipeline.playbin.bus() {
            let (outbox, generation) = (self.outbox.clone(), self.generation);
            bus.set_sync_handler(move |_, message| {
                // What `hear` acts on and no more: elements say a great deal,
                // and most of all when they are already late.
                if matches!(
                    message.type_(),
                    gst::MessageType::AsyncDone
                        | gst::MessageType::DurationChanged
                        | gst::MessageType::SegmentDone
                        | gst::MessageType::Eos
                        | gst::MessageType::ClockLost
                        | gst::MessageType::Warning
                        | gst::MessageType::Error
                ) {
                    let _ = outbox.send(Input::Bus(generation, message.clone()));
                }
                gst::BusSyncReply::Drop
            });
        }
        // Paused whatever is asked: it opens on its first frame, and what
        // comes next waits for that. A failure is said on the bus.
        let _ = pipeline.playbin.set_state(gst::State::Paused);
        Ok(pipeline)
    }

    fn sink(&self, hold: Arc<AtomicBool>) -> gst_app::AppSink {
        let hand_over = {
            let emit = self.emit.clone();
            move |sink: &gst_app::AppSink, sample: Result<gst::Sample, gst::glib::BoolError>| {
                let sample = sample.map_err(|_| gst::FlowError::Eos)?;
                if !hold.load(Ordering::Acquire) {
                    let orientation = sink
                        .static_pad("sink")
                        .map(|pad| VideoOrientation::of(&pad))
                        .unwrap_or_default();
                    let frame = VideoFrame::decoded(&sample, orientation)
                        .ok_or(gst::FlowError::NotNegotiated)?;
                    emit(Event::Frame(Some(frame)));
                }
                Ok(gst::FlowSuccess::Ok)
            }
        };
        let preroll = hand_over.clone();
        let sink = gst_app::AppSink::builder()
            .caps(
                &gst_video::VideoCapsBuilder::new()
                    .format(gst_video::VideoFormat::Nv12)
                    .build(),
            )
            .max_buffers(1)
            .drop(true)
            // What a video sink has and an `appsink` does not: a frame too
            // late to be seen is let go, and the decoder is told to catch up.
            .qos(true)
            .max_lateness(20_000_000)
            .callbacks(
                gst_app::AppSinkCallbacks::builder()
                    .new_preroll(move |sink| preroll(sink, sink.pull_preroll()))
                    .new_sample(move |sink| hand_over(sink, sink.pull_sample()))
                    .build(),
            )
            .build();
        // Rows longer than what they hold are welcome, and saying so is what
        // spares the decoder a copy of every frame to pack them.
        if let Some(pad) = sink.static_pad("sink") {
            pad.add_probe(gst::PadProbeType::QUERY_DOWNSTREAM, |_, info| {
                if let Some(query) = info.query_mut()
                    && let gst::QueryViewMut::Allocation(query) = query.view_mut()
                {
                    query.add_allocation_meta::<gst_video::VideoMeta>(None);
                    return gst::PadProbeReturn::Handled;
                }
                gst::PadProbeReturn::Ok
            });
        }
        sink
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Instant;

    const LENGTH: Duration = Duration::from_millis(1000);
    const FRAME: Duration = Duration::from_millis(40);

    /// The file `name`, encoded by the pipeline `to` describes given where it
    /// is to end.
    fn encode(name: &str, to: impl Fn(&str) -> String) -> PathBuf {
        gst::init().expect("GStreamer starts");
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/video-tests");
        std::fs::create_dir_all(&dir).expect("a directory for clips");
        let path = dir.join(name);
        // Another run may be playing the last one.
        let draft = path.with_extension(std::process::id().to_string());
        let pipeline =
            gst::parse::launch(&to(&format!("filesink location=\"{}\"", draft.display())))
                .expect("the base and good plugins are installed");
        pipeline.set_state(gst::State::Playing).expect("it encodes");
        let done = pipeline.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(
                done.as_ref().map(|m| m.view()),
                Some(gst::MessageView::Eos(_))
            ),
            "encoding the clip: {done:?}"
        );
        std::fs::rename(&draft, &path).expect("the clip is put in place");
        path
    }

    /// A one-second clip with a silent sound track.
    fn clip(name: &str) -> PathBuf {
        encode(&format!("{name}.ogv"), |file| {
            format!(
                "oggmux name=mux ! {file} \
                 videotestsrc num-buffers=25 ! video/x-raw,width=64,height=48,framerate=25/1 \
                 ! theoraenc ! queue ! mux. \
                 audiotestsrc wave=silence num-buffers=43 samplesperbuffer=1024 \
                 ! audio/x-raw,rate=44100,channels=2 ! audioconvert ! vorbisenc ! queue ! mux."
            )
        })
    }

    /// A player driven by the test, so that its pipeline can be looked at.
    struct Driven {
        player: Player,
        controls: Controls,
        inbox: Receiver<Input>,
        events: Receiver<Event>,
        frames: Vec<Duration>,
        states: Vec<VideoState>,
        duration: Option<Duration>,
        /// How many times the pipeline has been sent somewhere and had to fill
        /// up again before it could go on.
        journeys: u32,
    }

    impl Driven {
        fn new(commands: impl IntoIterator<Item = Command>) -> Self {
            let (controls, idle) = controls();
            let (out, events) = channel();
            let emit: Emit = Arc::new(move |event| {
                let _ = out.send(event);
            });
            for command in commands {
                controls.send(command);
            }
            Self {
                player: Player::new(idle.outbox, emit),
                controls,
                inbox: idle.inbox,
                events,
                frames: Vec::new(),
                states: Vec::new(),
                duration: None,
                journeys: 0,
            }
        }

        /// Let it play for `time`.
        fn pass(&mut self, time: Duration) {
            let until = Instant::now() + time;
            self.until(|_| Instant::now() >= until);
        }

        /// Let it play until `done`, which is asked between one thing and the
        /// next.
        #[track_caller]
        fn until(&mut self, done: impl Fn(&Self) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done(self) {
                assert!(
                    Instant::now() < deadline,
                    "never happened: {:?}, frames at {:?}",
                    self.states,
                    self.frames
                );
                if let Ok(input) = self.inbox.recv_timeout(Duration::from_millis(5)) {
                    let was_busy = self.is_busy();
                    assert!(self.player.take(input, &self.inbox), "it quit");
                    self.journeys += u32::from(self.is_busy() && !was_busy);
                }
                for event in self.events.try_iter() {
                    match event {
                        Event::Frame(Some(frame)) => {
                            assert_eq!(frame.format().stood(), (64, 48));
                            assert!(frame.planes().is_some());
                            self.frames.push(frame.at());
                        }
                        Event::Frame(None) => self.frames.clear(),
                        Event::State(state) => self.states.push(state),
                        Event::Duration(duration) => self.duration = duration,
                    }
                }
            }
        }

        #[track_caller]
        fn until_it_is(&mut self, state: VideoState) {
            self.until(|driven| driven.states.last() == Some(&state));
        }

        #[track_caller]
        fn until_it_shows(&mut self, to: Duration) {
            self.until(|driven| {
                driven
                    .frames
                    .last()
                    .is_some_and(|at| at.abs_diff(to) <= FRAME)
            });
        }

        fn is_busy(&self) -> bool {
            self.player.pipeline.as_ref().is_some_and(|p| p.busy)
        }

        fn decodes_audio(&self) -> bool {
            let playbin = &self.player.pipeline.as_ref().expect("open").playbin;
            playbin
                .downcast_ref::<gst::Bin>()
                .expect("playbin is a bin")
                .iterate_recurse()
                .into_iter()
                .flatten()
                .filter_map(|element| element.factory())
                .any(|factory| factory.name() == "vorbisdec")
        }
    }

    #[test]
    fn it_plays_to_the_end_and_stops_there() {
        let mut video = Driven::new([Command::Open(clip("end"))]);
        video.until_it_is(VideoState::Ended);
        assert_eq!(
            video.states,
            [VideoState::Loading, VideoState::Playing, VideoState::Ended]
        );
        assert!(video.frames.is_sorted(), "{:?}", video.frames);
        assert!(video.frames.len() > 5, "{:?}", video.frames);
        let duration = video.duration.expect("a file knows how long it is");
        assert!(duration.abs_diff(LENGTH) < FRAME * 2, "{duration:?}");

        // Played again, it starts over.
        video.controls.send(Command::Play(false));
        video.controls.send(Command::Play(true));
        video.frames.clear();
        video.until_it_is(VideoState::Playing);
        video.until(|video| !video.frames.is_empty());
        assert!(video.frames[0] < LENGTH / 2, "{:?}", video.frames);

        // Sent somewhere after it, it plays on from there.
        video.until_it_is(VideoState::Ended);
        video.frames.clear();
        let to = Duration::from_millis(600);
        video.controls.send(Command::Seek(to));
        video.until_it_is(VideoState::Playing);
        video.until(|video| !video.frames.is_empty());
        assert!(video.frames[0].abs_diff(to) <= FRAME, "{:?}", video.frames);
    }

    /// Closing a pipeline that is still being put together can lock up its
    /// threads and the one that closes it, so it is let to finish.
    #[test]
    fn one_told_to_quit_as_it_opens_has_opened_when_it_does() {
        let mut video = Driven::new([Command::Open(clip("quit"))]);
        video.until(|video| video.player.pipeline.is_some());
        video.controls.send(Command::Quit);
        video.controls.send(Command::Open("another.mp4".into()));
        let mut waited = false;
        loop {
            let input = video.inbox.recv_timeout(PATIENCE * 4).expect("it opens");
            let going = video.player.take(input, &video.inbox);
            let pipeline = video.player.pipeline.as_ref().expect("still the first");
            assert_eq!(going, !pipeline.opened);
            if !going {
                break;
            }
            waited = true;
        }
        assert!(waited, "it was open before it was told to quit");
        assert_eq!(video.player.generation, 1);
    }

    /// Closed at any moment of its opening, its thread ends and lets go of
    /// everything: the last thing to drop what it speaks through is the
    /// pipeline.
    #[test]
    fn one_closed_as_it_opens_is_closed() {
        let path = clip("close");
        for wait in 0..40 {
            let (controls, idle) = controls();
            let (out, events) = channel();
            idle.start(move |event| {
                let _ = out.send(event);
            });
            controls.send(Command::Open(path.clone()));
            std::thread::sleep(Duration::from_millis(wait % 20));
            controls.send(Command::Quit);
            let deadline = Instant::now() + PATIENCE * 4;
            while !matches!(
                events.recv_timeout(PATIENCE * 4),
                Err(RecvTimeoutError::Disconnected)
            ) {
                assert!(Instant::now() < deadline, "closed after {wait} ms, it hung");
            }
        }
    }

    /// Where it is to start can be said before it has a file.
    #[test]
    fn one_sent_somewhere_before_it_opens_opens_there() {
        let to = Duration::from_millis(600);
        let mut video = Driven::new([
            Command::Seek(to),
            Command::Play(false),
            Command::Open(clip("resume")),
        ]);
        video.until(|video| !video.frames.is_empty());
        assert!(video.frames[0].abs_diff(to) <= FRAME, "{:?}", video.frames);
        video.until_it_is(VideoState::Paused);
        // Which is not where the next one starts.
        video.controls.send(Command::Open(clip("next")));
        video.until_it_is(VideoState::Loading);
        video.until(|video| !video.frames.is_empty());
        assert_eq!(video.frames[0], Duration::ZERO);
    }

    /// With sound to play it would otherwise play that, over nothing.
    #[test]
    fn one_with_no_picture_to_show_says_so() {
        let sound = encode("sound.ogg", |file| {
            format!("audiotestsrc wave=silence num-buffers=43 ! vorbisenc ! oggmux ! {file}")
        });
        for muted in [true, false] {
            let mut video = Driven::new([Command::Mute(muted), Command::Open(sound.clone())]);
            video.until(|video| video.states.len() > 1);
            let [VideoState::Loading, VideoState::Failed(why)] = &video.states[..] else {
                panic!("muted: {muted}, {:?}", video.states);
            };
            // Not that nothing could decode its sound. Heard, it may be said
            // that this machine has nowhere to play it.
            if muted {
                assert_eq!(**why, *"there is no picture in it");
            }
        }
    }

    #[test]
    fn a_looped_one_goes_back_to_its_start() {
        let mut video = Driven::new([Command::Loop(true), Command::Open(clip("loop"))]);
        video.until(|video| {
            video
                .frames
                .windows(2)
                .filter(|pair| pair[1] < pair[0])
                .count()
                >= 2
        });
        assert_eq!(video.states, [VideoState::Loading, VideoState::Playing]);
        // It set off once, when it was opened. Once more would be a pipeline
        // emptied to go round, and the gap while it fills.
        assert_eq!(video.journeys, 1);
    }

    /// Looping is a change of mind as good as any other, either way.
    #[test]
    fn it_can_be_told_to_loop_and_to_stop_looping_as_it_plays() {
        let mut video = Driven::new([Command::Open(clip("change"))]);
        video.until(|video| video.frames.len() > 3);
        video.controls.send(Command::Loop(true));
        video.until(|video| video.frames.last() >= Some(&Duration::from_millis(800)));
        video.until(|video| video.frames.last() < Some(&Duration::from_millis(400)));
        video.controls.send(Command::Loop(false));
        video.until_it_is(VideoState::Ended);

        // And back, once it has stopped.
        video.frames.clear();
        video.controls.send(Command::Loop(true));
        video.until_it_is(VideoState::Playing);
        video.until(|video| !video.frames.is_empty());
        assert!(video.frames[0] < LENGTH / 2, "{:?}", video.frames);
    }

    /// By hand: the longest wait between two frames, in a file of one's own.
    #[test]
    #[ignore = "a measurement: GUIDO_VIDEO_CLIP=clip.mp4"]
    fn longest_wait_between_frames() {
        let path = std::env::var("GUIDO_VIDEO_CLIP").expect("a clip");
        let (controls, idle) = controls();
        let (out, events) = channel();
        idle.start(move |event| {
            if let Event::Frame(Some(frame)) = event {
                let _ = out.send((Instant::now(), frame.at()));
            }
        });
        controls.send(Command::Loop(true));
        controls.send(Command::Open(path.into()));
        let until = Instant::now() + Duration::from_secs(9);
        let mut last: Option<(Instant, Duration)> = None;
        let (mut steady, mut turns) = (Duration::ZERO, Vec::new());
        while Instant::now() < until {
            let Ok((now, at)) = events.recv_timeout(Duration::from_secs(1)) else {
                break;
            };
            if let Some((before, from)) = last {
                let wait = now - before;
                if at < from {
                    turns.push(wait);
                } else if !turns.is_empty() {
                    steady = steady.max(wait);
                }
            }
            last = Some((now, at));
        }
        controls.send(Command::Quit);
        println!("within a turn at most {steady:?}, between turns {turns:?}");
    }

    #[test]
    fn a_paused_one_shows_a_frame_and_seeks_to_another() {
        let mut video = Driven::new([Command::Play(false), Command::Open(clip("pause"))]);
        video.until_it_is(VideoState::Paused);
        video.until(|video| !video.frames.is_empty());
        assert_eq!(video.frames[0], Duration::ZERO);
        video.pass(Duration::from_millis(200));
        assert!(
            video.frames.iter().all(|at| *at == Duration::ZERO),
            "it moved while paused: {:?}",
            video.frames
        );

        let to = Duration::from_millis(600);
        for at in [100, 300, 600] {
            video
                .controls
                .send(Command::Seek(Duration::from_millis(at)));
        }
        video.until_it_shows(to);
        assert_eq!(video.states.last(), Some(&VideoState::Paused));
    }

    /// Unmuting a video that decodes no audio builds it again, where it was.
    #[test]
    fn a_muted_one_decodes_no_audio_until_it_is_unmuted() {
        let mut video = Driven::new([Command::Play(false), Command::Open(clip("mute"))]);
        video.until_it_is(VideoState::Paused);
        assert!(!video.decodes_audio(), "muted, and the audio is decoded");

        let to = Duration::from_millis(600);
        video.controls.send(Command::Seek(to));
        video.until_it_shows(to);
        video.frames.clear();
        video.controls.send(Command::Mute(false));
        video.until(|video| !video.frames.is_empty() && !video.is_busy());
        assert!(video.decodes_audio(), "unmuted, and there is no audio");
        assert!(
            video.frames.iter().all(|at| at.abs_diff(to) <= FRAME * 2),
            "it did not stay where it was: {:?}",
            video.frames
        );
        assert!(
            !video.states[1..].contains(&VideoState::Loading),
            "unmuting said it was loading: {:?}",
            video.states
        );
    }

    /// Only the last of the files asked for at once is opened, and once: built
    /// for the sound it is asked for after.
    #[test]
    fn files_asked_for_at_once_are_one_to_open() {
        let mut video = Driven::new([
            Command::Open("no-such-file.mp4".into()),
            Command::Open(clip("once")),
            Command::Mute(false),
        ]);
        video.until_it_is(VideoState::Playing);
        assert_eq!(video.states, [VideoState::Loading, VideoState::Playing]);
        assert_eq!(video.player.generation, 1);
        assert!(video.decodes_audio());
    }

    #[test]
    fn one_that_cannot_be_played_says_so_and_another_can_be_opened() {
        let failed = |video: &Driven| matches!(video.states.last(), Some(VideoState::Failed(_)));
        let mut video = Driven::new([Command::Open("no-such-file.mp4".into())]);
        video.until(failed);
        video
            .controls
            .send(Command::Open(env!("CARGO_MANIFEST_PATH").into()));
        video.until_it_is(VideoState::Loading);
        video.until(failed);
        video.controls.send(Command::Open(clip("after")));
        video.until_it_is(VideoState::Playing);
    }

    /// A clip stored on its side is shown upright.
    #[test]
    fn a_clip_tagged_as_turned_is_turned_back() {
        // Of the whole file: GStreamer 1.24 writes no stream's own.
        let path = encode("turned.mp4", |file| {
            format!(
                "videotestsrc num-buffers=5 ! video/x-raw,width=64,height=48 ! jpegenc \
                 ! taginject scope=global tags=\"image-orientation=rotate-90\" ! qtmux ! {file}"
            )
        });
        let (controls, idle) = controls();
        let (out, events) = channel();
        idle.start(move |event| {
            let _ = out.send(event);
        });
        controls.send(Command::Open(path));
        let size = loop {
            match events
                .recv_timeout(Duration::from_secs(20))
                .expect("a frame")
            {
                Event::Frame(Some(frame)) => break frame.format().stood(),
                Event::State(VideoState::Failed(why)) => panic!("{why}"),
                _ => {}
            }
        };
        controls.send(Command::Quit);
        assert_eq!(size, (48, 64));
    }
}
