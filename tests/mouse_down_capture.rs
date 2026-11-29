//! A container can see a press inside it on the way down, before anything
//! inside has it, and let it through (#973): `on_mouse_down_capture`, the
//! press's counterpart of `on_key_down_capture`. It hears every button and is
//! told which (#979).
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
) -> impl Fn(f32, f32, MouseButton) -> EventResponse + 'static {
    let log = log.clone();
    move |_, _, _| {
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

    // The chord opens inside the clip on the right button, which the capture
    // hears, and its left press lands where the clip cuts the wrapper off.
    h.send(Event::mouse_down(20.0, 20.0, MouseButton::Right));
    h.send(Event::mouse_move(80.0, 80.0));
    h.send(Event::mouse_down(80.0, 80.0, MouseButton::Left));
    h.send(Event::mouse_up(80.0, 80.0, MouseButton::Left));
    h.send(Event::mouse_up(80.0, 80.0, MouseButton::Right));
    assert_eq!(heard(&log), ["capture"], "the right press only");

    h.click(20.0, 20.0);
    assert_eq!(
        heard(&log),
        ["capture", "capture", "button"],
        "inside the clip"
    );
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
                .on_mouse_down_capture(move |x, y, _| {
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

/// A capture that writes `name` and the button it was told, and answers
/// `response`.
fn capture_button(
    log: &Log,
    response: EventResponse,
) -> impl Fn(f32, f32, MouseButton) -> EventResponse + 'static {
    let log = log.clone();
    move |_, _, button| {
        log.borrow_mut().push(match button {
            MouseButton::Left => "capture left",
            MouseButton::Right => "capture right",
            MouseButton::Middle => "capture middle",
        });
        response
    }
}

/// A 40×40 control at the origin that answers each button with its own
/// handler.
fn every_button(log: &Log) -> Container {
    container()
        .width(40.0)
        .height(40.0)
        .on_click(click(log, "left"))
        .on_right_click(click(log, "right"))
        .on_middle_click(click(log, "middle"))
}

fn press(h: &mut Harness, x: f32, y: f32, button: MouseButton) {
    h.send(Event::mouse_down(x, y, button));
    h.send(Event::mouse_up(x, y, button));
}

/// Every button is heard on its way down, and the capture is told which: the
/// tooltip over an icon with a context menu closes on the right press too.
/// What is inside still gets each one.
#[test]
fn a_capture_hears_every_button_and_is_told_which() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(100.0)
            .height(100.0)
            .on_mouse_down_capture(capture_button(&log, EventResponse::Ignored))
            .child(every_button(&log)),
        400.0,
        400.0,
    );

    for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
        press(&mut h, 20.0, 20.0, button);
    }
    assert_eq!(
        heard(&log),
        [
            "capture left",
            "left",
            "capture right",
            "right",
            "capture middle",
            "middle"
        ]
    );
}

/// `Handled` keeps a right or middle press from what is inside, as it does a
/// left one.
#[test]
fn a_capture_that_takes_a_right_or_middle_press_keeps_it_from_the_handler_inside() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(100.0)
            .height(100.0)
            .on_mouse_down_capture(capture_button(&log, EventResponse::Handled))
            .child(every_button(&log)),
        400.0,
        400.0,
    );

    press(&mut h, 20.0, 20.0, MouseButton::Right);
    press(&mut h, 20.0, 20.0, MouseButton::Middle);
    assert_eq!(heard(&log), ["capture right", "capture middle"]);
}

/// Whatever the button, a press outside the container, or where an ancestor
/// clips it away, is not heard.
#[test]
fn a_right_or_middle_press_outside_or_clipped_away_is_not_heard() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(300.0)
            .height(300.0)
            .layout(Flex::row())
            .child(
                container()
                    .width(50.0)
                    .height(100.0)
                    .overflow(Overflow::Hidden)
                    .child(
                        container()
                            .width(natural())
                            .child(wrapper(&log, EventResponse::Ignored)),
                    ),
            ),
        400.0,
        400.0,
    );

    for button in [MouseButton::Right, MouseButton::Middle] {
        press(&mut h, 80.0, 80.0, button);
        press(&mut h, 200.0, 200.0, button);
    }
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

/// A capture that writes which button it heard.
fn buttons(log: &Log) -> impl Fn(f32, f32, MouseButton) -> EventResponse + 'static {
    let log = log.clone();
    move |_, _, button| {
        log.borrow_mut().push(match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
        });
        EventResponse::Ignored
    }
}

/// Reached, and still not heard: a press in a rounded corner is inside what
/// the container is offered, outside its shape, whatever the button.
#[test]
fn a_press_in_a_rounded_corner_is_not_heard_by_any_button() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(100.0)
            .height(100.0)
            .corners(40.0)
            .background(Color::RED)
            .on_mouse_down_capture(buttons(&log)),
        400.0,
        400.0,
    );

    for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
        press(&mut h, 2.0, 2.0, button);
    }
    assert!(heard(&log).is_empty(), "{:?}", heard(&log));

    press(&mut h, 50.0, 50.0, MouseButton::Right);
    assert_eq!(heard(&log), ["right"], "and inside it is");
}

/// A second button pressed while the first is held keeps the route the first
/// opened (#625), and a capture on that route hears it, told which button:
/// `mousedown` and WPF's `PreviewMouseDown` fire for it, as guido's own
/// `on_right_click` does.
#[test]
fn a_second_button_pressed_while_the_first_is_held_is_heard() {
    let log = log();
    let mut h = Harness::laid_out(
        container()
            .width(100.0)
            .height(100.0)
            .on_mouse_down_capture(buttons(&log)),
        400.0,
        400.0,
    );

    h.send(Event::mouse_down(50.0, 50.0, MouseButton::Left));
    h.send(Event::mouse_down(50.0, 50.0, MouseButton::Right));
    h.send(Event::mouse_up(50.0, 50.0, MouseButton::Right));
    h.send(Event::mouse_up(50.0, 50.0, MouseButton::Left));
    assert_eq!(heard(&log), ["left", "right"]);
}
