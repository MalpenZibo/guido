#![cfg(all(feature = "testing", feature = "appearance"))]
//! The desktop's appearance preference, read from a Settings portal: a fake
//! one, served on the other end of a socketpair.

use std::cell::Cell;
use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use guido::prelude::*;
use guido::testing::Headless;
use zbus::object_server::SignalEmitter;
use zbus::{Connection, OwnedVariant, Variant, interface};

const PATH: &str = "/org/freedesktop/portal/desktop";
const NAMESPACE: &str = "org.freedesktop.appearance";

/// The portal: what `ReadAll` answers, and nothing else.
struct Settings {
    appearance: HashMap<String, OwnedVariant>,
    /// When given, `ReadAll` answers only once this is notified.
    held: Option<Arc<tokio::sync::Notify>>,
}

#[interface(name = "org.freedesktop.portal.Settings")]
impl Settings {
    async fn read_all(
        &self,
        _namespaces: Vec<String>,
    ) -> HashMap<String, HashMap<String, OwnedVariant>> {
        if let Some(held) = &self.held {
            held.notified().await;
        }
        let copy = self
            .appearance
            .iter()
            .map(|(k, v)| (k.clone(), v.try_clone().unwrap()))
            .collect();
        HashMap::from([(NAMESPACE.to_owned(), copy)])
    }

    #[zbus(signal)]
    async fn setting_changed(
        emitter: &SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Variant<'_>,
    ) -> zbus::Result<()>;
}

/// A fake portal and the runtime that drives it.
struct Portal {
    runtime: tokio::runtime::Runtime,
    connection: Connection,
}

impl Portal {
    /// Serve `settings` to the application's listener, `app`.
    fn serve(app: &mut Headless, settings: Settings) -> Self {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let built = runtime.spawn(
            zbus::connection::Builder::unix_stream(ours)
                .server(zbus::Guid::generate())
                .p2p()
                .serve_at(PATH, settings)
                .build(),
        );
        app.appearance_portal(theirs);
        let connection = runtime.block_on(built).unwrap().unwrap();
        Self {
            runtime,
            connection,
        }
    }

    fn change(&self, namespace: &str, key: &str, value: Variant<'_>) {
        let emitter = SignalEmitter::new(&self.connection, PATH).unwrap();
        self.runtime
            .block_on(Settings::setting_changed(&emitter, namespace, key, value))
            .unwrap();
    }
}

fn settings(values: &[(&str, Variant<'static>)]) -> Settings {
    Settings {
        appearance: values
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OwnedVariant::try_from(v.clone()).unwrap()))
            .collect(),
        held: None,
    }
}

/// Step the loop until `appearance()` reads `until`.
fn wait_for(app: &mut Headless, until: impl Fn(&Appearance) -> bool) -> Appearance {
    let appearance = appearance();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.step();
        let now = appearance.get_untracked();
        if until(&now) {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "appearance never got there: {now:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// How many times an effect that reads `appearance()` has run, counted from
/// a frame after it was made.
fn count_runs(app: &mut Headless) -> Rc<Cell<u32>> {
    let runs = Rc::new(Cell::new(0));
    let counted = runs.clone();
    create_effect(move || {
        let _ = appearance().get();
        counted.set(counted.get() + 1);
    });
    app.step();
    runs
}

#[test]
fn the_portal_answers_and_then_says_what_changed() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    let portal = Portal::serve(
        &mut app,
        settings(&[
            ("color-scheme", Variant::U32(1)),
            ("accent-color", Variant::from((0.25f64, 0.5f64, 1.0f64))),
            ("contrast", Variant::U32(1)),
        ]),
    );
    assert_eq!(
        appearance().get_untracked(),
        Appearance::default(),
        "read on the service runtime, so nothing is there before the loop takes its write"
    );

    let read = wait_for(&mut app, |a| *a != Appearance::default());
    assert_eq!(
        read,
        Appearance {
            color_scheme: ColorScheme::Dark,
            accent_color: Some(Color::rgb(0.25, 0.5, 1.0)),
            contrast: Contrast::High,
            reduced_motion: false,
        }
    );

    let runs = count_runs(&mut app);
    let before = runs.get();

    portal.change(NAMESPACE, "color-scheme", Variant::U32(2));
    let read = wait_for(&mut app, |a| a.color_scheme != ColorScheme::Dark);
    assert_eq!(read.color_scheme, ColorScheme::Light);
    assert_eq!(read.accent_color, Some(Color::rgb(0.25, 0.5, 1.0)));
    assert_eq!(runs.get(), before + 1, "one change, one run");

    // Another namespace says nothing about this one. Then a change that does,
    // so there is something to wait for: had the first been taken, the
    // effect would have run twice.
    portal.change(
        "org.gnome.desktop.interface",
        "color-scheme",
        Variant::U32(1),
    );
    portal.change(NAMESPACE, "reduced-motion", Variant::U32(1));
    let read = wait_for(&mut app, |a| a.reduced_motion);
    assert_eq!(read.color_scheme, ColorScheme::Light);
    assert_eq!(
        runs.get(),
        before + 2,
        "the other namespace changed nothing"
    );
}

#[test]
fn a_headless_app_does_not_ask_the_desktop() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    assert_eq!(appearance().get_untracked(), Appearance::default());
    // Had that read started the session's listener, this would panic: the
    // portal is refused once one is listening.
    let _portal = Portal::serve(&mut app, settings(&[("color-scheme", Variant::U32(1))]));
    wait_for(&mut app, |a| a.color_scheme == ColorScheme::Dark);
}

#[test]
fn a_test_says_what_the_desktop_prefers() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    app.set_appearance(Appearance {
        color_scheme: ColorScheme::Dark,
        ..Appearance::default()
    });
    assert_eq!(appearance().get_untracked().color_scheme, ColorScheme::Dark);

    let runs = count_runs(&mut app);
    let before = runs.get();

    app.set_appearance(Appearance {
        color_scheme: ColorScheme::Light,
        ..Appearance::default()
    });
    app.step();
    assert_eq!(
        appearance().get_untracked().color_scheme,
        ColorScheme::Light
    );
    assert_eq!(runs.get(), before + 1, "one change, one run");
}

#[test]
fn the_first_answer_is_there_before_the_first_frame() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    let _portal = Portal::serve(&mut app, settings(&[("color-scheme", Variant::U32(1))]));
    app.wait_for_appearance(Duration::from_secs(5));
    assert_eq!(
        appearance().get_untracked().color_scheme,
        ColorScheme::Dark,
        "the signal agrees before the loop has stepped"
    );
}

#[test]
fn a_portal_that_does_not_answer_in_time_is_read_later() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    let held = Arc::new(tokio::sync::Notify::new());
    let _portal = Portal::serve(
        &mut app,
        Settings {
            held: Some(held.clone()),
            ..settings(&[("color-scheme", Variant::U32(1))])
        },
    );
    let started = Instant::now();
    app.wait_for_appearance(Duration::from_millis(100));
    let read = appearance().get_untracked();
    assert!(started.elapsed() >= Duration::from_millis(100), "it waited");
    assert_eq!(read, Appearance::default());

    held.notify_one();
    wait_for(&mut app, |a| a.color_scheme == ColorScheme::Dark);
}

#[test]
fn a_connection_that_fails_is_not_waited_for() {
    let Some(mut app) = Headless::new_or_skip() else {
        return;
    };
    let (ours, theirs) = UnixStream::pair().unwrap();
    drop(ours);
    app.appearance_portal(theirs);
    let started = Instant::now();
    app.wait_for_appearance(Duration::from_secs(5));
    let read = appearance().get_untracked();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "waited {:?} for a connection that had already failed",
        started.elapsed()
    );
    assert_eq!(read, Appearance::default());
}
