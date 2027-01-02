# zestful fork of `alacritty_terminal`

## Base

Upstream `alacritty/alacritty`, tag **`alacritty_terminal_v0.26.0`** (`94e7c88`)
— the released version `zestful-terminal` depends on, not upstream `master`.

**Verified**, not assumed: `diff -rq alacritty_terminal/src` against the
crates.io `alacritty_terminal-0.26.0` source is empty. The fork base is
byte-identical to what the workspace was already building.

Pinned **by rev** in `[patch.crates-io]`, never by branch.

**This file said the delta was one file until 2026-10-13.** It is seven.
`term/mod.rs` is the largest piece and was the first, and the sentence was
never updated as the others landed. Nothing checks prose against a pin.

The branch claim was right and is kept: `zestful/apc-queue` is the integration
branch and contains every pinned revision. (An earlier draft of this correction
said otherwise, on the strength of an ancestry test run backwards --
`apc-queue` contains the pin, not the other way round.)

## Delta

Measured against the base tag at the pinned rev, not recalled:
`alacritty_terminal/src/` differs in seven files. Plus a `[patch.crates-io]`
entry in the workspace `Cargo.toml` pointing at the zestful `vte` fork.

The APC queue below is the largest piece and the reason the fork exists. The
rest, in the order they landed:

- **Primary DA answered with a parameter**, so real clients accept it.
- **Unhandled OSCs queued** for the embedder to drain, anchored at dispatch.
- **Ordered title changes** (ZT-1780) may be queued with unhandled OSCs.
  The opt-in queue retains the most recent 128 title changes. The listener
  still delivers every title change, and all unhandled OSCs stay in the
  queue in parser order. The embedder can check whether a title was lost
  before draining the batch.
- **Parser observations** (ZT-1846) let an embedder correlate decoded cell
  writes, explicit line feeds and erase-in-display operations with unhandled
  OSC dispatch and RIS. The callback is opt-in and receives only observations
  from the existing parser.
- **Growing the viewport leaves the scrollback alone.**
- **A scroll region leaves the scroll position alone.** Upstream commit
  `32edde84f`, not yet in a release this fork is based on: scrolling a region
  that does not start on the first line, or deleting lines, no longer moves
  `display_offset` past the history, which showed wrong rows or panicked when
  the screen was read. Drop it when the base includes it.
- **A child exit that arrived before anyone registered interest** is still
  delivered.
- **Windows console handoff** (`tty/windows/handoff.rs`): wrap a console
  session another host handed over.
- **`Shell::arg0`** — see below.
- **CSI 16 t answered**: `Handler::cell_size_pixels` on `Term` sends the same
  `Event::TextAreaSizeRequest` as 14 t with a formatter for
  `CSI 6 ; cell_height ; cell_width t`, so a host that answers one answers both.
  Needs the `vte` fork at a rev that dispatches 16 (2026-10-24).
- **Colour-scheme reports** (`CSI ? 996 n`, mode 2031): `Term::set_color_scheme`
  takes the embedder's light or dark. `Handler::private_device_status(996)`
  answers `CSI ? 997 ; 1 n` (dark) or `CSI ? 997 ; 2 n` (light), and nothing
  before a scheme is set. `CSI ? 2031 h/l` turns reports on and off, kept in a
  field rather than a `TermMode` flag so upstream's mode set is unchanged, and
  while it is on a change of scheme is reported unasked. DECRQM `?2031` reads
  it back, and RIS clears it. Needs the `vte` fork at a rev that dispatches
  `CSI ? Ps n` (2026-11-09, zestful-terminal ZT-1171).
- **SGR-Pixels mouse mode** (mode 1016): `CSI ? 1016 h/l` sets a field read
  by `Term::sgr_pixel_mouse`, rather than a `TermMode` flag, for the reason
  2031 is one. The embedder encodes mouse reports, as it already does for
  1000 to 1006, and in pixels while this is on. DECRQM `?1016` answers set or
  reset instead of "not recognised", which is the answer herdr probes for
  before it turns pixel mouse on. RIS clears it. vte needs no change: the
  mode arrives as `PrivateMode::Unknown(1016)` (2026-11-09, zestful-terminal
  ZT-918 item 10).

### `Shell::arg0` (2026-10-13)

`Shell` gains `arg0: Option<String>` and a `Shell::with_arg0` constructor;
`tty::unix::from_fd` calls `CommandExt::arg0` with it when it is `Some`.

**Why it cannot be done by the embedder.** A **login shell** is asked for by
the traditional dashed `argv[0]` convention -- `-zsh`, not `zsh` -- because a
login *flag* is not portable: some login shells have no `-l` at all. Upstream
`Shell`'s fields are `pub(crate)`, and `from_fd` builds the `Command`
internally and never hands it out, so `CommandExt::arg0` has nowhere to be
called from outside this crate. zestful-terminal shipped a `/bin/bash
--noprofile --norc -c "exec -a -<name> <shell>"` trampoline as the interim, and
this delta is what retires it (zestful-terminal#325).

**Windows carries the field and ignores it**, rather than being `cfg`'d out:
there is no `argv[0]` convention there -- a process receives one command line
and parses it itself -- and a `Shell` that is a different type per platform is
worse for an embedder than a field that is documented as unix-only in effect.

Pinned by `tty::unix::arg0_reaches_the_child`, which asks the child rather than
the API: `sh -c 'printf %s "$0"'` prints its own `argv[0]`. Its second half is
the control -- `Shell::new` must still deliver the program path -- so a
`with_arg0` that did nothing cannot pass.

**Upstream was not asked.** zestful-terminal#325 says "upstream first and fork
if refused"; that order was deliberately skipped (John, 2026-10-13) because the
fork already exists and already carries six other deltas. No upstream issue or
PR for `arg0` exists as of 2026-10-13 -- searched, not assumed -- so nothing is
pending and nothing retires this one.

- `pub struct ApcAnchor { point, absolute_line, display_offset }` — where an APC
  arrived in the grid.
- `Grid::scrolled_off() -> u64` and a `scrolled_off` field, counting lines ever
  scrolled off the top, less those a taller screen pulled back.
- `pub enum GraphicsEvent { Apc, ClearScreen, Reset, Resize }` — everything the
  graphics layer must know happened, **in stream order**.
- `Term::graphics_events: Vec<GraphicsEvent>`,
  `Term::take_graphics_events()`, `Term::has_graphics_events()`.
- `Handler::apc_dispatch` on `impl<T: EventListener> Handler for Term<T>`,
  capturing the anchor and pushing an `Apc` event; `clear_screen`, `reset_state`
  and `Term::resize` push theirs.

`Term::set_apc_hook` runs an embedder callback from `apc_dispatch`, after the
payload is queued (ZT-2256). A kitty placement moves the cursor, and the text
behind it in the same write must start from there, so the queue cannot wait
for another thread.

### Why one queue and not several

An image, an erase and a second image arrive in a single `read()` —
`<image> ESC[2J <image>` is ordinary output. Parallel queues drained together
would report "two images, one clear" with no way to say which image the clear
applies to, which is the only question the consumer has. Same shape as the
anchor: information that exists at one moment, discarded before anyone can use
it.

### Why the erase mode is carried

`ClearScreen` carries `ansi::ClearMode` rather than collapsing to "erased". The
graphics protocol clears images on `ED 2` and **not** on `ED 0` or `ED 1`, so a
consumer given only "the screen was erased" cannot implement that rule — and a
test of the rule could not fail. `EL`, `DCH` and `ECH` produce no event at all,
which is pinned by its own test.

It deliberately does **no interpretation** of the payload: `Term` does not know
what the kitty graphics protocol is.

### Why the anchor is captured here, and why it is absolute

The protocol places an image at the cursor position when the final chunk
arrives, and **that position does not survive the call.** Anything following the
escape in the same `read()` is parsed before the embedder regains control, so by
drain time the cursor has moved. A shell prompt printed after an image is the
ordinary case, not a corner one — measured, `"AB<APC>CDEFGH"` leaves the cursor
six columns past where the image belongs.

Following bytes can also *scroll* the grid, which makes the line stale in the
same way the column was. Two candidates were measured and rejected before
`scrolled_off`:

- **`display_offset` does not work.** `Grid::scroll_up` updates it only when the
  viewport is *not* pinned to the active area. At the live edge, where output
  normally arrives, it never moves however much scrolls past — so it would look
  correct in a test that scrolls back first and be wrong in the common case.
- **A `history_size` delta does not work either.** `history_size` is
  `total_lines - screen_lines`, so it stops growing once scrollback is full and
  then under-reports. There is a test pinning exactly this.

`scrolled_off` counts lines leaving the screen whether or not scrollback had
room to keep them, so `scrolled_off + line` is a stable coordinate. It is
exposed as an **absolute anchor rather than a counter to subtract**: the
position can only be answered correctly at dispatch, so it is answered once,
there. To locate the row later, subtract `Grid::scrolled_off()` as it is *then*.

A height change keeps that coordinate. `Grid::grow_lines` calls `scroll_up` to
undo the shift its new lines cause, which moves no text off the screen, so it is
not counted; lines it pulls back out of the history are taken off the count. A
width change that reflows text still moves rows without telling anyone.

### Three cases where an anchor does not mean what it looks like

Named because a silent limitation here is expensive, and this seam has produced
two already:

- **Alternate screen.** The alt grid keeps no history, so lines scrolling off
  are discarded rather than accumulated. The counter still advances, so anchors
  stay valid *within* a screen — but each screen has its own grid and its own
  counter, so an anchor taken on one is meaningless against the other. Track
  placements per screen.
- **`clear_scrollback`.** Rows still on screen are unaffected, since nothing
  scrolled. Rows that were in scrollback are gone and their anchors name
  nothing.
- **RIS.** Resets the grid but **not** the counter, which is never reset at all.
  Prior anchors are meaningless afterwards and must be discarded by the
  consumer; RIS clears every image anyway. Do not test `scrolled_off() == 0` to
  detect staleness — it never returns to zero. Not resetting is deliberate: a
  counter that rewound would reuse row numbers, so a stale anchor could resolve
  to a *plausible* wrong row. Never reusing a value means it resolves far
  outside the grid instead, where it is obviously invalid.

## Handed-off consoles (Windows)

`tty::windows::from_handoff(Handoff, WindowSize) -> Pty`, in the new
`tty/windows/handoff.rs`, wraps a console session that another console host
started and handed to the embedder through Windows' default-terminal handoff
(`ITerminalHandoff3::EstablishPtyHandoff`). The child is already running, so
there is no `HPCON`. What there is instead are the handles an `HPCON` wraps
(signal pipe, reference, console host process). `HandedOff` resizes by writing
the 6-byte packet `winconpty.cpp`'s `_ResizePseudoConsole` writes, and closes by
dropping them, as `ClosePseudoConsole` does without its wait. So no
`conpty.dll` is needed.

The one upstream line changed: `use conpty::Conpty as Backend` became a
two-variant `enum Backend` with `From` impls, so `Pty::new` and every existing
call site are untouched. A rebase conflicts only if upstream edits that `use`
or `Pty`'s backend field. One test pins the resize packet byte for byte.

## Why this fork exists at all

The plan originally expected `alacritty_terminal` to need **no** changes — the
zestful `vte` fork's `Handler::apc_dispatch` is defaulted, so this compiles
against it untouched. That is true for *compiling* and false for *receiving*.

The alternative was to drive `Processor::advance` against our own `Handler`
wrapper and never fork this crate. **That is not available to an embedder using
this crate's event loop.**
An embedder owns the `advance` call site only where it drives a `Processor`
itself; a terminal that uses this crate's `EventLoop` does not. Real panes go
through `EventLoop::spawn`, and the call site is inside this crate
(`alacritty_terminal/src/event_loop.rs:154`,
`state.parser.advance(&mut **terminal, ...)`) against a `Term` behind a
`FairMutex`. Wrapping would mean replacing that 486-line event loop — mio
polling, the PTY write queue, resize, shutdown, and `MAX_LOCKED_READ` lock
fairness — to save a 5-line delta. Rejected.

## Rebase costs

- **This fork is permanent.** Upstream alacritty will not take graphics
  (chrisduerr, 2026-07-07: *"Many of the usecases you've listed are things I
  **never** want to see in my terminal"*), so unlike the `vte` half there is no
  exit path even in principle. The delta is deliberately kept small enough that
  this does not matter much.
- **It is additive only.** One new private field, two new public methods, one
  new trait-method impl. No upstream behaviour is changed and no upstream line
  is deleted, so a rebase conflicts only if upstream edits `Term`'s field list
  or its `Handler` impl block near these lines.
- **It depends on the `vte` fork.** The `[patch.crates-io]` entry must be
  re-pointed whenever the `vte` fork's rev moves. That fork's `FORK_NOTES.md`
  documents its own delta and deliberate divergences.
- All **188** upstream tests pass unmodified, including the serialised ref-test
  fixtures: `scrolled_off` carries `#[serde(default)]` precisely so those
  fixtures, which predate it, still deserialise without being regenerated.

## Tests

Fourteen added in `term::tests`. One covers mode 1016: kept, read back by
DECRQM, independent of 1006, and cleared by RIS. Two cover colour-scheme reports: the 996 query
answered only once a scheme is set, and change reports gated on mode 2031,
DECRQM and RIS. One, `cell_size_pixels_is_reported_beside_the_text_area`,
records what the 16 t and 14 t formatters write for one fixed `WindowSize`
and pins the two reports. The ten APC tests cover the whole path `Processor::advance` →
forked `vte` → `Handler::apc_dispatch` → `Term`'s queue: payload delivery and
drain semantics, text around an APC landing on the grid undisturbed, `m=1`
chunked payloads queueing in order, per-image anchoring with two images in one
read, and the absolute anchor surviving both ordinary scrolling and a saturated
scrollback. The anchor tests are mutation-checked — pinning the anchor to the
origin, and stopping the counter, each turn them red.
