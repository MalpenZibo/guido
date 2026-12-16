//! One decoded frame, and the stream it belongs to.

use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use gstreamer as gst;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

/// The weights of red and blue in a frame's luma, which is what tells one
/// YUV from another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VideoMatrix {
    /// Standard definition.
    Bt601,
    /// High definition.
    Bt709,
    /// Ultra high definition.
    Bt2020,
}

/// How a frame's samples say a colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoColour {
    pub matrix: VideoMatrix,
    /// Whether the samples use all 256 values, rather than 16 to 235 for luma
    /// and 16 to 240 for chroma.
    pub full_range: bool,
}

impl VideoColour {
    fn of(info: &gst_video::VideoInfo) -> Self {
        use gst_video::{VideoColorMatrix, VideoColorRange};
        let colorimetry = info.colorimetry();
        Self {
            matrix: match colorimetry.matrix() {
                VideoColorMatrix::Bt601 | VideoColorMatrix::Fcc => VideoMatrix::Bt601,
                VideoColorMatrix::Bt2020 => VideoMatrix::Bt2020,
                VideoColorMatrix::Bt709 | VideoColorMatrix::Smpte240m => VideoMatrix::Bt709,
                // Untagged: what every player assumes of the size.
                _ if info.height() < 720 => VideoMatrix::Bt601,
                _ => VideoMatrix::Bt709,
            },
            full_range: colorimetry.range() == VideoColorRange::Range0_255,
        }
    }

    /// Red, green and blue as weights of `(y, u, v, 1)`, for samples read as
    /// 0 to 1.
    pub(crate) fn to_rgb(self) -> [[f32; 4]; 3] {
        let (kr, kb) = match self.matrix {
            VideoMatrix::Bt601 => (0.299, 0.114),
            VideoMatrix::Bt709 => (0.2126, 0.0722),
            VideoMatrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1.0 - kr - kb;
        let (black, luma, chroma) = if self.full_range {
            (0.0, 1.0, 1.0)
        } else {
            (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0)
        };
        let row = |u: f32, v: f32| {
            let (u, v) = (u * chroma, v * chroma);
            [luma, u, v, -black * luma - (u + v) * (128.0 / 255.0)]
        };
        [
            row(0.0, 2.0 * (1.0 - kr)),
            row(-2.0 * kb * (1.0 - kb) / kg, -2.0 * kr * (1.0 - kr) / kg),
            row(2.0 * (1.0 - kb), 0.0),
        ]
    }
}

/// What has to be done to a frame's picture to stand it up: mirrored or not,
/// and then turned. A phone stores a portrait clip on its side and says so in a
/// tag.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VideoOrientation {
    pub mirrored: bool,
    /// Quarter turns, clockwise.
    pub turns: u8,
}

impl VideoOrientation {
    /// What the tags that reached `pad` say.
    pub(super) fn of(pad: &gst::Pad) -> Self {
        (0..)
            .map_while(|index| pad.sticky_event::<gst::event::Tag>(index))
            .find_map(|event| {
                let tag = event.tag().get::<gst::tags::ImageOrientation>()?;
                Some(Self::named(tag.get()))
            })
            .unwrap_or_default()
    }

    fn named(tag: &str) -> Self {
        let turn = tag.strip_prefix("flip-");
        Self {
            mirrored: turn.is_some(),
            turns: match turn.unwrap_or(tag) {
                "rotate-90" => 1,
                "rotate-180" => 2,
                "rotate-270" => 3,
                _ => 0,
            },
        }
    }

    /// The size a picture of `size` has once it stands.
    fn stood<T>(self, (width, height): (T, T)) -> (T, T) {
        if self.turns.is_multiple_of(2) {
            (width, height)
        } else {
            (height, width)
        }
    }

    /// Where a point of the picture as it stands is in the one that was
    /// stored, `size` large: `x` and `y` of it as weights of `(x, y, 1)`.
    pub(crate) fn to_stored(self, size: (u32, u32)) -> [[f32; 3]; 2] {
        let (width, height) = (size.0 as f32, size.1 as f32);
        let [mut across, down] = match self.turns % 4 {
            0 => [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            1 => [[0.0, 1.0, 0.0], [-1.0, 0.0, height]],
            2 => [[-1.0, 0.0, width], [0.0, -1.0, height]],
            _ => [[0.0, -1.0, width], [1.0, 0.0, 0.0]],
        };
        if self.mirrored {
            across = [-across[0], -across[1], width - across[2]];
        }
        [across, down]
    }
}

/// Everything about a frame but its samples and its time: what a stream's
/// textures are made for, and the same from one of its frames to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FrameFormat {
    /// In samples, as stored.
    pub(crate) size: (u32, u32),
    pub(crate) colour: VideoColour,
    pub(crate) orientation: VideoOrientation,
}

impl FrameFormat {
    /// In samples, as it stands.
    pub(crate) fn stood(&self) -> (u32, u32) {
        self.orientation.stood(self.size)
    }
}

/// Where a frame's samples are.
// Always behind the frame's `Arc`, and the small one is a test's.
#[allow(clippy::large_enum_variant)]
enum Samples {
    /// In the decoder's own buffer, given back to it when the frame goes.
    Decoded(gst_video::VideoFrame<gst_video::video_frame::Readable>),
    #[cfg(feature = "testing")]
    Given([(Vec<u8>, u32); 2]),
}

struct FrameData {
    format: FrameFormat,
    /// How much wider than tall one pixel is shown.
    pixel_aspect: f32,
    at: Duration,
    samples: Samples,
}

/// One decoded frame in NV12: a luma sample a pixel, and a pair of chroma
/// samples for every four.
///
/// Shared, and equal to another only where it is the same frame, so that
/// asking whether a frame is new reads none of it.
#[derive(Clone)]
pub struct VideoFrame(Arc<FrameData>);

impl VideoFrame {
    /// The frame in `sample`, or `None` for one that is not NV12 in memory.
    pub(super) fn decoded(sample: &gst::Sample, orientation: VideoOrientation) -> Option<Self> {
        let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
        let buffer = sample.buffer_owned()?;
        let at = sample
            .segment()
            .and_then(|segment| segment.downcast_ref::<gst::ClockTime>())
            .and_then(|segment| segment.to_stream_time(buffer.pts()?))
            .map_or(Duration::ZERO, Duration::from);
        let par = info.par();
        Some(Self(Arc::new(FrameData {
            format: FrameFormat {
                size: (info.width(), info.height()),
                colour: VideoColour::of(&info),
                orientation,
            },
            pixel_aspect: par.numer() as f32 / par.denom() as f32,
            at,
            samples: Samples::Decoded(
                gst_video::VideoFrame::from_buffer_readable(buffer, &info).ok()?,
            ),
        })))
    }

    /// A frame of samples a test wrote: `luma` and `chroma`, each with the
    /// bytes one of its rows takes.
    #[cfg(feature = "testing")]
    pub fn nv12(
        size: (u32, u32),
        colour: VideoColour,
        orientation: VideoOrientation,
        luma: (Vec<u8>, u32),
        chroma: (Vec<u8>, u32),
    ) -> Self {
        Self(Arc::new(FrameData {
            format: FrameFormat {
                size,
                colour,
                orientation,
            },
            pixel_aspect: 1.0,
            at: Duration::ZERO,
            samples: Samples::Given([luma, chroma]),
        }))
    }

    pub(crate) fn format(&self) -> FrameFormat {
        self.0.format
    }

    /// The size it is shown at, which is not the size it is stored at where it
    /// is stored turned or its pixels are not square.
    pub(crate) fn natural_size(&self) -> (f32, f32) {
        let FrameFormat {
            size: (width, height),
            orientation,
            ..
        } = self.0.format;
        orientation.stood((width as f32 * self.0.pixel_aspect, height as f32))
    }

    /// How far into the video it is.
    pub(crate) fn at(&self) -> Duration {
        self.0.at
    }

    /// Luma, then chroma, each with the bytes one of its rows takes.
    pub(crate) fn planes(&self) -> Option<[(&[u8], u32); 2]> {
        match &self.0.samples {
            Samples::Decoded(frame) => {
                let plane = |index: u32| {
                    let stride = u32::try_from(*frame.plane_stride().get(index as usize)?).ok()?;
                    Some((frame.plane_data(index).ok()?, stride))
                };
                Some([plane(0)?, plane(1)?])
            }
            #[cfg(feature = "testing")]
            Samples::Given([luma, chroma]) => Some([(&luma.0, luma.1), (&chroma.0, chroma.1)]),
        }
    }

    /// Its identity without its samples, so remembering which frame was drawn
    /// last does not keep the decoder from its buffer.
    pub(crate) fn mark(&self) -> FrameMark {
        FrameMark(Arc::downgrade(&self.0))
    }
}

impl PartialEq for VideoFrame {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Debug for VideoFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoFrame")
            .field("format", &self.0.format)
            .field("at", &self.0.at)
            .finish_non_exhaustive()
    }
}

/// See [`VideoFrame::mark`].
pub(crate) struct FrameMark(Weak<FrameData>);

impl FrameMark {
    pub(crate) fn is(&self, frame: &VideoFrame) -> bool {
        std::ptr::eq(self.0.as_ptr(), Arc::as_ptr(&frame.0))
    }
}

/// Which video a frame is of. The renderer keeps one set of textures for each,
/// for as long as the video does.
#[derive(Clone, Default)]
pub struct VideoStream(Rc<()>);

impl VideoStream {
    pub(crate) fn mark(&self) -> std::rc::Weak<()> {
        Rc::downgrade(&self.0)
    }

    pub(crate) fn is(&self, mark: &std::rc::Weak<()>) -> bool {
        std::ptr::eq(mark.as_ptr(), Rc::as_ptr(&self.0))
    }
}

impl PartialEq for VideoStream {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Debug for VideoStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "VideoStream({:p})", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(colour: VideoColour, yuv: [u8; 3]) -> [u8; 3] {
        let [y, u, v] = yuv.map(|sample| sample as f32 / 255.0);
        colour
            .to_rgb()
            .map(|[a, b, c, d]| ((a * y + b * u + c * v + d).clamp(0.0, 1.0) * 255.0).round() as u8)
    }

    /// Pure red in each, from the standards' own tables, and the two ends of
    /// the luma scale.
    #[test]
    fn samples_become_the_colour_they_stand_for() {
        use VideoMatrix::*;
        let near = |got: [u8; 3], want: [u8; 3]| {
            assert!(
                got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 2),
                "{got:?} is not {want:?}"
            );
        };
        for (matrix, red) in [
            (Bt601, [81, 90, 240]),
            (Bt709, [63, 102, 240]),
            (Bt2020, [74, 97, 240]),
        ] {
            let limited = VideoColour {
                matrix,
                full_range: false,
            };
            near(rgb(limited, red), [255, 0, 0]);
            near(rgb(limited, [16, 128, 128]), [0, 0, 0]);
            near(rgb(limited, [235, 128, 128]), [255, 255, 255]);
            let full = VideoColour {
                matrix,
                full_range: true,
            };
            near(rgb(full, [0, 128, 128]), [0, 0, 0]);
            near(rgb(full, [255, 128, 128]), [255, 255, 255]);
        }
        let full = VideoColour {
            matrix: Bt601,
            full_range: true,
        };
        near(rgb(full, [76, 85, 255]), [255, 0, 0]);
    }

    /// Each orientation by where it takes the corners of a 4×2 picture, from
    /// the table EXIF numbers them in: what GStreamer's names stand for.
    #[test]
    fn a_picture_is_stood_up_the_way_its_tag_says() {
        // Where the stored top-left and top-right corners are shown.
        for (tag, left, right) in [
            ("rotate-0", (0, 0), (4, 0)),
            ("flip-rotate-0", (4, 0), (0, 0)),
            ("rotate-180", (4, 2), (0, 2)),
            ("flip-rotate-180", (0, 2), (4, 2)),
            ("flip-rotate-270", (0, 0), (0, 4)),
            ("rotate-90", (2, 0), (2, 4)),
            ("flip-rotate-90", (2, 4), (2, 0)),
            ("rotate-270", (0, 4), (0, 0)),
        ] {
            let to_stored = VideoOrientation::named(tag).to_stored((4, 2));
            for ((x, y), stored) in [(left, [0.0, 0.0]), (right, [4.0, 0.0])] {
                let found = to_stored.map(|[a, b, c]| a * x as f32 + b * y as f32 + c);
                assert_eq!(found, stored, "{tag}");
            }
        }
    }
}
