# Guido

A reactive Rust GUI library. wgpu for rendering, Wayland layer shell for
surfaces: status bars, panels, popups, lock screens. Everything composes from a
handful of primitives, and every property that survives to paint takes a signal
as readily as a value.

Backward compatibility is not a concern. Remove dead APIs, rename things, break
callers when it makes the library better — this is pre-1.0 and unstable on
purpose. What is not negotiable is that a change can be *verified*.

`CLAUDE.md` is a symlink to this file. Every agent reads the same contract.

## Rules

**Never commit to `main`.** Branch, open a pull request, merge it when CI is
green.

**Never rewrite a snapshot or a golden to make a test pass.** Creating one is
ordinary: a new scenario needs a first picture, and `UPDATE_GOLDEN=1` and
`UPDATE_SNAPSHOTS=1` make one for a reference that does not exist yet. They
refuse to touch a reference that does, because rewriting it turns a failing test
green without changing anything back. That takes `REBLESS_GOLDEN=1` or
`REBLESS_SNAPSHOTS=1`, a hook refuses those, and CI refuses a pull request that
rewrites a reference without the `golden-update` label. Asking for the hook to be
lifted is the wrong move — read the diff instead, it is in
`target/golden-failures/`.

**Every change names the thing that proves it.** Before writing the fix, write
the test that fails without it. A change to the renderer that no golden notices
is a change nothing is watching: the missing scenario is part of the work, not a
follow-up. If a change genuinely cannot be verified automatically, say so in the
pull request in one sentence, and say what you did by hand instead.

This rule covers *this file* and everything beside it, and `docs/`, the book and
the README as well. Documentation that names an API is followed rather than read
sceptically — so being quietly wrong costs more there than in code.
`tests/documentation_references.rs` is what keeps the prose honest, and it runs
before you stop. It reads what is written between backticks — a name has to be
one the crate has, and a path one the repository has — and skips fenced
blocks, except that a trait listed in one has to have the methods it shows; the
book's code samples — which is most of the book — are compiled by
`mdbook test` instead, and the same file checks that every fence says which of
the two it is.

**A design decision that is not obvious is researched before it is proposed.**
When a change turns on a choice with no settled answer here — where a piece of
state lives, which clock a value comes from, how a family of call sites is
spelled — find out what has already been decided, in this order: **this file and
the skills**, because a fork the rules have closed is not a fork; then the
existing code; then the protocol or the standard; then what comparable libraries
chose. winit, SDL, Chromium, Flutter and GTK have met most of these already, and
a question one of them has had open since 2019 is itself an answer about how
settled it is. The sources and the trade-offs go under **Prior art** in the
issue, or in the pull request, so the decision can be judged rather than taken
on trust. When the answer is one of the architectural cases below, this research
is what that case is made of.

Alternatives offered without it are worse than no alternatives: they look like a
choice and are a guess, and the maintainer has nothing to weigh them with.

Ordinary work is not this — a defect with one obvious fix, a widget method, a
pattern the codebase already uses. If nobody has to choose, there is nothing to
research.

**Architectural changes are agreed before they are written.** A new core type or
trait, a new cross-cutting mechanism, a new ownership or lifetime rule, a change
to how a whole family of call sites is spelled: explain the problem as it stands
in the code, the sites that have it, why the existing pieces cannot answer it,
the alternatives weighed, and a measurement wherever performance is claimed. The
decision is the maintainer's; implementation starts after they have made it.
Ordinary work is not this — fixing a bug at its definition, adding a widget
method, following a pattern that already exists.

**`cargo fmt` and `cargo clippy --all-targets --all-features -- -D warnings`
before every commit.** Clippy runs with `-D warnings` in CI, so a warning is a
build failure there.

## Commands

```bash
cargo build                        # build
cargo check                        # errors without codegen
cargo test --all-features          # everything but the pixels (see below)
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo run --example status_bar     # a real surface, on a real compositor

# Workloads that run the same way twice — by hand, on a quiet machine.
# The `renderer` skill says what repeats and what does not. The first scrolls,
# so everything under its clip moves; the second holds a clipped panel still
# while something beside it repaints, which is the case the first cannot show;
# the third scrolls a grid of small images, which neither of the others paints;
# the fourth scrolls rounded cards that clip a clipped child, the only one
# that nests one rounded clip in another; the fifth scrolls rings and line
# charts that a timer keeps moving, the only one that draws paths; the sixth
# fades cards whose label overlaps their background, the only one that draws
# a layer; the seventh scrolls nothing — a timer reorders a column of cards
# that slide to their new places, the only one whose damage is not a
# scroller's viewport.
cargo bench --bench scroll_list     --features testing,render-stats -- 5000
cargo bench --bench static_clip     --features testing,render-stats -- 400
cargo bench --bench icon_grid       --features testing,render-stats -- 1100
cargo bench --bench nested_clip     --features testing,render-stats -- 240
cargo bench --bench sparkline_ring  --features testing,render-stats -- 900
cargo bench --bench fade            --features testing,render-stats -- 12
cargo bench --bench slide_list      --features testing,render-stats -- 8

mdbook build book                  # the user documentation
mdbook serve book                  # ... with live reload

# The book's samples are compiled by rustdoc, which needs the library and a
# search path holding exactly one build of it. Unset WAYLAND_DISPLAY: `mdbook
# test` runs what it compiles, and a sample that starts an application would
# open a surface on your screen.
cargo build --all-features --target-dir target/book
env -u WAYLAND_DISPLAY mdbook test book -L "$(book/library-path.sh)"
```

`--all-features` includes `video`, which builds against GStreamer and whose
tests encode their own clips: `gstreamer`, `gst-plugins-base` and
`gst-plugins-good` on Arch, and on Debian and Ubuntu what
`.github/workflows/ci.yml` installs.

The golden images need a software rasterizer, because a golden is only
reproducible against the rasterizer it was blessed on:

```bash
export VK_ICD_FILENAMES=$(ls /usr/share/vulkan/icd.d/lvp_icd*.json | head -1)
cargo test --test golden_images
```

Install it with `vulkan-swrast` on Arch, `mesa-vulkan-drivers` on Debian and
Ubuntu. On any other adapter those tests skip themselves — a golden holds only
against the rasterizer it was blessed on — so `cargo test --all-features` is
green on a machine with a GPU, and everything that needs an adapter is run by
the job that points at lavapipe. **In that job a skip is a failure**, and it
runs the whole suite rather than the targets somebody remembered to list: two
files that need an adapter were once not on that list, and skipped green in
every run for months.

## What proves what

| A change to | is proved by |
| --- | --- |
| layout geometry, what gets drawn and where | `tests/render_snapshots.rs` — the render tree, as text |
| shaders, corners, borders, shadows, gradients, clipping, HiDPI, text | `tests/golden_images.rs` — the pixels, on lavapipe |
| the corner geometry five places each carry a copy of, because WGSL has no include, and the walk down a clip chain every shader carries beside it | `tests/shader_sdf_is_one_definition.rs` — each block, character for character, across the four shaders, that every shader calls both, and the Rust one that hit-tests against the geometry |
| the structs a shader reads that Rust declares again — the shape pipeline's instance, a clip chain's record, a path's record, the backdrop pass's and the video pass's uniforms | the unit tests beside `ShapeInstance`, `ClipRecord`, `PathRecord` and the two `Params` — the shader's offsets, computed from WGSL's layout rules, against `offset_of!` |
| the reactive system | unit tests beside the code in `src/reactive/` |
| widget behaviour and public API | integration tests in `tests/` |
| the paint cache and incremental flatten, which only exist across frames | `tests/paint_cache_across_frames.rs` — one retained root node, frame after frame |
| documented API | doc tests, and `cargo doc` with warnings denied |
| the user documentation | `mdbook build book` in CI |
| API names and file paths written in *prose* — this file, the skills, `docs/`, the book, the README | `tests/documentation_references.rs` |
| a trait's methods as the documentation lists them in a fenced block, whatever its language | `tests/documentation_references.rs` — each method shown against the trait's declaration, every required one shown, and in `docs/` every one |
| API names written in the book's *code samples* | `mdbook test` in CI — rustdoc over two fifths of the book's lines. 12% are `ignore`: `book/src/architecture/`, which describes internals, and elsewhere a sample built on the reader's own crates, a signature listing, or a line a chapter shows in order to call it wrong. Outside `book/src/architecture/` each one says which, on its first line |
| the workflow this file, `/implement` and the templates describe | `tests/agent_workflow.rs` |
| what gates a merge — the jobs a pull request has to get past | `tests/ci_gate_waits_on_every_job.rs` — every job in `.github/workflows/ci.yml` is in the `CI` job's `needs:` or on the opt-out list beside it |
| the name the `main` ruleset requires, which lives outside the repository | `.github/required-context.sh`, a step of the `check` job: it asks GitHub what the branch requires and compares. `.github/required-context.test.sh` is its table, and a read that does not happen is a notice rather than a red check |
| the version a release pull request carries — the labels merged since the last tag, raising what semver-checks found | `.github/next-version.test.sh`, a step of the `check` job: `.github/next-version.sh` over a table of labels and proposals. Publishing, the tag and the GitHub release are release-plz's, and are seen working on the first real release |
| how long a mutation shard waits for a mutant's tests — a multiple of `golden`'s own timed run of the suite, so a missed mutant reads as missed and not as a timeout | `.github/mutants-timeout.test.sh`, a step of the `check` job: `.github/mutants-timeout.sh` over a table of suite times and cargo-mutants outcomes. That the measurement reaches the shards is seen on a pull request that changes Rust |
| new ambient state — a `thread_local!`, a `static` `GlobalSignal`, or a process-wide `static` behind a lock or an atomic | `tests/ambient_state_inventory.rs`, against the **Ambient state** table in `docs/ARCHITECTURE.md` |
| a new map, set or hand-rolled hash — that it is keyed by `rustc_hash` and not by std's SipHash | `tests/hashers_are_fx.rs` — the source, read for a bare `HashMap`, `HashSet`, `DefaultHasher`, `RandomState` or `SipHasher`, against the opt-out list beside it |
| a widget that wraps another — `Box<dyn Widget>`, `OwnedWidget`, the struct `#[component]` generates — and a new `Widget` method | `tests/widget_wrappers_forward_every_method.rs` — the trait's methods, read from the source, against what each wrapper forwards |
| which widgets an event reaches — the pointer's window and record, the focus path, the key listeners | `tests/event_window.rs` and `tests/key_routing.rs` — what each route gives and keeps; `tests/event_routes.rs` — that no kind of event reaches a widget outside its route |
| the application above the compositor — a surface configuring, a frame opening, input routing, a monitor arriving or leaving, a session locking, what a surface asks for in return | `tests/headless_app.rs` — the real loop, with a recorder where the compositor is |
| a video — what its frames cost the GPU and the surface, and what plays them | `tests/video_frames.rs` and the two `a_video_*` goldens, on frames they write themselves; the unit tests in `src/video/player.rs`, on clips GStreamer encodes for them. Hardware decode, and sound against picture, by hand with `video_example` |
| a performance claim about a frame | `benches/scroll_list`, `benches/static_clip`, `benches/icon_grid`, `benches/nested_clip`, `benches/sparkline_ring`, `benches/fade` and `benches/slide_list` — one scripted gesture over six workloads and a timer over the seventh, run by hand; each one's `*_benchmark_is_repeatable.rs` test is what says their counts repeat. A change that helps one and hurts another is why there is more than one. The `renderer` skill has the rest |
| how many draw calls a frame issues, the buffers and bind groups the image and transformed-text quads make to issue them — the image atlas and its runs — and the paths it tessellates rather than draws again | `tests/draw_calls_are_counted.rs` — frames whose calls can be worked out by hand — and the `draw.*`, `quad.*` and `path.*` rows of the benchmark tables; `atlas_neighbours_do_not_bleed` in `tests/golden_images.rs` for what packing images side by side must not do to their edges |
| a claim that a frame allocates less | the heap section of those same tables. `CountingAllocator` is a `GlobalAlloc` the *binary* installs — a library may not — and `render_stats` samples it at each end of a frame; `tests/frame_allocations_are_counted.rs` says the window really is a frame's, and the repeatability tests say the figures repeat. Two windows are printed, the scripted frames' own and the whole play's: a change to how a widget is *built* lands only in the second |
| Wayland protocol behaviour: what actually goes out on the wire, and what a compositor does with it | **nothing automated.** Run an example and say what you saw in the pull request |

That last row is what is left of the hole. Until #264 it was the whole of it:
nothing could construct an application, so everything it does with what the
compositor says was watched by a person running an example. `Headless` closes
that half — it drives `iterate`, the same function `App::run` drives, against a
recorder that answers for every surface the loop holds and keeps what each was
asked.

What it cannot close is the half below it. The recorder is not a compositor: it
proves guido asks for an exclusive zone of 50, never that niri does the right
thing with one.

It now holds as many surfaces as the loop will carry, so a second surface, and
`spawn_surface` and `close` at runtime, are watched too. So is the order the
loop tears a popup chain down in, and this one is watched all the way now: both
`Platform` implementations answer `popup_descendants_bottom_up` from one
`descendants_bottom_up`, so the recorder and the compositor are given the same
order by the same code. What `src/platform/popups.rs` still keeps to itself is
six lines saying which surfaces are popups and whose children they are.

The grab-conflict teardown is watched too, now that the recorder keeps the
`grab` flag it used to throw away: a new grab that cannot nest under the live
chain brings that chain down, and a test says in which order.

The session lock and output hotplug are watched now as well. `connect_output`
and `disconnect_output` mint ids through the same `OutputRegistry` the Wayland
handler keys by `ObjectId` and publish through the same `pub(crate)` writers —
outputs never reach `Platform`, so a recorder that writes the signal plays the
same part rather than a new one — and the recorder answers `Platform`'s four
lock methods instead of taking their defaults, with the grant said by the test
rather than by itself. So a bar spawned per monitor going when its monitor
goes, a lock covering each output exactly once, and a monitor unplugged
mid-lock being asked for nothing further (#422's spin) each have a test.

What stays out of reach is everything that needs a `WaylandState`. Every
surviving mutant in `src/platform/outputs.rs` is a method on it, and no test
can build one without a connection: what they carry is watched either side —
the id policy by the registry's unit test, the reactive list by the recorder's
— but the methods themselves belong to the row above.

## What watches the harness

Every row above is an opinion until something checks it. `cargo mutants` changes
the code in one small way and asks whether any test notices: coverage asks
whether a line ran, this asks whether it mattered.

```bash
cargo mutants -f 'src/reactive/**/*.rs' -C --lib -j 8
```

The reactive core stands at **168 caught, 84 survived — 67%** as of the run that
introduced this. The survivors are not evenly spread and the number is less
useful than the shape: the background-write queue, the whole of `clipboard`,
`cursor` and most of `focus` are unwatched, and the numeric conversions in
`into_signal` can return the wrong number without a test objecting.

Whole-crate runs take hours; a module at a time is how it is used by hand. On a
pull request CI mutates only the lines the diff touched, which asks the one
question worth asking of new code — if this were wrong, would anything have
noticed. That job builds the tests and not the sixty examples, which is what
keeps it inside the runner's disk, and the price is the doc tests: a mutant only
a doc test would have killed reports there as missed. It builds with every
feature on and lavapipe as its adapter, as the rasterizer job does, so
feature-gated code and the tests that need a GPU are watched there too, and it
is split across four runners that wait for the rasterizer job's green instead of
each running the unmutated suite again. That job reports; it does not block, until somebody decides the
ratchet is worth the friction — so it is the job the merge gate does not wait
for, and its name is on the opt-out list
`tests/ci_gate_waits_on_every_job.rs` keeps.

## Where the rest of it is

`docs/` is the developer reference — read the relevant file before a
significant change:

- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — module structure and system design
- [docs/REACTIVE.md](docs/REACTIVE.md) — signals, memos, effects, ownership
- [docs/RENDERER.md](docs/RENDERER.md) — the paint, flatten and draw pipeline
- [docs/STYLING.md](docs/STYLING.md) — colors, gradients, borders, corners, shadows
- [docs/STATE_LAYER.md](docs/STATE_LAYER.md) — hover and pressed overrides, ripples
- [docs/TRANSFORMS.md](docs/TRANSFORMS.md) — translate, rotate, scale, origins
- [docs/IMAGES.md](docs/IMAGES.md) — raster and SVG sources
- [docs/VIDEO.md](docs/VIDEO.md) — the `video` feature: the player, its frames, the pass that draws them

`book/` is the user documentation, published to the project site. Keeping it
true is part of the change that made it false — see the `book` skill.

`.claude/skills/` holds the working knowledge for each area of the codebase:
reactive, widgets, renderer, wayland, visual-verification, book. They load
themselves when the task touches them; you do not need to read them up front.

## Working on a change

1. **The specification comes first.** An issue with what was observed, what is
   expected instead, and an acceptance criterion that can be written as a test.
   `/spec` turns a rough idea into one.
2. **A worktree per change.** One issue, one branch, one pull request. Never two
   pieces of work in the same checkout.
3. **The failing test, then the fix.** In that order, so the test is known to
   test something.
4. **Clean it up before the harness runs.** `/simplify` — a built-in skill:
   reuse, simplification, efficiency and altitude, read by four agents that did
   not write the code. It applies what it finds rather than reporting it, which
   is what fixes its place: the harness has to run after it, its edits belong
   inside the commits rather than on top, and what it changed is read below like
   everything else.
5. **Run the harness**, all of it, including the goldens.
6. **Have it read by something that did not write it.** The `reviewer` subagent,
   over the committed change and before the pull request exists — its criteria
   ask about the commits, so they need the commits. Whoever wrote a change is
   the worst judge of whether it grew. One pass, and its findings say what they
   cost: **zero blocking findings is the pass**, notes are not something to
   clear. An architectural finding stops the work — that decision belongs to the
   maintainer wherever it surfaces.
7. **Open the pull request** with the template filled in: what moved, what
   proves it, what the review found, what you looked at by hand, and what is
   left undone. Whatever of that last one has to outlive the change gets an
   issue in the same act — nobody opens a merged pull request's body again, and
   a follow-up recorded only there is written down and lost in one motion.

   **What earns one is a bar, not whatever is left over.** The rule above with
   no threshold is a machine for making issues: fifteen of thirty-six open ones
   were raised by our own reviews of our own pull requests, and one of those was
   about the rule that raises them. Ask **who is worse off today, and what would
   they see** — a caller, a frame, an agent misled by a document — and the
   answer picks one of three:

   - **Nobody is.** A nit, a tidier spelling, something that would matter only
     if somebody wrote a test nobody has asked for. It is a sentence in the pull
     request body, or it is nothing. It is never an issue. If the issue you
     would write has to say *there is no failing test to write today*, it is
     this one.
   - **Somebody is, and the fix belongs under this pull request's own title.**
     Do it here, however many lines it takes. Size is not the question and never
     was — a defect at a definition you are already editing is this one.
   - **Somebody is, and it needs an acceptance criterion this change's test
     cannot state.** That is the issue: not "too big", which nobody measures,
     but separately provable.

   You have to be able to name who. "Somebody might one day want to" is the
   first case.

`/implement <issue>` does all seven.

## Commits and pull requests

Atomic commits: one focused change each, reviewable and revertible on its own.
Data structures, then rendering, then the widget API — not one commit called
"add feature".

The subject line is a sentence that says what is true now, not a category and a
summary: *"The guard belongs where the events enter, not where they land"*, not
*"fix(events): move guard"*. The body says what was wrong and why this is the
answer.

No `Co-Authored-By` trailer. No generated-with footer.
