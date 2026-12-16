#![cfg(all(feature = "testing", feature = "video"))]
//! What a video's frames cost the frame they are drawn in.
//!
//! A video shown as a new image every frame made a texture every frame. A
//! [`video`] keeps the ones it has: a new frame is written into them once, the
//! surface is damaged where the video stands and nowhere else, and a surface
//! that repaints around a frame it has already drawn writes nothing (#1008).
//!
//! The frames are written here, so nothing in this file opens a file or needs
//! a decoder. Those are the player's own tests.

use std::time::Duration;

use guido::prelude::*;
use guido::testing::{Headless, VideoColour, VideoCounts, VideoFrame, VideoMatrix};
use guido::testing::{VideoOrientation, video_frames};

/// A frame of one colour, in full-range samples.
fn frame(size: (u32, u32), [y, u, v]: [u8; 3]) -> VideoFrame {
    let chroma = (size.0.div_ceil(2) * 2, size.1.div_ceil(2));
    VideoFrame::nv12(
        size,
        VideoColour {
            matrix: VideoMatrix::Bt709,
            full_range: true,
        },
        VideoOrientation::default(),
        (vec![y; (size.0 * size.1) as usize], size.0),
        ([u, v].repeat((chroma.0 / 2 * chroma.1) as usize), chroma.0),
    )
}

const WHITE: [u8; 3] = [255, 128, 128];
const BLACK: [u8; 3] = [0, 128, 128];

fn near(got: [u8; 4], want: [u8; 3]) -> bool {
    got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 3)
}

fn counts(streams: usize, textures_made: u64, frames_written: u64) -> VideoCounts {
    VideoCounts {
        streams,
        textures_made,
        frames_written,
    }
}

/// A 40×30 video 10 in from the corner of a 100×60 surface, with a square
/// beside it that can change on its own.
fn app(
    frames: RwSignal<Option<VideoFrame>>,
    beside: RwSignal<Color>,
) -> Option<(Headless, SurfaceId)> {
    let mut app = Headless::new_or_skip()?;
    let surface = app.surface(
        SurfaceConfig::new().height(60).background_color(Color::RED),
        move || {
            container()
                .padding(10.0)
                .layout(Flex::row().spacing(10.0))
                .child(
                    container()
                        .width(40.0)
                        .height(30.0)
                        .child(video_frames(frames).content_fit(ContentFit::Fill)),
                )
                .child(container().width(20.0).height(20.0).background(beside))
        },
    );
    app.configure(surface, 100, 60, 1.0);
    Some((app, surface))
}

#[test]
fn a_new_frame_is_written_once_into_the_textures_there_are() {
    let frames = create_signal(None);
    let beside = create_signal(Color::BLUE);
    let Some((mut app, surface)) = app(frames, beside) else {
        return;
    };
    app.step();
    assert_eq!(app.video_counts(), counts(0, 0, 0));
    assert!(
        near(app.read_pixel(surface, 30, 25), [255, 0, 0]),
        "nothing to show yet"
    );

    frames.set(Some(frame((16, 12), WHITE)));
    app.step();
    assert_eq!(app.video_counts(), counts(1, 1, 1));
    assert!(near(app.read_pixel(surface, 30, 25), [255, 255, 255]));

    let before = app.damage_reported(surface).len();
    frames.set(Some(frame((16, 12), BLACK)));
    app.step();
    assert_eq!(app.video_counts(), counts(1, 1, 2));
    assert!(near(app.read_pixel(surface, 30, 25), [0, 0, 0]));
    for &(x, y, width, height) in &app.damage_reported(surface)[before..] {
        assert!(
            x >= 8 && y >= 8 && x + width <= 52 && y + height <= 42,
            "a frame damaged more than its video: {:?}",
            (x, y, width, height)
        );
    }
    assert!(
        app.damage_reported(surface).len() > before,
        "it was not repainted"
    );

    // Something else repaints: the frame is drawn from the texture it is in.
    beside.set(Color::GREEN);
    app.step();
    assert!(near(app.read_pixel(surface, 70, 20), [0, 255, 0]));
    assert!(near(app.read_pixel(surface, 30, 25), [0, 0, 0]));
    assert_eq!(
        app.video_counts(),
        counts(1, 1, 2),
        "a frame already drawn was written again"
    );
}

/// A new size is a new set of textures, in place of the old one, and a video
/// that goes takes its own with it.
#[test]
fn the_textures_follow_the_video() {
    let frames = create_signal(Some(frame((16, 12), WHITE)));
    let shown = create_signal(true);
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    let surface = app.surface(SurfaceConfig::new().height(60), move || {
        container().children(move || shown.get().then(|| video_frames(frames)))
    });
    app.configure(surface, 100, 60, 1.0);
    app.step();
    // With nothing to size it, it is the size of its frames — and contained
    // rather than stretched, so the rest of the surface is not it.
    assert!(near(app.read_pixel(surface, 1, 1), [255, 255, 255]));

    // An odd size: the last column of chroma stands for one column of luma.
    frames.set(Some(frame((33, 21), WHITE)));
    app.step();
    app.step();
    assert_eq!(app.video_counts(), counts(1, 2, 2));
    assert!(near(app.read_pixel(surface, 30, 18), [255, 255, 255]));

    shown.set(false);
    app.step();
    app.step();
    assert_eq!(
        app.video_counts().streams,
        0,
        "the video is gone and its textures are not"
    );
}

/// A picture stored on its side is drawn standing, and has the size it has
/// when it stands: the stored left half is the top of one turned clockwise.
#[test]
fn a_frame_stored_on_its_side_is_drawn_standing() {
    let row = [[255u8; 20], [0; 20]].concat();
    let (luma, chroma) = (row.repeat(20), vec![128u8; 40 * 10]);
    let turned = |turns, mirrored| {
        VideoFrame::nv12(
            (40, 20),
            VideoColour {
                matrix: VideoMatrix::Bt709,
                full_range: true,
            },
            VideoOrientation { mirrored, turns },
            (luma.clone(), 40),
            (chroma.clone(), 40),
        )
    };
    for (turns, mirrored, white, black) in [
        (0, false, (10, 20), (30, 20)),
        (0, true, (30, 20), (10, 20)),
        (1, false, (20, 10), (20, 30)),
        (2, false, (30, 20), (10, 20)),
        (3, false, (20, 30), (20, 10)),
    ] {
        let Some(mut app) = Headless::new_or_skip() else {
            return;
        };
        let frame = create_signal(Some(turned(turns, mirrored)));
        let surface = app.surface(SurfaceConfig::new().height(40), move || {
            container()
                .width(40.0)
                .height(40.0)
                .layout(Flex::column().center())
                .child(video_frames(frame))
        });
        app.configure(surface, 40, 40, 1.0);
        app.step();
        let which = format!("{turns} turns, mirrored: {mirrored}");
        assert!(
            near(app.read_pixel(surface, white.0, white.1), [255, 255, 255]),
            "{which}"
        );
        assert!(
            near(app.read_pixel(surface, black.0, black.1), [0, 0, 0]),
            "{which}"
        );
        // Twice as tall as wide once it stands, so its sides are not it.
        let beside = if turns % 2 == 1 {
            (4, white.1)
        } else {
            (white.0, 4)
        };
        let empty = app.read_pixel(surface, beside.0, beside.1);
        assert!(!near(empty, [255, 255, 255]), "{which}");
    }
}

/// A file opened by the widget, all the way to its state: the one here is not
/// a video, which every machine can find out.
#[test]
fn a_file_that_cannot_be_played_says_so() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    let failed = create_signal(false);
    let surface = app.surface(SurfaceConfig::new().height(60), move || {
        let clip = video(env!("CARGO_MANIFEST_PATH"));
        let state = clip.handle().state();
        create_effect(move || failed.set(matches!(state.get(), VideoState::Failed(_))));
        container().child(clip)
    });
    app.configure(surface, 100, 60, 1.0);
    for _ in 0..1000 {
        app.step();
        if failed.get_untracked() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("it never said it had failed");
}
