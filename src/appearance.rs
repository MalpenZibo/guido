//! The desktop's appearance preference, exposed reactively.
//!
//! Whether the user asked for a dark or a light desktop, the accent colour they
//! picked, a higher contrast, less motion: facts about the system, read from
//! the XDG Settings portal and reported as they are. What an application does
//! with them is its own — guido ships no palette to switch.

use crate::app_state::with_app_state;
use crate::reactive::{GlobalSignal, Signal};
use crate::widgets::Color;

/// Which scheme the desktop prefers, as `color-scheme` says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorScheme {
    /// The user expressed none, or there is nobody to ask.
    #[default]
    NoPreference,
    /// Prefer a dark appearance.
    Dark,
    /// Prefer a light appearance.
    Light,
}

/// The contrast the desktop prefers, as `contrast` says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Contrast {
    /// Normal contrast, or no preference expressed.
    #[default]
    NoPreference,
    /// Prefer higher contrast.
    High,
}

/// The desktop's appearance preference, as [`appearance`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Appearance {
    /// Dark, light or neither.
    pub color_scheme: ColorScheme,
    /// The accent colour the user picked. `None` when none is set, or the one
    /// set is outside sRGB.
    pub accent_color: Option<Color>,
    /// Normal or higher contrast.
    pub contrast: Contrast,
    /// Whether the user asked for less motion.
    pub reduced_motion: bool,
}

static APPEARANCE: GlobalSignal<Appearance> = GlobalSignal::new(Appearance::default);

/// Where an `App` stands with the desktop portal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Listener {
    /// No desktop to ask: a headless app, or a test with no app at all,
    /// which answers from what its test says rather than from whoever's
    /// desktop it runs on.
    #[default]
    Off,
    /// A running `App`, whose first read of [`appearance`] starts listening.
    Armed,
    /// Listening, to the session bus or to the peer a test gave.
    #[cfg_attr(not(feature = "appearance"), allow(dead_code))]
    Started,
}

/// Let the first read of [`appearance`] ask the desktop: called by `App::run`,
/// which is the one that has a desktop to ask.
pub(crate) fn arm() {
    with_app_state(|app| app.appearance_listener.set(Listener::Armed));
}

/// Set the appearance an `App` reports, as the portal would.
#[cfg(feature = "testing")]
pub(crate) fn set_appearance(appearance: Appearance) {
    APPEARANCE.get().set(appearance);
}

/// The desktop's appearance preference, updated when the user changes it.
///
/// Read from the `org.freedesktop.appearance` settings of the XDG desktop
/// portal, which every Linux desktop that has a dark mode answers through.
/// [`Appearance::default`] until the portal has answered, and for good where
/// there is no session bus, no portal, or no portal backend for a setting —
/// or when guido is built without the `appearance` feature.
///
/// Only a running `App` asks the desktop. A `testing::Headless` one reads the
/// default until its test says otherwise with `Headless::set_appearance`, so
/// a headless render is the same on every machine.
///
/// The first call in a running `App` starts listening; one that never asks never
/// opens a D-Bus connection. A palette that follows the system is a memo over
/// this:
///
/// ```no_run
/// use guido::prelude::*;
///
/// let background = create_memo(|| match appearance().get().color_scheme {
///     ColorScheme::Dark => Color::rgb(0.1, 0.1, 0.12),
///     ColorScheme::Light | ColorScheme::NoPreference => Color::rgb(0.95, 0.95, 0.97),
/// });
/// # let _ = background;
/// ```
pub fn appearance() -> Signal<Appearance> {
    let signal = APPEARANCE.get();
    #[cfg(feature = "appearance")]
    if portal::start() {
        portal::listen(zbus::connection::Builder::session().build());
    }
    signal.read_only()
}

#[cfg(feature = "appearance")]
pub(crate) mod portal {
    use futures_util::StreamExt;
    use rustc_hash::FxHashMap;
    use zbus::{OwnedVariant, Variant};

    use super::with_app_state;
    use super::{Appearance, ColorScheme, Contrast, Listener};
    use crate::reactive::owner::with_root_owner;
    use crate::reactive::{WriteSignal, create_task};
    use crate::widgets::Color;
    use std::future::Future;

    const NAMESPACE: &str = "org.freedesktop.appearance";

    /// Whether the session's listener is to start now: the first ask, in a
    /// running `App`.
    pub(crate) fn start() -> bool {
        with_app_state(|app| {
            let armed = app.appearance_listener.get() == Listener::Armed;
            if armed {
                app.appearance_listener.set(Listener::Started);
            }
            armed
        })
    }

    /// Whether a test's peer may be listened to: nothing is listening yet.
    #[cfg(feature = "testing")]
    pub(crate) fn start_peer() -> bool {
        with_app_state(|app| {
            app.appearance_listener.replace(Listener::Started) != Listener::Started
        })
    }

    /// Listen to the portal on the connection `connect` makes, for as long as
    /// the application runs.
    pub(crate) fn listen(
        connect: impl Future<Output = zbus::Result<zbus::Connection>> + Send + 'static,
    ) {
        let write = super::APPEARANCE.get().writer();
        // The root's, not the caller's: a widget that asks first would
        // otherwise take the listener with it when it goes.
        with_root_owner(|| {
            create_task(move |_| async move {
                if let Err(e) = run(connect, write).await {
                    log::info!("no appearance preference from the desktop portal: {e}");
                }
            })
        });
    }

    async fn run(
        connect: impl Future<Output = zbus::Result<zbus::Connection>>,
        write: WriteSignal<Appearance>,
    ) -> zbus::Result<()> {
        let connection = connect.await?;
        let settings = zbus::Proxy::new(
            &connection,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
        )
        .await?;
        // Subscribed before the read, so a change between the two is not lost.
        let mut changes = settings
            .receive_signal_with_args("SettingChanged", &[(0, NAMESPACE)])
            .await?;
        // `ReadAll` rather than `ReadOne`, which only version 2 has.
        let all: FxHashMap<String, FxHashMap<String, OwnedVariant>> =
            settings.call("ReadAll", &(vec![NAMESPACE],)).await?;
        let mut appearance = Appearance::default();
        for (key, value) in all.get(NAMESPACE).into_iter().flatten() {
            decode(&mut appearance, key, value);
        }
        write.set(appearance);
        while let Some(message) = changes.next().await {
            let body = message.body();
            let Ok((_, key, value)) = body.deserialize::<(&str, &str, Variant<'_>)>() else {
                continue;
            };
            decode(&mut appearance, key, &value);
            // A write that changes nothing notifies nobody.
            write.set(appearance);
        }
        log::info!("the desktop portal went away; appearance stays as last read");
        Ok(())
    }

    /// Set what `key` says on `appearance`, as the portal's specification
    /// reads it.
    ///
    /// An unknown value reads as no preference, and so does one of the wrong
    /// type. A key this does not know is ignored.
    pub(crate) fn decode(appearance: &mut Appearance, key: &str, value: &Variant<'_>) {
        let value = innermost(value);
        let number = match value {
            Variant::U32(n) => Some(*n),
            _ => None,
        };
        match key {
            "color-scheme" => {
                appearance.color_scheme = match number {
                    Some(1) => ColorScheme::Dark,
                    Some(2) => ColorScheme::Light,
                    _ => ColorScheme::NoPreference,
                }
            }
            "accent-color" => appearance.accent_color = accent(value),
            "contrast" => {
                appearance.contrast = match number {
                    Some(1) => Contrast::High,
                    _ => Contrast::NoPreference,
                }
            }
            "reduced-motion" => appearance.reduced_motion = number == Some(1),
            _ => {}
        }
    }

    /// The value inside however many variants wrap it: the deprecated `Read`
    /// wraps one more than it meant to, and a portal may forward that.
    fn innermost<'v>(mut value: &'v Variant<'v>) -> &'v Variant<'v> {
        while let Variant::Variant(inner) = value {
            value = inner;
        }
        value
    }

    /// An sRGB triple, each component in [0,1]; anything else is unset.
    fn accent(value: &Variant<'_>) -> Option<Color> {
        let Variant::Structure(rgb) = value else {
            return None;
        };
        let [Variant::F64(r), Variant::F64(g), Variant::F64(b)] = rgb.fields() else {
            return None;
        };
        [r, g, b]
            .iter()
            .all(|c| (0.0..=1.0).contains(*c))
            .then(|| Color::rgb(*r as f32, *g as f32, *b as f32))
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use zbus::Structure;

        #[test]
        fn an_armed_app_starts_listening_once() {
            assert!(!start(), "nothing has armed it");
            crate::appearance::arm();
            assert!(start());
            assert!(!start(), "it is listening already");
            crate::app_state::reset();
        }

        fn decoded(key: &str, value: Variant<'_>) -> Appearance {
            let mut appearance = Appearance::default();
            decode(&mut appearance, key, &value);
            appearance
        }

        fn rgb(r: f64, g: f64, b: f64) -> Variant<'static> {
            Variant::Structure(Structure::from((r, g, b)))
        }

        #[test]
        fn the_specified_values_read_as_specified() {
            assert_eq!(
                decoded("color-scheme", Variant::U32(1)).color_scheme,
                ColorScheme::Dark
            );
            assert_eq!(
                decoded("color-scheme", Variant::U32(2)).color_scheme,
                ColorScheme::Light
            );
            assert_eq!(
                decoded("contrast", Variant::U32(1)).contrast,
                Contrast::High
            );
            assert!(decoded("reduced-motion", Variant::U32(1)).reduced_motion);
            assert_eq!(
                decoded("accent-color", rgb(0.25, 0.5, 1.0)).accent_color,
                Some(Color::rgb(0.25, 0.5, 1.0))
            );
        }

        #[test]
        fn an_unknown_value_reads_as_no_preference() {
            let mut appearance = Appearance {
                color_scheme: ColorScheme::Dark,
                ..Appearance::default()
            };
            decode(&mut appearance, "color-scheme", &Variant::U32(7));
            assert_eq!(appearance.color_scheme, ColorScheme::NoPreference);
            assert_eq!(
                decoded("contrast", Variant::U32(9)).contrast,
                Contrast::NoPreference
            );
            assert!(!decoded("reduced-motion", Variant::U32(2)).reduced_motion);
        }

        #[test]
        fn an_accent_outside_srgb_is_unset() {
            assert_eq!(
                decoded("accent-color", rgb(1.5, 0.0, 0.0)).accent_color,
                None
            );
            assert_eq!(
                decoded("accent-color", rgb(f64::NAN, 0.0, 0.0)).accent_color,
                None
            );
            assert_eq!(
                decoded("accent-color", rgb(-0.1, 0.0, 0.0)).accent_color,
                None
            );
        }

        #[test]
        fn a_value_of_the_wrong_type_reads_as_the_default() {
            assert_eq!(
                decoded("color-scheme", Variant::from("dark")),
                Appearance::default()
            );
            assert_eq!(decoded("contrast", Variant::I32(1)), Appearance::default());
            assert_eq!(
                decoded("accent-color", Variant::U32(1)),
                Appearance::default()
            );
            assert_eq!(
                decoded(
                    "accent-color",
                    Variant::Structure(Structure::from((1u32, 0u32, 0u32)))
                ),
                Appearance::default()
            );
        }

        #[test]
        fn a_value_wrapped_twice_reads_as_the_value() {
            let twice = Variant::Variant(Box::new(Variant::Variant(Box::new(Variant::U32(1)))));
            assert_eq!(
                decoded("color-scheme", twice).color_scheme,
                ColorScheme::Dark
            );
        }

        #[test]
        fn a_key_it_does_not_know_changes_nothing() {
            let mut appearance = Appearance::default();
            decode(&mut appearance, "button-placement", &Variant::U32(1));
            assert_eq!(appearance, Appearance::default());
        }
    }
}
