//! The part of a child drawn outside its parent is inside the parent, as in
//! the browser: what the pointer does there and the child does not take goes
//! on to the parent, and the parent's cursor shows there unless the child
//! declares its own (#1005). Hover already followed in #1002.
//!
//! Each test has a 60×30 button and a 20×20 badge drawn at (50, 5), so the
//! badge's right half — x 60 to 70 — hangs past the button's edge. (65, 15) is
//! on that half.

use std::cell::RefCell;
use std::rc::Rc;

use guido::prelude::*;
use guido::renderer::{DrawCommand, RenderNode};
use guido::widgets::ScrollSource;

mod common;
use common::Harness;

const OVERHANG: (f32, f32) = (65.0, 15.0);

/// What each callback said, in the order it said it.
#[derive(Clone, Default)]
struct Heard(Rc<RefCell<Vec<&'static str>>>);

impl Heard {
    fn say(&self, what: &'static str) -> impl Fn() + 'static {
        let heard = self.0.clone();
        move || heard.borrow_mut().push(what)
    }

    fn take(&self) -> Vec<&'static str> {
        self.0.take()
    }
}

fn badge() -> Container {
    container()
        .width(20.0)
        .height(20.0)
        .background(Color::BLUE)
        .translate(Translate::new(50.0, 5.0))
}

/// The button, with `badge` laid at its origin and drawn where `badge` says.
fn button(badge: Container) -> Container {
    container()
        .width(60.0)
        .height(30.0)
        .background(Color::RED)
        .child(container().layout(ZStack::new()).child(badge))
}

fn laid_out(button: Container) -> Harness {
    Harness::laid_out(button, 200.0, 100.0)
}

#[test]
fn a_press_on_the_overhang_the_badge_does_not_take_is_the_buttons() {
    let heard = Heard::default();
    let mut h = laid_out(
        button(badge())
            .on_click(heard.say("click"))
            .on_double_click(heard.say("double"))
            .on_right_click(heard.say("right"))
            .on_middle_click(heard.say("middle")),
    );
    let (x, y) = OVERHANG;

    h.click(x, y);
    assert_eq!(heard.take(), ["click"], "a click");

    h.send(common::press_numbered(x, y, 2));
    h.send(Event::mouse_up(x, y, MouseButton::Left));
    assert_eq!(heard.take(), ["click", "double"], "a double click");

    h.send(Event::mouse_down(x, y, MouseButton::Right));
    assert_eq!(heard.take(), ["right"], "a right click");

    h.send(Event::mouse_down(x, y, MouseButton::Middle));
    assert_eq!(heard.take(), ["middle"], "a middle click");
}

#[test]
fn a_badge_with_a_click_of_its_own_keeps_it() {
    let heard = Heard::default();
    let mut h =
        laid_out(button(badge().on_click(heard.say("badge"))).on_click(heard.say("button")));

    h.click(OVERHANG.0, OVERHANG.1);
    assert_eq!(heard.take(), ["badge"]);
}

/// The ripple is drawn clipped to the button, so a disc centred where the
/// press landed, outside it, would hardly show.
#[test]
fn a_press_on_the_overhang_ripples_from_the_nearest_point_of_the_button() {
    let mut h = laid_out(button(badge()).on_click(|| {}).when_pressed(|s| s.ripple()));

    let pressed = std::time::Instant::now();
    h.send_at(
        Event::mouse_down(OVERHANG.0, OVERHANG.1, MouseButton::Left),
        pressed,
    );
    h.advance(pressed + std::time::Duration::from_millis(1));
    let root = h.paint();
    // A millisecond in, the disc has begun drifting toward the middle.
    let ((x, y), _) = ripple_disc(&root).expect("the press ripples");
    assert!(
        (x - 60.0).abs() < 0.5 && y == 15.0,
        "it starts on the edge nearest the press, not at ({x}, {y})"
    );
}

/// A release on the overhang is a release on the button: the press activated
/// it, so its ripple finishes spreading rather than going as a release that
/// wandered off does.
#[test]
fn a_release_on_the_overhang_completes_the_buttons_ripple() {
    let ripple_after_a_release_at = |at: (f32, f32)| {
        let mut h = laid_out(button(badge()).on_click(|| {}).when_pressed(|s| s.ripple()));
        let pressed = std::time::Instant::now();
        let later = |ms| pressed + std::time::Duration::from_millis(ms);
        h.send_at(
            Event::mouse_down(OVERHANG.0, OVERHANG.1, MouseButton::Left),
            pressed,
        );
        h.send_at(Event::mouse_up(at.0, at.1, MouseButton::Left), later(20));
        h.advance(later(120));
        ripple_disc(&h.paint()).map_or(0.0, |(_, radius)| radius)
    };

    let completed = ripple_after_a_release_at(OVERHANG);
    let abandoned = ripple_after_a_release_at((150.0, 80.0));
    assert!(
        completed > abandoned,
        "released on the overhang, the disc spreads ({completed}) past one released \
         elsewhere ({abandoned})"
    );
}

#[test]
fn a_press_on_the_overhang_focuses_a_focusable_button() {
    guido::reactive::focus::clear_focus();
    let mut h = laid_out(button(badge()).focusable(true));

    h.send(Event::mouse_down(OVERHANG.0, OVERHANG.1, MouseButton::Left));
    assert_eq!(guido::reactive::focus::focused_widget(), Some(h.root));
}

#[test]
fn the_wheel_on_the_overhang_reaches_the_buttons_on_scroll() {
    let heard = Heard::default();
    let say = heard.say("scroll");
    let mut h = laid_out(button(badge()).on_scroll(move |_, _, _| say()));

    h.send(Event::scroll(
        OVERHANG.0,
        OVERHANG.1,
        0.0,
        10.0,
        ScrollSource::Wheel,
    ));
    assert_eq!(heard.take(), ["scroll"]);
}

#[test]
fn the_overhang_shows_the_buttons_cursor_unless_the_badge_has_one() {
    let cursor_at = |h: &mut Harness, (x, y): (f32, f32)| {
        h.tree.set_event_instant(Some(std::time::Instant::now()));
        h.send(Event::mouse_move(x, y));
        h.tree.cursor_under_the_point().get_untracked()
    };

    let mut h = laid_out(button(badge()).cursor(CursorIcon::Pointer));
    assert_eq!(cursor_at(&mut h, OVERHANG), Some(CursorIcon::Pointer));

    let mut h = laid_out(button(badge().cursor(CursorIcon::Text)).cursor(CursorIcon::Pointer));
    assert_eq!(
        cursor_at(&mut h, OVERHANG),
        Some(CursorIcon::Text),
        "the badge's own"
    );
}

#[test]
fn a_move_on_the_overhang_is_heard_by_the_button_before_the_badge() {
    let heard = Heard::default();
    let (button_says, badge_says) = (heard.say("button"), heard.say("badge"));
    let mut h = laid_out(
        button(badge().on_pointer_move(move |_, _| badge_says()))
            .on_pointer_move(move |_, _| button_says()),
    );

    h.send(Event::mouse_move(OVERHANG.0, OVERHANG.1));
    assert_eq!(heard.take(), ["button", "badge"]);
}

/// A button that clips hides the overhang, and nothing is there to press.
#[test]
fn a_button_that_clips_takes_nothing_on_the_part_it_hides() {
    let heard = Heard::default();
    let mut h = laid_out(
        button(badge())
            .overflow(Overflow::Hidden)
            .on_click(heard.say("click")),
    );

    h.click(OVERHANG.0, OVERHANG.1);
    assert_eq!(heard.take(), Vec::<&str>::new());
}

/// The centre and radius of the first ripple disc painted anywhere in the
/// tree, in the coordinates of the node that draws it.
fn ripple_disc(node: &RenderNode) -> Option<((f32, f32), f32)> {
    node.commands
        .iter()
        .chain(node.overlay_commands.iter())
        .find_map(|command| match &**command {
            DrawCommand::Circle { center, radius, .. } => Some((*center, *radius)),
            _ => None,
        })
        .or_else(|| node.children.iter().find_map(|child| ripple_disc(child)))
}
