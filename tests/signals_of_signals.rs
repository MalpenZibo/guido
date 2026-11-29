//! A writable signal holds whatever lives on the UI thread, signals included.
//!
//! Signal values are stored on the thread that made them, so nothing about
//! holding one asks for `Send`. Only a `writer()` crosses threads, and it asks
//! for `Send` itself. Until #966 `create_signal` asked as well, so no
//! writable signal could hold another signal, an `Rc`, or a row of per-item
//! state, and the only way out was a constant `Rc<RefCell<_>>` notified by
//! hand.

use guido::prelude::*;
use guido::reactive::owner::with_owner;
use guido::reactive::{GlobalSignal, provide_signal_context};

#[derive(Clone, PartialEq)]
struct Row {
    expanded: RwSignal<bool>,
    title: String,
}

fn row(title: &str) -> Row {
    Row {
        expanded: create_signal(false),
        title: title.to_owned(),
    }
}

#[test]
fn a_writable_signal_holds_a_list_of_signals() {
    let rows = create_signal(Vec::<Row>::new());
    let count = create_memo(move || rows.with(Vec::len));

    rows.update(|rows| rows.push(row("one")));
    rows.update(|rows| rows.push(row("two")));
    assert_eq!(
        count.get(),
        2,
        "every write notifies, with no trigger by hand"
    );

    let open = create_memo(move || {
        rows.with(|rows| {
            rows.iter()
                .filter(|row| row.expanded.get())
                .map(|row| row.title.clone())
                .collect::<Vec<_>>()
        })
    });
    assert!(open.get().is_empty());

    rows.with_untracked(|rows| rows[1].expanded.set(true));
    assert_eq!(
        open.get(),
        ["two"],
        "a memo reads through to the inner signals"
    );
}

#[test]
fn a_memo_holds_what_is_not_send() {
    let rows = create_signal(vec![row("one")]);
    let first: Memo<Option<Row>> = create_memo(move || rows.with(|rows| rows.first().cloned()));
    rows.set(vec![row("two")]);

    assert_eq!(first.get().map(|row| row.title), Some("two".to_owned()));
}

#[test]
fn a_context_signal_holds_what_is_not_send() {
    let ((), _scope) = with_owner(|| {
        let rows = provide_signal_context(vec![row("one")]);
        let read_back = expect_context::<RwSignal<Vec<Row>>>();
        rows.update(|rows| rows.push(row("two")));
        assert_eq!(read_back.with(Vec::len), 2);
    });
}

static SURFACES: GlobalSignal<Vec<RwSignal<bool>>> = GlobalSignal::new(Vec::new);

#[test]
fn a_global_signal_holds_what_is_not_send() {
    SURFACES
        .get()
        .update(|surfaces| surfaces.push(create_signal(true)));
    assert!(SURFACES.get().with(|surfaces| surfaces[0].get()));
}
