# Z homes on the tool setter (dead Z home sensor)

The DMC2's Z home sensor (inductive, input 15) sits inside the Z assembly and is hard to replace. With
Z's home method set to **tool setter**, rcnc ignores that sensor and homes Z by touching the **bare
spindle nose** (no tool, no collet, no nut) off on the tool setter. The nose is the reference because it
never changes: no tool length or collet seating comes into it.

The aim is about **0.05 mm** repeatability. That matters mostly for the tool rack, whose heights are in
machine Z (see [What a homing error shifts](#what-a-homing-error-shifts)).

## Setting it up (machine.json)

Change this with rcnc closed. Add one key to the Z axis (the third entry of `axes`):

```json
"home_method": "tool_setter"
```

Everything else has defaults. You can also set it later on the Settings page (**Z homes: on the tool
setter**), where the offset and speeds show up too. The defaults, as a top-level `setter_home` block:

```json
"setter_home": {
  "nose_z": null,
  "offset": [0.0, 11.5],
  "search_feed": 200.0,
  "unhomed_jog": 0.15
}
```

- `nose_z`: the machine Z where the bare nose trips the setter. It is filled in by the capture below.
  Homing is refused until it is set.
- `offset`: where the nose touches, in X and Y mm from the setter's centre (see [The offset](#the-offset)).
- `search_feed`: how fast Z comes down looking for the setter, in mm/min. It is slow because Z's position
  isn't known.
- `unhomed_jog`: Z's jog speed while it isn't homed, as a share of the normal jog speed.

Older `machine.json` files without these keys load unchanged and keep homing on the sensor. In this mode:

- The Z sensor is never read, and it isn't sent to the board as a home input. A dead or stuck-on pin 15
  blocks nothing.
- The Inputs window shows it as *not used*.

## Every day: "Z sensor dead" homing

1. Reset. Jog Z up near the top, clear of the vise, the part and the rack.
   - While Z isn't homed it jogs at 15% speed and nothing stops it at the top. The log and the jog pad say
     so. Stop short of the top.
2. Make sure the spindle is bare: no tool, no collet, no nut.
   - Normally it already is, because the rack puts the tool away at the end of a program.
   - If rcnc's record says a tool is in the spindle, homing is refused. Either put it away with `T0 M6`
     (this needs the machine homed), or take it out by hand and press **The spindle is empty: I took it
     out** in the dialog (or set the spindle Empty on the Tools page).
3. Press **Ref All Home** (or Z's **Home**). The Home dialog opens.
4. Tick **jogged up clear** and **the spindle is bare**, then press **Home Y, X, then Z on the setter**.
5. rcnc then does the following:
   - homes Y, then X, on their sensors
   - moves over the setter at the offset
   - searches down at 200 mm/min, no further than the bottom of Z's travel
   - makes the usual slow setter touches
   - sets Z so that touch reads `nose_z`
   - lifts Z to the setter's travel height
   - limits the top of Z at Z+8 again (the old home position), just as after a sensor home

Homing is refused, and nothing moves, if any of these is true:

- `nose_z` isn't captured yet
- rcnc's record says a tool is in the spindle
- the setter input is already on
- the spindle or the coolant is running
- the machine isn't idle

The plain **Home** command for Z (from anywhere else) does nothing for Z and says to use the dialog.

The log records:

- where the nose touched, counted from where Z was taken to be
- `nose_z`
- how far Z's counter moved

If Z was already homed, the log also says how far off the last home was. That is a free repeatability check.

## One time: capturing `nose_z`

`nose_z` has to be measured with Z homed. With the sensor dead, the first capture borrows the empty
collet's setter touch: `tool_change.empty_touch_z`, about Z-107.4 on the DMC2. That value was calibrated
while the sensor still worked, so it carries the sensor's machine Z.

1. Put the collet nut with an **empty collet** on the spindle, as it was when `empty_touch_z` was
   calibrated. No tool.
2. Jog Z up clear. Open the Home dialog and tick *jogged up clear*. Under **Capture the bare nose's
   touch**, press **First time: home Z with the collet nut and an empty collet on**.
   - This homes Y, X, then Z on the setter's **centre**, setting Z so the empty collet's touch reads
     `empty_touch_z`.
3. Take the nut and collet off by hand. Don't E-stop or reset in between, or Z needs homing again.
4. Open the Home dialog again, tick *the spindle is bare*, and press **Capture now**.
   - The bare nose touches the setter at the offset, and rcnc keeps that Z as `nose_z`.
   - Capture refuses a touch that isn't at least 0.5 mm below `empty_touch_z` (*is a nut or collet still
     on the nose?*).
   - It also refuses a touch within 3 mm of the bottom of Z's travel.
5. Press **Capture now** 3 to 5 more times. Each line in the log gives the new value and how far it is from
   the last one (`was Z…: +0.0xx mm`).
   - They should agree to about 0.05 mm.
   - If they don't, the off-centre touch is probably tilting the setter's plunger (see below).
   - The last capture is the one kept.

After that, homing needs nothing but a bare spindle. You can capture again any time the machine is
homed, for example after the setter is moved or serviced. Capturing again makes the new `nose_z` the
reference, so do it only with a trusted Z.

Without `empty_touch_z` there is no sensor-era Z to borrow. A typed-in `nose_z` (for example,
`empty_touch_z` minus how far the nut stands below the nose face) is only as good as that measurement,
and every machine-Z value below moves with its error.

## The offset

The spindle is ER20. Its taper mouth is roughly Ø21 at the face and the nut thread is M25x1.5, so the
flat face is only a narrow ring, about r 10.5 to r 12.5. The setter's cap is about Ø10 (Mach3's
ToolSetterDiameter). Centred under the nose, the cap would go up into the taper. Off-centre by the
offset, it touches the face instead.

**Choosing the radius.** These are **not measured**: the repo only has photo and CAD estimates (Ø22–23
nose). Measure two things with calipers:

- the taper mouth's diameter at the face, `D_mouth`
- the face's outer diameter, `D_face`: where the thread or its chamfer starts

Put the cap's centre on the middle of the ring: radius = (`D_mouth` + `D_face`) / 4. Then the contact
strip runs through the cap's middle, and the cap's edge (radius 5) is nowhere near fitting inside the
mouth. With Ø21 and Ø25 that is 11.5, the default.

**Choosing the direction.** Use `+Y` (`[0, 11.5]`):

- The setter is at X-5, only 3 mm from X's home end (X-8). There is no room for a `-X` offset.
- The rack stands along the front edge, roughly in line with the setter. An X offset would move the nose
  toward a pocket.
- `+Y` moves away from the front edge, past the pockets' sides.

rcnc refuses settings whose offset brings the touch point closer to any rack pocket than the setter's
centre is. Before the first run, check by eye that nothing else (coolant nozzles, the rack cover) is near
the nose at the setter.

**Off-centre load.** The cap is pushed 11.5 mm off its axis, so the plunger can tilt or bind a little and
trip at a slightly different height. That is why the capture is repeated a few times, and why the
everyday log shows how far each re-home moved. If the spread is much over 0.05 mm, try one of these:

- a slightly different radius, still on the face ring
- a larger or flat-topped setter cap

## Z travel

The bare nose reaches lower than anything else that touches the setter:

- With the nut and an empty collet on, it touched at about Z-107.4.
- Without the nut, the nose comes down further by however far the nut stands below the nose face. This is
  not measured; expect roughly 8–15 mm, so the nose touches around Z-115 to Z-122.
- Z's travel ends at about Z-130 (`soft_min`).

What rcnc checks:

- The search counts from the top of Z (Z+8) and ends at `soft_min`, so it covers Z's whole travel and no
  more, as long as Z was jogged up near the top as asked.
- It is a probe move: it stops on the setter's input and refuses to start with that input already on.
- rcnc refuses a `nose_z` within 3 mm of `soft_min`, whether captured or typed into `machine.json`.

The first capture shows the real margin. If the touch is within a few mm of Z-130, raise the setter
(shim it) rather than run that close, then capture again.

## What a homing error shifts

These saved values are in **machine Z**. A Z home that lands off by *e* moves every one of them by *e*
relative to the machine:

- **Tool rack**: every pocket's `seat_z` and the heights worked out from it (threading on, taps, the
  release plunge), plus `clearance_z`. This is the one that matters: the target is the 0.05 mm aim above,
  well inside the pocket's sprung travel.
- `tool_change.empty_touch_z`, and so the stick-out check, and the rack's recorded setter touches
  (`atc.setter_hit`, `atc.length_ref`), which the slip check compares with.
- **Saved work offsets** stored in machine coordinates: G54–G59 Z (the vise Z0, for example).
- Fixed machine heights: `tool_change.z`, `probing.setter.travel_z`, `wash_down.z`, and `G53` moves in
  programs.

Not affected:

- **Tool lengths.** Every tool is measured on the setter at each change, and that measurement sets work Z.
- The Z references' `setter_top` values. They are heights relative to the setter.

A Z home that is consistently off would show up in two ways:

- the rack's slip check (*T… measured 0.0x mm longer than the length accepted for it*) on every tool at
  once
- the everyday log's *by the last home (… mm off)* when you re-home

## Going back to the sensor

Set Z's home method back to **on its sensor**, or remove `home_method` from `machine.json`. `nose_z`
stays where it is, ready for next time.
