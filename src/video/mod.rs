//! What plays a [`video`](crate::widgets::video()): a GStreamer pipeline on a
//! thread of its own, and the frames it hands over.

// Nothing here reads a signal or touches the tree: the widget sends a command
// and is told of events. Nothing outside these two names GStreamer.
pub(crate) mod frame;
pub(crate) mod player;

use std::sync::Arc;

/// What a video is doing, as [`VideoHandle::state`](crate::widgets::VideoHandle::state)
/// says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VideoState {
    /// Opened, with no frame to show yet.
    Loading,
    /// Moving.
    Playing,
    /// Stopped on a frame.
    Paused,
    /// Stopped on its last frame, having reached the end.
    Ended,
    /// It cannot be played, and why: no such file, no decoder for it, or no
    /// picture in it.
    Failed(Arc<str>),
}
