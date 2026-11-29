#![cfg(feature = "testing")]
//! A memo made in a leaving child's scope has its value (#967).
//!
//! A child that plays an exit is paused while it leaves, and an effect made in
//! a paused scope waits for the resume to run at all. A memo's first run is
//! what gives it a value, so it cannot wait: the first memo made in the scope
//! of a panel that was leaving used to panic.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use guido::prelude::*;
use guido::testing::Headless;

const FRAME: Duration = Duration::from_millis(16);

/// A panel that slides out over 200 ms when it is taken away keeps the scope
/// it was built in, and a memo is made in that scope while it leaves.
#[test]
fn a_memo_made_in_a_leaving_panels_scope_has_its_value() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    let shown = create_signal(true);
    let page = create_signal(2);
    let panel_scope = Rc::new(Cell::new(None));

    let kept = panel_scope.clone();
    let surface = app.surface(
        SurfaceConfig::new()
            .height(10)
            .anchor(Anchor::TOP | Anchor::LEFT | Anchor::RIGHT),
        move || {
            container().child(move || {
                shown.get().then(|| {
                    kept.set(current_owner());
                    container().width(20.0).height(10.0).translate(
                        Translate::NONE
                            .transition(Transition::new(200.0, TimingFunction::Linear))
                            .exiting_to(Translate::new(-100.0, 0.0)),
                    )
                })
            })
        },
    );
    app.configure(surface, 400, 10, 1.0);

    let t0 = Instant::now();
    app.step_at(t0);
    shown.set(false);
    app.step_at(t0 + FRAME);

    let scope = panel_scope.get().expect("the panel was built in a scope");
    let doubled = scope.run(|| create_memo(move || page.get() * 2));
    assert_eq!(doubled.get(), 4);
}
