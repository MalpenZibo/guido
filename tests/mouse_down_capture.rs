//! A container can see a left press inside it on the way down, before
//! anything inside has it, and let it through (#973): `on_mouse_down_capture`,
//! the press's counterpart of `on_key_down_capture`.
//!
//! `on_mouse_down` cannot do it. It runs after the children, so a button
//! inside that takes the press means it is never called, and it always takes
//! the press, so an ancestor that wanted it never sees it.

use std::cell::RefCell;
use std::rc::Rc;

use guido::prelude::*;

mod common;
use common::Harness;

/// What each named handler heard, in the order it heard it.
type Log = Rc<RefCell<Vec<&'static str>>>;

fn log() -> Log {
    Rc::default()
}

fn heard(log: &Log) -> Vec<&'static str> {
    log.borrow().clone()
}

/// A capture that writes `name` and answers `response`.
fn capture(
    log: &Log,
    name: &'static str,
    response: EventResponse,
) -> impl Fn(f32, f32) -> EventResponse + 'static {
    let log = log.clone();
    move |_, _| {
        log.borrow_mut().push(name);
        response
    }
}

/// A click handler that writes `name`.
fn click(log: &Log, name: &'static str) -> impl Fn() + 'static {
    let log = log.clone();
    move || log.borrow_mut().push(name)
}

/// A 40×40 button at the origin of a 100×100 container.
fn button(log: &Log) -> Container {
    container()
        .width(40.0)
        .height(40.0)
        .on_click(click(log, "button"))
}

fn wrapper(log: &Log, response: EventResponse) -> Container {
    container()
        .width(100.0)
        .height(100.0)
        .on_mouse_down_capture(capture(log, "capture", response))
        .child(button(log))
}

/// The tooltip's case: around a button, the capture hears the press and the
/// button still takes it.
#[test]
fn a_capture_around_a_button_hears_the_press_the_button_takes() {
    let log = log();
    let mut h = Harness::laid_out(wrapper(&log, EventResponse::Ignored), 400.0, 400.0);

    h.click(20.0, 20.0);
    assert_eq!(heard(&log), ["capture", "button"]);
}

/// The marquee's case: a capture over content with no handler of its own lets
/// the press through to the ancestor that wanted it.
#[test]
fn a_capture_lets_the_press_through_to_an_ancestor() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(200.0)
            .height(200.0)
            .on_click(click(&log, "ancestor"))
            .child(
                container()
                    .width(100.0)
                    .height(100.0)
                    .on_mouse_down_capture(capture(&log, "capture", EventResponse::Ignored))
                    .child(container().width(60.0).height(20.0).background(Color::RED)),
            ),
        400.0,
        400.0,
    );

    h.click(20.0, 10.0);
    assert_eq!(heard(&log), ["capture", "ancestor"]);
}

#[test]
fn a_press_outside_the_container_is_not_heard() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(300.0)
            .height(300.0)
            .child(wrapper(&log, EventResponse::Ignored)),
        400.0,
        400.0,
    );

    h.click(150.0, 150.0);
    assert!(heard(&log).is_empty(), "{:?}", heard(&log));
}

/// `Handled` stops the press there: the button inside never hears it.
#[test]
fn a_capture_that_takes_the_press_keeps_it_from_the_button() {
    let log = log();
    let mut h = Harness::laid_out(wrapper(&log, EventResponse::Handled), 400.0, 400.0);

    h.click(20.0, 20.0);
    assert_eq!(heard(&log), ["capture"]);
}

/// A container an ancestor clips away is not pressed where it is cut off,
/// whatever its own box says — even when the press reaches it anyway, as the
/// second press of a chord that started on it does.
#[test]
fn a_press_where_an_ancestor_clips_the_container_away_is_not_heard() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(50.0)
            .height(100.0)
            .overflow(Overflow::Hidden)
            // Natural, so the wrapper keeps its 100 and runs past the clip.
            .child(
                container()
                    .width(natural())
                    .child(wrapper(&log, EventResponse::Ignored)),
            ),
        400.0,
        400.0,
    );

    h.click(80.0, 80.0);
    assert!(heard(&log).is_empty(), "{:?}", heard(&log));

    // The chord opens inside the clip, on the right button the capture does
    // not hear, and its left press lands where the clip cuts the wrapper off.
    h.send(Event::mouse_down(20.0, 20.0, MouseButton::Right));
    h.send(Event::mouse_move(80.0, 80.0));
    h.send(Event::mouse_down(80.0, 80.0, MouseButton::Left));
    h.send(Event::mouse_up(80.0, 80.0, MouseButton::Left));
    h.send(Event::mouse_up(80.0, 80.0, MouseButton::Right));
    assert!(heard(&log).is_empty(), "{:?}", heard(&log));

    h.click(20.0, 20.0);
    assert_eq!(heard(&log), ["capture", "button"], "inside the clip");
}

/// Nested captures hear the press on its way down: the outermost first.
#[test]
fn nested_captures_hear_the_press_outermost_first() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(200.0)
            .height(200.0)
            .on_mouse_down_capture(capture(&log, "outer", EventResponse::Ignored))
            .child(wrapper(&log, EventResponse::Ignored)),
        400.0,
        400.0,
    );

    h.click(20.0, 20.0);
    assert_eq!(heard(&log), ["outer", "capture", "button"]);
}

/// The capture is given the press in its own coordinates, as `on_mouse_down`
/// is.
#[test]
fn a_capture_hears_the_press_where_it_landed_in_its_own_coordinates() {
    let at = Rc::new(RefCell::new(None));
    let seen = at.clone();
    let mut h = Harness::laid_out(
        container().padding(30.0).child(
            container()
                .width(100.0)
                .height(100.0)
                .on_mouse_down_capture(move |x, y| {
                    *seen.borrow_mut() = Some((x, y));
                    EventResponse::Ignored
                }),
        ),
        400.0,
        400.0,
    );

    h.click(50.0, 45.0);
    assert_eq!(*at.borrow(), Some((20.0, 15.0)));
}

/// A finger landing is a press like any other.
#[test]
fn a_finger_press_is_heard() {
    let log = log();
    let mut h = Harness::laid_out(wrapper(&log, EventResponse::Ignored), 400.0, 400.0);

    h.send(Event::finger_down(20.0, 20.0));
    h.send(Event::mouse_up(20.0, 20.0, MouseButton::Left));
    assert_eq!(heard(&log), ["capture", "button"]);
}

/// Only the left press, as `on_mouse_down` has it: other buttons keep their
/// own handlers.
#[test]
fn a_right_press_is_not_heard() {
    let log = log();
    let mut h = Harness::laid_out(wrapper(&log, EventResponse::Ignored), 400.0, 400.0);

    h.send(Event::mouse_down(20.0, 20.0, MouseButton::Right));
    h.send(Event::mouse_up(20.0, 20.0, MouseButton::Right));
    assert!(heard(&log).is_empty(), "{:?}", heard(&log));
}

/// A press the capture takes still shows the capturing container's cursor:
/// the cursor is claimed before the capture can return.
#[test]
fn a_press_the_capture_takes_keeps_the_containers_cursor() {
    let log = log();
    let mut h = Harness::laid_out(
        wrapper(&log, EventResponse::Handled).cursor(CursorIcon::Crosshair),
        400.0,
        400.0,
    );

    h.tree.set_event_instant(Some(std::time::Instant::now()));
    h.send(Event::mouse_down(20.0, 20.0, MouseButton::Left));
    assert_eq!(
        h.tree.cursor_under_the_point().get_untracked(),
        Some(CursorIcon::Crosshair)
    );
    assert_eq!(heard(&log), ["capture"]);
}

/// A capture makes no container a target: a layer that only lays out and
/// listens on the way down, drawn over a sibling button, hears the press and
/// leaves it to the button beneath — it covers nothing.
#[test]
fn a_capture_only_layer_does_not_cover_the_sibling_beneath() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(100.0)
            .height(100.0)
            .layout(ZStack::new())
            .child(button(&log))
            .child(
                container()
                    .width(100.0)
                    .height(100.0)
                    .on_mouse_down_capture(capture(&log, "layer", EventResponse::Ignored)),
            ),
        400.0,
        400.0,
    );

    h.click(20.0, 20.0);
    assert_eq!(heard(&log), ["layer", "button"]);
}
