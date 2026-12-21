# CNC Controller

A modern replacement for Mach3, written in Rust. The first target machine is the Shariff DMC2, running on its stock USB motion board.

## Status

The app drives the DMC2's stock BlueSkyT USB board directly, using a protocol mapped from the Mach3 plugin and from USB captures (see `docs/dmc2-protocol`). The driver matches Mach3's frames byte for byte in tests and has jogged the real machine. A built-in simulator is available with `--sim`.

| Part | State |
| --- | --- |
| G-code interpreter (Mach3 dialect) | Done: G0–G3, R and IJK arcs, helix, G4, G10 L1/L2/L10/L20, G17–19, G20/21, G28/G30, G31/G38.2, G40/G41/G42 cutter compensation, G43/G49, G53, G54–G59, G73/G81/G82/G83/G84/G85/G89, G90/91, G90.1/91.1, G92, G93/94, G98/99, M0–M9, M30, M98/M99 subprograms, user M-code macros, `#` parameters, `[ ]` expressions |
| Motion planner | Done: 4 ms step segments, per-axis velocity and acceleration limits, exact stop (Mach3 "CV off") or blended corners, feed hold, feed and rapid override |
| Controller | Done: homing (seek, back off, clear), jog, MDI, program run, G31 probing, guided tool change (raises Z, moves the bed back, shows the next tool, measures it on the tool setter (three slow touches, median; a glitch filter on the probe input) and goes back; needs the machine homed; flood coolant washes the setter for a cutter's fast touch, off for the slow ones and after the change), spindle and coolant (never coolant or spindle with a touch probe in, `probing.probe_tools`), E-stop input |
| Probing | Done: tool touch-off on the tool setter, Z surface, X/Y edges, outside corners, bore and boss centres (two-pass, guarded moves, auto zero) |
| Settings | Done: tool table, work offsets and settings saved between runs; Mach3 profile import |
| CAM link | Done: CAD/CAM apps can send programs and tools to rcnc on `127.0.0.1:7350`; opened files reload when they change |
| Simulator | Done: behaves like the stock board (4 ms queue, single-axis moves that stop on an input, home switches, probe plate and block) |
| Desktop UI (egui) | Done: DRO, jog, toolpath preview, program listing, cycle controls, overrides, MDI, tool/offset/probe/settings tabs |
| DMC2 stock board driver | Done: tested against captured frames; jogs the real machine |

## Files

Settings (`machine.json`), the tool table and work offsets (`state.json`) live in `%APPDATA%\rcnc` on Windows (`~/.config/rcnc` elsewhere) and are saved as they change. The simulator (`--sim`) keeps its own in a `sim` folder there. Put macros there as `macros/M<n>.nc`: plain G-code run in place of `M<n>`, with P and Q in `#1` and `#2`.

## CAM link

rcnc listens on `127.0.0.1:7350` for programs from a CAD/CAM app:

- `POST /program` with JSON `{"name": "part.nc", "gcode": "...", "tools": [{"number": 1, "diameter": 6, "description": "6 mm flat"}], "setup_sheet": "<!doctype html>..."}` loads the program and sets those tools' diameters and descriptions (measured lengths are kept). The optional `setup_sheet` is shown with the program. It's refused while the machine runs.
- `GET /status` returns `{"app": "rcnc", "mode": "Idle", "program": "part.nc"}`.

cad-rust-app's **Send to rcnc** button uses this, with its rcnc (Mach3-dialect) post.

## Operations: start partway

The Program page lists the loaded program's **operations**: each one's name, tool, lines and estimated time, with the running op highlighted. rCAD files are split at their `(<name> - <kind>)` comments, each op taking in the station switch or pause just before it (or at `(RCNC OP …)` lines, see `docs/rcad-op-marker.md`). Other files are split at their tool changes.

- **From here** starts at an op and runs to the end. **Only** runs that one op, then lifts Z to the top and turns the spindle and coolant off.
- Before anything moves, a window shows the start-up G-code rcnc wrote for that line. It changes the tool through the usual M6 routine if the wrong one is in. Then it lifts Z with `G53 G0 Z0` and starts the spindle and waits for it to spin up. Then it rapids to the op's first X/Y and comes down to the Z the program travels at. Last, it sets the program's own modes at that line: units, plane, G90/G91, feed mode and F, work offset and Z reference, tool length offset, spindle, coolant and G61/G64.
- In that window you tick the op, the tool, the work offset and the first move before **Start**. It also lists what isn't run again: Find stock and Find bores before the op are skipped, and the offsets they set are used as they are now, with the work rotation Find bores saved with them.
- The buttons are off while running or paused, disconnected, in E-stop, during a tool change, and until the machine is homed.

## Z homes on the tool setter

With a dead Z home sensor, set Z's `home_method` to `tool_setter`. **Ref All Home** then opens a dialog: with the spindle jogged up and bare (no tool, collet or nut), Y and X home on their sensors and the bare spindle nose is touched off on the tool setter, a little off its centre so the cap meets the nose's face; Z is set so that touch reads the captured `setter_home.nose_z`. The first time, Z is set by hand at a known height (**Set Z here**) and `nose_z` is captured from it. Setup, that first capture and what a homing error would shift: `docs/z-home-on-setter.md`.

## Setup sheets

The centre area switches between the toolpath and the program's **setup sheet**, an HTML page from the CAM (stock, work zero, fixtures, tools). A sheet comes with a program sent over the CAM link, or is found next to an opened file: `part.html`, `part.htm` or `part setup sheet.html` for `part.nc`. **Open sheet…** picks one by hand. The sheet reloads when its file changes.

On Windows the sheet is shown inside rcnc by WebView2, the Chromium-based engine that comes with Windows 10 and 11, with Print and Open in browser buttons. Elsewhere it opens in the browser. The web view renders in its own processes and the machine is polled on the controller thread, so a page can't hold up motion. The sheet never keeps the keyboard, so Esc, Space and the jog keys always reach rcnc; scroll it with the mouse. The sheet is hidden while the tool change window is up.

## Layout

- `crates/gcode`: parser and interpreter. Turns G-code into machine operations in machine coordinates.
- `crates/machine`: machine config, trajectory planner, `Backend` trait, simulator and controller.
- `crates/blueskyt`: driver for the DMC2's stock BlueSkyT BL-UsbMach USB board.
- `crates/app`: desktop app (eframe/egui).

## Build and run

```sh
cargo test
# Drive the DMC2 (board plugged in, Mach3 closed):
cargo run --release -p cnc-app -- examples/pocket-and-holes.nc
# Or try it without a machine:
cargo run --release -p cnc-app -- --sim examples/pocket-and-holes.nc
```

Close Mach3 first: only one program can talk to the board at a time. Keep a hand on the E-stop for first runs.

On Linux you also need the usual X11/Wayland and OpenGL libraries, such as `libxkbcommon-x11-0` and `libgl1`, plus `libudev-dev` for USB HID access.

## Keyboard

| Key | Action |
| --- | --- |
| Arrow keys | Jog X/Y |
| Page Up / Page Down | Jog Z |
| Space | Feed hold |
| Esc | Stop |
| Alt+R | Cycle start |
