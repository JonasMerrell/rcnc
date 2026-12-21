# DMC2 Z home sensor: outside bracket (rev A, 2026-12-20)

The Z home sensor inside the Z assembly is dead and hard to reach. This replaces it with a new M8 inductive
sensor on a printed PET-CF bracket on the **outside right edge of the Z saddle**. The Z saddle is the X-carriage
plate that carries the Z blocks, so it moves only in X. The sensor looks sideways (−X) at a small steel target
on the right edge of the moving Z plate. The target passes in front of the sensor face with a ~1 mm gap, so
overtravel can never hit the sensor.

**Status: designed, not printed and not fitted.** The saddle and Z plate dimensions come from the rCAD machine
model (`~/.config/cad-rust-app/machines/DMC2.json`). That model is Jonas's simplified kit STEP plus estimates, so
the mounting holes are placeholders until the measurements in [What to measure](#what-to-measure-before-printing)
are back.

![overview](renders/fit-iso-front-right.png)

| | |
|---|---|
| ![front right](renders/closeup-front-right.png) | ![back right](renders/closeup-back-right.png) |
| ![top](renders/closeup-top.png) | ![print orientation](renders/print-orientation.png) |

Colours: bracket is dark grey, sensor is brass, target is red. Blue screws are mounting option A and green
screws are option B.

## Files

| File | What |
|---|---|
| `z-home-sensor-bracket-PRINT.stl` / `.step` | The bracket in print orientation (outer face on the bed). Slice this one. |
| `z-home-sensor-bracket-machine-coords.step` | The same bracket placed in DMC2 machine-model coordinates, for CAD and crash checks. |
| `renders/` | The renders above. |
| `check/sweep.py`, `check/sweep-final.out` | Crash sweep against `DMC2.json` (see [Clearances](#clearances-machine-model-check)). |
| rCAD doc | Server project **"Z home sensor"** (`Z home sensor/Z home sensor.json`). Studios: *Bracket* (design, machine coordinates), *Print layout*, *Fit check* (bracket, sensor, nuts, target and screws with the machine parts). The *Close-up* assembly is used for the renders. |

## Two ways to bolt it on (one part does both)

The bracket wraps the saddle's right rear corner. Its **side plate** sits on the saddle's right edge face
(x = 67.5 in the model, the 25 mm-thick edge). Its **back lip** sits on the saddle's back face (y = −187.1).
Use either set of screws:

- **A, side screws (blue):** 2 × M5 × 20 SHCS into the saddle's right edge, 34 mm apart vertically, centred in
  the 25 mm plate thickness. Use existing tapped holes there if there are any. Otherwise this means drilling
  and tapping 2 × M5 (Ø4.2, 12 deep) in the exposed edge. That's easy to reach, but they are new holes.
- **B, Z-block screws (green), no new holes:** the upper right Z block (HGH15CA) is screwed on from the back of
  the saddle. Its two outer M4 screws pass through the bracket's back lip, so they need to be **5 mm longer**
  than the screws there now. Change them one at a time so the block never moves. The lip holes are modelled at
  the standard HGH15CA hole pattern (26 × 26), estimated at x 63.5, z 318.5 / 344.5 in the model. **This
  option needs the real positions.**

Recommendation: **B** if the block screw heads really are on the back of the saddle and an Allen key fits in
the ~28 mm gap to the gantry. Otherwise **A**. Either way the bracket is clamped flat against the saddle with a
short overhang. The sensor sits 50 mm in front of the side plate, in the plane of a 10 mm-thick wall. In the
trip direction (Z) that is in-plane bending, so it is very stiff (~5000 N/mm estimated). A 1 N tug on the
cable moves the trip point by well under 1 µm.

### Other concepts considered

- **Sensor riding on the head** (bracket on the spindle clamp, steel strip on the saddle): rejected. The
  sensor cable would flex 138 mm every Z move, the sensor would sit in the coolant spray, and it would still
  need a fixing on the saddle.
- **Axial sensor** (target driving straight at the sensor face): rejected. A missed trip would crash the
  head into the sensor. Side-on, overtravel just slides past.
- **Bottom end of the Z rail as the target** (the rail is steel, and its end passes the lower Z block near
  the top of travel): would need no target at all, but the logic is inverted (input on everywhere except at
  home) and it sits under the lower block where chips collect. Kept as a fallback idea.

## Hardware

| Qty | Part | Notes |
|---|---|---|
| 1 | **LJ8A3-2-Z/BX** inductive proximity sensor | M8×1, flush, Sn 2 mm, **NPN NO**, 6–36 V DC, 3 wires. Comes with 2 × M8 thin nuts (13 AF × 4). Same type as the dead one. |
| 2 | M8 flat washer (DIN 125, Ø16) | One under each jam nut, so the nuts bear on the print without digging in. |
| 1 | Target, choose one: **(a) no drilling:** mild-steel square 12 × 12 × 1.5–3 mm, epoxied (JB-Weld or 2-part epoxy) to the Z plate's right edge. **(b)** ISO 7380 M5 × 8 button head, **plain or black-oxide steel, not stainless**, in a new M5 hole in that edge. | The target must be steel: aluminium and stainless shorten the sensing distance. A square with a horizontal top edge gives the crispest trip. It must be ≥ 10 mm tall (see [Setting the trip height](#setting-the-trip-height)). |
| 2 | Option A: M5 × 20 ISO 4762 + M5 washers | Only for option A. |
| 2 | Option B: M4 ISO 4762, existing length + 5 mm | Only for option B. |
| 2–3 | Cable ties 2.5–3.6 mm | Strain relief: the bracket has two 2.6 × 5.2 slots beside the sensor. |

## Printing (SimpleCore, PET-CF)

- Print `z-home-sensor-bracket-PRINT.stl` as it comes: **outer face down, no supports**. rCAD printability
  check: no overhang beyond 45° and no wall under 0.8 mm. The only 45° faces are the teardrop tops of the two
  M4 holes.
- Hole compensation is **in the model** (`xy_hole_compensation` stays 0), using the rack's `print_hole_comp`
  table:
  - sensor slot: 8.5 wide, for 8.3 printed
  - M5 clearance: Ø5.8
  - M4 clearance: Ø5.08 teardrop
- Use the slow small-perimeter settings and the XY scale of 0.9975 used for the rack parts.
- Test slice (not uploaded): about 34 min, 33 g PET-CF, 138 layers. Command:
  `orca-slice z-home-sensor-bracket-PRINT.stl -f "SimpleCore Fiberon PET-CF 310C 30mm3" --set wall_loops=5 --set sparse_infill_density=40% --set small_perimeter_threshold=8 --set small_perimeter_speed=40`
- Before printing, look up the PET-CF lane (`orca-slice --lanes`; it was lane 6 on 2026-12-20) and pass
  `--lane N`.
- **Nothing is printed or uploaded without Jonas's go.**

## Wiring

Same as the Y inductive sensor, on the old Z home input:

| Sensor wire | To |
|---|---|
| **Brown** | +12 V |
| **Blue** | GND (0 V of the same supply as the board's input common) |
| **Black** (NPN output) | BlueSkyT **input pin 15** (Z home) |

The sensor is **NO**: the output pulls low when the target is in front of it. rcnc's Z home is already
`Input::new(15, true)`, which is pin 15, **active_low = true** (`crates/machine/src/config.rs`, `dmc2()`), so
nothing changes in rcnc.

Cable route: the cable comes out of the sensor's rear (+X) end. Loop it back over the bracket's outer face and
zip-tie it through the two slots beside the sensor. Then run it along the bracket's top edge to the back of the
saddle, and on into the bundle that already runs from the X carriage to the frame. The sensor rides the X
carriage, so the cable flexes only with X, exactly like the old Z sensor cable. **Easiest:** cut the dead
sensor's cable where it comes out of the Z assembly and splice the new sensor onto the old run (3 wires,
solder and heat-shrink). Then nothing new runs through the cable chain.

Check before homing: rcnc → Inputs page. Move a steel screwdriver tip in front of the sensor face: *Z home*
must go active, and the sensor's LED lights.

## Setting the gap

1. Thread the sensor into the slot: inner nut and washer on the target side, outer washer and nut outside.
2. Jog Z (or move it by hand with the drives off) until the target is right in front of the sensor.
3. Screw the sensor in until its face is **1.0 mm** from the target. Use a 1 mm feeler gauge, or a 1 mm drill
   shank on its side. For an aluminium target, use 0.5–0.8 mm. Tighten the outer nut against the inner one
   while holding the sensor so it doesn't turn.
4. Jog Z through the full travel and listen and look: nothing may touch. The tightest modelled clearances are
   3.5 mm from the inner nut to the spindle clamp (clamp size estimated) and 3.75 mm from the sensor face to
   the Z plate edge.

## Setting the trip height

The trip must happen a little below the top of Z travel, where the old sensor tripped. rcnc then moves Z down
2 mm (pull-off), comes back slowly, backs off until the sensor releases, goes down 1 mm more and calls that
**Z = +8** (`home_position`).

1. **Mark the target position on the machine, not from the model.** Home Z on the tool setter (the backup
   homing the other thread is adding), then jog to about **Z = +6**. Mark the Z plate's right edge level with
   the centre of the sensor slot. Fix the target there (glue, or drill and tap M5).
   - Nominal (model): the target centre is 12 mm below the sensor axis at the model pose, so it trips ~2.7 mm
     below the top of the modelled travel.
   - The target must still cover the sensor at the very top of Z (it is ≥ 10 mm tall and the trip is less than
     3 mm below the top). Otherwise a head parked at the top would not see the target and would seek into the
     hard stop.
2. Fine height: loosen the jam nuts and slide the sensor in its slot (**±6 mm**). Then retighten.
3. Home Z with the new sensor right after a setter-based home. rcnc logs `Z homed (+x.xxx mm from the last
   home)`. Set the Z `home_position` to **8 + that number** (e.g. log −0.62 → 7.38). That makes machine Z, and
   so the rack heights, tool-change Z and travel heights, the same as before.
   - Work Z doesn't depend on this, because Z zero comes from the setter.
   - The rack (ATC) does depend on it, because its heights are machine Z.
4. Repeatability: Settings → Homing test, axis Z, 20 cycles. Aim for the Y sensor's ~5 µm std dev. Also check
   the hysteresis it reports: it must stay well under the 2 mm pull-off. LJ8A3-2 hysteresis is ~0.2 mm.
5. If Z is already above the trip point when homing starts, rcnc says *"Z home switch still on after backing
   off 2 mm"*. Jog Z down ~5 mm and home again.

## Clearances (machine model check)

`check/sweep.py` moves the bracket, sensor stack and target through the machine model (`DMC2.json`, 2026-12-06,
with the rev G rack). It covers the sensor anywhere in its ±6 mm slot, and the cable boot plus a 40 × 60 × 27 mm
cable-bend allowance:

- the bracket group against every **Z-carrier** part over the full Z travel (−135.3 … +14.7)
- the target against every **X-carrier** part and the bracket group over the full Z travel
- the bracket group against every **base** part over the full X travel (−123.7 … +219.3)
- the bracket group against the **Y carrier** (table, vise, setter, rack)

Minimum distances (point-cloud check, ±0.5 mm):

| Pair | Min |
|---|---|
| target → sensor face (the working gap) | 1.0 mm (by design) |
| target → inner nut | 3.15 mm |
| inner nut → spindle clamp (**clamp size estimated**) | 3.5 mm |
| sensor → Z plate edge | 3.75 mm |
| bracket → spindle clamp | 8.5 mm |
| bracket → X rail (gantry) at full +X | 10.5 mm |
| everything else (spindle, Z motor, X motor/BK12, X limit switch, gantry face) | > 15 mm |
| lowest bracket point → highest Y-carrier part (rack cover, setter, vise) | > 200 mm (the bracket stays at saddle height) |

**Not in the model, so not checked:**

- the coolant nozzles (they're adjustable; keep the Loc-Line off the right side of the head, or check)
- the spindle cable
- the polycarbonate cover, if the machine has one
- the real clamp size and the real Z block screws

Jonas: check these by eye when fitting.
