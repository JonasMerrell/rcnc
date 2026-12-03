# The 2026-12-03 crashes: the Intel OpenGL driver, and making a crash safe

## What happened

rcnc died twice mid-cut on 2026-12-03 (18:33:54 and 20:08:33), both times with an access violation
(`c0000005`) inside `ig9icd64.dll`, the Intel HD Graphics 530 OpenGL driver (31.0.101.2111, July 2022), at
offsets 0x33171 and 0x608273. 2026-11-25 16:31 was the same (0x333a1); 11/17 and 11/25 21:13 showed as ntdll
heap corruption with this driver loaded. rcnc drew its window with eframe's default OpenGL renderer (glow).

Both came during ordinary cutting, 1.5 and 68 minutes in. The 31 MB `edc-1.nc.cutlog.json` written 3 s
before the second is most likely a coincidence: rcnc saves the cut log every 10 s on its own thread, and rcnc
doesn't draw the cut log at all. A save 3 s before any given moment is a 1-in-3 chance.

The panic hook couldn't see a driver access violation, so nothing stopped the board and the journal has no
end.

## What the board does when rcnc dies

From `crates/blueskyt` and the Mach3 plugin notes (`docs/dmc2-protocol`): **the BlueSkyT has no host
watchdog.** The protocol has no heartbeat or timeout setting, and the Mach3 plugin itself sends an explicit
abort, all outputs off, and disconnect when its window is destroyed, which it wouldn't need to if the board
noticed on its own. (That last part is inference: nobody has watched the board after a host death with the
spindle off and a meter on the outputs.)

- **Motion:** the "≈200 queued lines" lived in rcnc's planner and died with it. The board's own queue holds
  at most 250 segments of 4 ms, about **1 s of motion**, which it plays out and then stops. So the axes
  stopped within a second, wherever that was.
- **Spindle, coolant and drive enable** stay as last set: the spindle kept turning at the last S, with the
  cutter sitting still in or at the cut, until someone pressed E-stop or rcnc came back and its connect sent
  an abort and a reset. That matches the log after the restart ("Connected… Reset: drives enabled").

## What this change does

### 1. Less for the driver to do

The toolpath preview kept its path as one egui mesh and only rebuilt it when the view changed. But egui
sends every mesh to the driver again on **every frame** (glow re-uploads its vertex and index buffers each
paint), and the window repaints 30 times a second while a program runs. Measured on edc-1.nc (46 945 lines,
100 013 moves) in a 1000 × 800 view:

| | per frame to the driver | CPU per frame (tessellation) | when the view changes |
|---|---|---|---|
| before | 218 852 vertices + 734 976 indices = **7.3 MB**, ≈ 220 MB/s at 30 Hz, for the whole run | 8-16 ms | 35 ms (mesh) |
| after | 128 vertices + 510 indices ≈ 4.6 kB, **no texture upload** | 0.4 ms | 25 ms (3.3 MB image, once) |

The path is now drawn on the CPU into an image (a small anti-aliased line rasterizer in `preview.rs`), which
goes to the driver once when the view or the path changes; every frame after that is one textured rectangle.
`cargo test -p cnc-app big_programs_draw_quickly` checks a 1M-move path sends under 2 000 vertices and no
texture bytes on a steady frame.

The window also redraws by itself 10 times a second instead of 30 when nothing moves (input still redraws at
once).

### 2. Not the Intel OpenGL driver at all

eframe can draw with wgpu. On Windows rcnc now uses **Direct3D 12** by default: Intel's Direct3D driver, a different part of the
driver package from its OpenGL ICD and far more used and tested (every game and browser on Windows uses it). wgpu is limited to the one API asked
for, never its OpenGL backend, which on Windows would be `ig9icd64.dll` again.

- `machine.json`: `"renderer": "auto"` (default: Direct3D 12 on Windows, OpenGL elsewhere), `"dx12"`,
  `"vulkan"` or `"gl"` (glow, as before). Settings → "Window drawn with", applies at the next start. A name
  rcnc doesn't know reads as `auto` (it never costs the other settings).
- `cnc-controller --renderer=gl` (or dx12, vulkan) for one start.
- If wgpu can't make a window (no adapter for the API), rcnc lets the board go and starts again with
  `--renderer=gl` by itself. It only does this before its window ever opened, so never mid-run.
- The log's first line says which: `rcnc … window drawn with dx12`.

### 3. A crash stops the machine

- **Exception filter** (`crates/app/src/crash.rs`, Windows): the process's last-chance filter, which Windows
  calls on the faulting thread before WER closes the process. It sets the controller's crash flag, waits for
  the controller thread to stop the board (abort; spindle, coolant and drives off; disconnect, as when rcnc
  quits, within a 5 ms cycle and a USB exchange), waits for the journal's `run_end` with `result: "crashed"`
  naming the module and offset (`exception 0xc0000005 (access violation) in ig9icd64.dll+0x608273`), then
  hands the exception on so WER still writes its report and dump. Until the machine is stopped it allocates
  nothing and takes no lock. It is last-chance rather than vectored on purpose: a vectored handler also sees
  exceptions that drivers catch and carry on from, and would stop the machine mid-cut for nothing. It is
  re-asserted every frame in case a DLL replaces it.
- **Crash guard** (`crates/app/src/guard.rs`): rcnc starts a second, tiny `cnc-controller --crash-guard`
  process, with a pipe. When rcnc closes properly it says `bye` (after stopping the board itself). If the pipe
  closes without it (any death: the cases the filter can't catch, like a fail-fast heap corruption
  `c0000374`, which 11/17 and 11/25 21:13 were, or a kill from Task Manager), the guard opens the board and
  sends what Mach3 sends on exit: abort, a status with reset on and every output off, disconnect. If the board
  doesn't answer that without a handshake, it connects from scratch and lets go the same way. It ends the
  run's journal as `crashed` if nothing did, and writes a line to `crash-guard.log` in the data folder. It
  isn't started with `--sim`. In Task Manager it shows as a second `cnc-controller.exe`, using no CPU.
- The panic hook now also ends the journal as `crashed` (it used to end as `quit` plus a separate `crash`
  record).

Not done, on purpose: moving the motion streaming out of the UI process. With the guard, a dead UI leaves the
board running blind for at most the ~1 s of queued motion plus the moment it takes the guard to notice, and
the filter stops it sooner. A separate motion process would be a large change for that last second.

## What only the mill PC can prove

1. **Direct3D 12 starts on the HD 530** and the log says `window drawn with dx12`. If it doesn't, rcnc falls
   back to OpenGL by itself, and the log says why.
2. **The setup sheet (WebView2) still shows over the D3D12 window.** It is a child window over the swap chain.
   If it doesn't show, set `"renderer": "gl"` and tell me.
3. **No crash over long runs on dx12.** The netdash soak (below) can't reproduce an Intel driver bug.
   Watch for a fall in the window's frame rate too.
4. **The guard's stop on the real board, with the spindle OFF:** with rcnc idle and connected, Reset done,
   spindle off, kill rcnc outright: Task Manager → Details, right-click the `cnc-controller.exe` using tens of
   MB or more (the guard uses a few MB) → End task, or `taskkill /F /PID <pid>`. (Closing the window, or End task
   on the Processes tab, is a normal close and the guard rightly does nothing.) The drives should lose enable
   (holding torque goes) and `crash-guard.log` should say `the guard stopped the board`; that also shows
   whether the board answers without a new handshake. Jonas only, at the machine; never mid-cut.
5. **The filter on a real access violation.** No safe way to cause one on purpose on the mill. The next
   driver crash, if any, should leave a `run_end` `crashed` naming the module, and the spindle off.

## What the netdash soak showed (and didn't)

On netdash under Xvfb with Mesa (software OpenGL, llvmpipe), edc-1.nc with its probing, tool changes and M0s
taken out, `--sim`, release builds of `dcd74c7` (what the mill runs) and this branch side by side:

- Both cut for 336 s and then stopped on the same sim alarm at the same line (my soak's work offset sent X
  past the sim's travel: not rcnc). Neither crashed. Memory: this branch 212 → 215 MB over 10 min, the old
  build 236 → 255 MB.
- CPU under llvmpipe: 281 % of a core against 318 %. Software OpenGL redraws the whole window on the CPU, so
  this barely shows the per-frame upload; the measurement that does is the one above (7.3 MB → 4.6 kB a
  frame).
- `--renderer=dx12` on Linux (no Direct3D): wgpu failed to make a surface and rcnc restarted itself with
  `--renderer=gl`, as it would on a PC without D3D12. `--renderer=vulkan` drew the window and the path.
- **Not reproduced: the crash itself.** It is a bug in Intel's Windows OpenGL driver; Mesa is a different
  driver, so a soak here can't hit it. Whether D3D12 cures it can only be seen on the mill PC.

## Updating the Intel driver (Jonas)

The newest Intel driver for 6th-gen graphics (HD 530) is **31.0.101.2115**; the mill PC has
31.0.101.2111. Intel has moved 6th–10th gen to legacy support, so this is the last one, and I haven't found a
fix for these crashes in its notes. It's worth doing, but switching away from OpenGL (above) is the real fix.
The newer 31.0.101.2141 package is for 7th/9th gen and newer, not the HD 530.

1. Not during a job: machine off or E-stopped, rcnc closed.
2. Download "Intel® 6th-10th Gen Processor Graphics – Windows", version 31.0.101.2115, from
   <https://www.intel.com/content/www/us/en/download/762755/intel-6th-10th-gen-processor-graphics-windows.html>
   (the `.exe`).
3. Run it. If it offers **"Execute a clean installation"**, tick it. Restart when it asks.
4. Check: Device Manager → Display adapters → Intel(R) HD Graphics 530 → Properties → Driver →
   Driver Version 31.0.101.2115.
5. If the installer refuses the PC ("not validated for this computer", an OEM machine), get the 2115 `.zip`
   from the same page, unzip it, then in Device Manager use the HD 530 → Update driver → Browse my computer →
   Let me pick → Have Disk → the unzipped `Graphics` folder's `.inf`.
6. Start rcnc and check its first log line says `window drawn with dx12`.
