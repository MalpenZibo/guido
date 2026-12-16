//! A video with its controls: play, sound, loop, and a bar to seek with.
//!
//! Run with: cargo run --example video_example --features video -- clip.mp4

use std::time::Duration;

use guido::prelude::*;

const BAR: f32 = 640.0;

#[component]
fn button(label: String, #[prop(callback)] on_click: ()) -> impl Widget {
    container()
        .padding([6.0, 14.0])
        .background(Color::rgb(0.2, 0.2, 0.26))
        .corners(8.0)
        .when_hovered(|s| s.lighter(0.1))
        .when_pressed(|s| s.ripple())
        .on_click(on_click)
        .child(text(label).color(Color::WHITE).font_size(13.0))
}

fn player(path: String) -> Container {
    let playing = create_signal(true);
    let muted = create_signal(true);
    let looped = create_signal(true);

    let clip = video(path)
        .playing(playing)
        .muted(muted)
        .looped(looped)
        .content_fit(ContentFit::Cover);
    let handle = clip.handle();
    let (state, position, duration) = (handle.state(), handle.position(), handle.duration());
    let length = move || duration.get().unwrap_or_default().as_secs_f32();

    container()
        .padding(16.0)
        .layout(Flex::column().spacing(12.0))
        .child(
            container()
                .width(BAR)
                .height(360.0)
                .background(Color::BLACK)
                .corners(16.0)
                .overflow(Overflow::Hidden)
                .child(clip),
        )
        .child(
            container()
                .width(BAR)
                .height(8.0)
                .background(Color::rgb(0.2, 0.2, 0.26))
                .corners(4.0)
                .overflow(Overflow::Hidden)
                .on_mouse_down(move |x, _| {
                    let to = (x / BAR).clamp(0.0, 1.0)
                        * duration.get_untracked().unwrap_or_default().as_secs_f32();
                    handle.seek(Duration::from_secs_f32(to));
                })
                .child(
                    container()
                        .height(8.0)
                        .width(move || BAR * position.get().as_secs_f32() / length().max(0.001))
                        .background(Color::rgb(0.4, 0.6, 1.0)),
                ),
        )
        .child(
            container()
                .layout(
                    Flex::row()
                        .spacing(8.0)
                        .cross_alignment(CrossAlignment::Center),
                )
                .child(
                    button()
                        .label(move || if playing.get() { "Pause" } else { "Play" }.to_string())
                        .on_click(move || playing.update(|p| *p = !*p)),
                )
                .child(
                    button()
                        .label(move || if muted.get() { "Unmute" } else { "Mute" }.to_string())
                        .on_click(move || muted.update(|m| *m = !*m)),
                )
                .child(
                    button()
                        .label(move || if looped.get() { "Looped" } else { "Once" }.to_string())
                        .on_click(move || looped.update(|l| *l = !*l)),
                )
                .child(
                    text(move || {
                        let at = position.get().as_secs_f32();
                        format!("{:?}  {at:.1} / {:.1}", state.get(), length())
                    })
                    .color(Color::rgb(0.7, 0.7, 0.75))
                    .font_size(13.0),
                ),
        )
}

fn main() {
    env_logger::init();
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: video_example <file>");
        return;
    };
    App::new().run(|app| {
        app.add_surface(
            SurfaceConfig::new()
                .width(content())
                .height(content())
                .background_color(Color::rgb(0.1, 0.1, 0.14)),
            move || player(path),
        );
    });
}
