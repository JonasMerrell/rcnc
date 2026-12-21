# Tool rack: automatic tool change by spinning the collet nut

A rack of pockets, each holding one ER20 collet nut with its collet and tool. A pocket stops the nut
turning; the spindle's own rotation unscrews the nut into the pocket (reverse) or screws the next
one on (forward). Tightening comes from the rotor's inertia, not from motor torque: the nut is
threaded on in one fast pass while the pocket's dogs hold it, and the rotor stops against the
seated nut. The sequence and its default numbers are the ones that worked on the DMC2's printed
test pocket on 2026-11-27 and 28 (test programs 7 and 10 in `~/dmc2/atc-rapid/proto/test`). No
torque was measured there, and the real rack with aluminium lock rings has not been run yet.

`M6 Tn` uses the rack when the tool in the spindle and the wanted tool both have a pocket (or the
spindle is empty). Between a rack tool and a tool with no pocket (the touch probe, usually) the change
is **part by hand, part by the rack** (below). Any other change is the guided change by hand, as before.
`M6 T0` puts the tool away and leaves the spindle empty.

## What rcnc does at a change

1. Spindle and coolant off, wait, Z up to the clearance height. Every sideways move is at that
   height with the spindle stopped. Nothing is a rapid.
2. **Drop-off**: over the old tool's pocket (X, then Y to the approach point, then in along Y, which
   opens the lid). Down until the nut is 2 mm above the lock. Reverse at the release speed, wait.
   Plunge fast (6000 mm/min) until the nut is 2 mm above the pocket floor, wait 0.4 s while it
   unscrews into the pocket, lift 15 mm still in reverse. Stop, lift clear, back out.
3. **Empty check**: at the tool setter, search down to a little below where that tool's tip touched
   when it was picked up. No touch: the spindle is empty. A touch: the tool is still there, lower
   by however far the nut unscrewed. rcnc tries the drop-off once more, that much higher, then
   stops.
4. **Pickup**: over the new tool's pocket, down to 3 mm above the threads touching. Forward at
   3000 rpm, wait. Feed down at 0.9 x pitch x rpm (4050 mm/min) to 3 mm below the seat: the nut
   threads on and tightens in that one pass, pushing the sprung ring down 3 mm. Stop, lift clear,
   back out. Extra taps can be switched on per kind of pocket; the default is none, because on the
   test pocket a spinning nut rode on top of the dogs instead of dropping between them.
5. **Measure** the new tool twice on the tool setter (the existing check). No touch means the nut
   never threaded on: the change stops. With the stick-out check calibrated, a tool that sticks out
   wrongly pauses as before.
6. Back to where the change started, spindle and coolant as they were.

A failed check stops the spindle, lifts Z to the clearance height and raises a red alarm that says
what was found. After that rcnc no longer claims to know what is in the spindle: look, then set it
right under **ATC** before the next change.

Feed Hold or Stop during a change stops it where it is (spindle off, no lift): the nut may be half
on. Treat that like a failed change.

The thread-following moves keep their feed whatever the feed override says. The other moves obey it.

## Putting the tool away at the end of a program

With **Put the tool away at the end of a program** on (ATC page; on by default, and only with
**M6 changes tools in the rack by itself** on), a program that reaches its own **M2 or M30** ends with
the tool in the spindle going back into its pocket, as `M6 T0` would: after the program's own end moves
(spindle and coolant already off), Z up, the drop-off, the empty check on the setter, then back over
where the program ended at the travel height (as any change that goes back to where it started). The spindle is left **Empty**, so the next program's first
tool comes from the rack.

- "Program finished" is said **before** the put-away: the job is done, and the run journal records it as
  completed. A put-away that fails (a nut that won't release, the empty check finding the tool still
  there) raises the same alarm as a failed change; the journal's run is still *completed*, with that
  alarm as its message.
- Not after Stop, Feed Hold, an alarm or Cancel (the program didn't reach its end), not for MDI, and not
  for a program that just runs out of lines without M2/M30.
- Not after an **air cut**: the real run usually follows with the same tool (rcnc says the tool stays in).
- **Start from an op** runs to the program's own M30, so it puts the tool away; **only this op** ends with
  an M30 rcnc adds, so it doesn't: the tool stays in for the next try.
- The probe, or any tool with **no pocket**, stays in the spindle, with nothing asked. So does a tool
  whose pocket is marked full, or anything when rcnc doesn't know what is in the spindle.
- The program-start log and the ATC page say "T5 put away at the end", and the backplot draws it.

## Changes part by hand: a tool with no pocket

With **M6 changes tools in the rack by itself** on, a change between a tool that has a pocket and one
that has none is split: the rack does its half, and you do the other at the guided change position.

**Out by hand, then the rack** (e.g. the probe T99 in the spindle, `T5 M6`):

1. Spindle and coolant off, Z up, the bed back to the guided change position (as the guided change).
2. rcnc waits: **take T99 out with its collet and nut, leaving the spindle EMPTY**, then Continue (or
   Cycle Start).
3. **Empty check** on the tool setter: a search down to 1 mm below where the nut's face touches with an
   empty collet (the stick-out calibration), so a nut left on the spindle is found as well as a tool.
   Anything touched stops the change with the alarm "Something is still on the spindle", Z up, before
   the rack is approached: threading a nut onto a nut would crash. Without the stick-out calibration the
   search only goes to a little below where T99 last touched the setter, which finds the probe but not a
   bare nut (rcnc says so); with neither, or with the empty check switched off, nothing is checked.
   A probe that was not taken out is touched on the setter like at its own measurement, nothing harder.
4. The rack picks T5 up and measures it, as any rack change.

**The rack, then in by hand** (e.g. T5 in the spindle, `T99 M6`):

1. The rack puts T5 away and runs the empty check, as any rack change.
2. Z up (no lower than the rack's clearance height), the bed back to the guided change position.
3. rcnc waits: **put T99 in**, with the probe's checks of its guided change (tap the stylus, the bores,
   the vise), then Continue.
4. From here it is the guided change: the tool is measured on the setter if **Measure** is ticked (the
   probe dry, slowly, as at its guided change: Find stock refuses a probe that hasn't been), and the
   spindle stays off with the probe in. The probe is **never spun** and is not measured as a rack tool
   (no pickup length or slip check for a tool with no pocket). T0 is never measured.

Neither half runs if it would be refused or isn't safe: a tool with a pocket that is marked *not in its
pocket* is still loaded wholly by hand, as is any change while rcnc doesn't know what is in the spindle,
and a rack tool whose pocket is marked full can't be put away, so that change is by hand too.

**Stop / Cancel at the prompt** ends the change there: rcnc then says it **doesn't know what is in the
spindle** (you may have taken the old tool out, or put the new one in, already), as after a failed
change; say what is in it on the ATC page before the next change. Feed Hold at the prompt does
nothing (nothing is moving); during the moves it stops the change like any other.

The tool change window marks each step **BY HAND** or **RACK**; the ATC page lists a program's changes
as by the rack, part by hand, or by hand, and the backplot draws the rack's half of a mixed change.

## Before first use

Wiring and settings, in this order. Nothing here should be done with tools in the rack.

1. **Reverse.** The rack needs M4. rcnc's reverse output is board **output 2, pin 12** (the DMC2's
   free output): on for M4 instead of the spindle output (pin 11), which stays the VFD's FWD run
   signal. Wire pin 12 (through a relay or the same kind of interface as pin 11) to the H100's
   **REV** terminal. In the drive's default two-wire terminal mode that needs no parameter change;
   if REV does nothing, the terminal's function or "reverse prohibited" must be looked at together
   with Jonas (VFD parameters are not changed without him). Then tick **Settings > Spindle can run
   in reverse**. Test: MDI `M4 S600`, look at the nut: it must turn the other way. `M5`.
   - The other route, reverse over RS-485, is **not implemented**: rcnc's VFD link is read-only,
     and commanding the drive over Modbus needs its run source (F001) changed.
2. **Low speeds.** MDI `M3 S600` and `M3 S3000`: check the spindle really turns at about those
   speeds (the analogue speed reference may have a dead band at the bottom). The spin-up wait under
   *Spin sequence* (2 s) must be longer than the drive takes to reach 3000 rpm from rest.
3. **Tool setter and stick-out check** set up as for the guided change (Tools page). The empty
   check uses each tool's pickup measurement; for a tool never measured it needs the stick-out
   check calibrated, or it is skipped (rcnc says so).
4. **Sequence geometry** (ATC > Spin sequence) from the real nut and pocket:
   thread length = turns from the first catch to snug x 1.5; lock height = how far the pocket's dogs
   stand above its floor.
5. **Teach each pocket.** Screw a nut (with a collet and a short tool or pin) fully onto the
   spindle by hand. Home. Jog over the pocket and down into it until the nut just rests on the
   pocket's floor, centred (the nut turns freely by hand between the dogs, the same gap all round).
   Click that pocket in the ATC page's picture and press **Teach here**: X, Y and the seat Z are taken.
   Repeat per pocket, or teach the two end pockets and type the ones between (50 mm pitch on the rev G
   rack). **Add a pocket** puts a new one a pitch to the right of the rightmost, marked *not taught*
   until it is taught or its position typed in. Pick each pocket's tool from the tool table (picking
   one that lives in another pocket moves it) and its kind (the probe's pocket: *Probe*, set by
   itself when the probe's tool number is picked).
6. **Clearance Z** high enough to carry the longest tool over the rack; the page says the minimum.
   rcnc refuses a change if the top of Z is lower than that.
7. **Approach offset**: where the spindle comes in from, relative to the pocket's Y (signed). rcnc
   refuses settings whose approach point is past the Y home switch.
8. Say what is where: **In the spindle** (Set / Empty / Not known) and, per pocket, **In its pocket**.
9. Tick **M6 changes tools in the rack by itself**. If a setting is wrong the tick is refused and
   the log says why.

## The ATC page

![The ATC page](atc-tab.png)

The rack drawn as seen from the front of the machine: one column per pocket, left to right by machine
X, numbered from the left. Each shows the tool that lives there (number, diameter, kind, description)
hanging from its nut, drawn to one scale from the tool table's diameter and flute length:

- **solid**: the tool is in its pocket; **dashed outline**: the pocket is marked empty; **green with an
  arrow**: that tool is in the spindle (the spindle's own card is to the left of the rack);
- **amber frame, "not taught"**: the pocket's position is a guess (added with **Add a pocket**) or still
  the machine origin;
- **"no length"**: the tool was never measured on the setter at a pickup and has no length in the table;
- **blue dot**: the loaded program uses that tool. *This program needs* lists the program's tools:
  green in the rack or spindle, amber with a pocket marked empty, red with no pocket (changed by hand).

Click a pocket to pick its tool, kind and position, teach it, say whether its tool is in it, or
remove it. The rack can be changed only while the machine is idle.

## First-run checklist

1. `--sim --sim-rack` on the PC first: run the job; the ATC page shows which changes the rack
   makes, which are part by hand and which are by hand, and the backplot draws the rack's moves.
2. On the mill, rack empty, spindle empty, feed override low: MDI `T1 M6` with T1 marked *in its
   pocket* but the pocket really empty. Watch the whole path with a hand on Stop. It ends with
   the alarm "No tool was found on the setter": correct. Check the spindle nose came down centred
   on the pocket and stopped 0.5 mm below the seat.
3. Set the spindle *Empty*, put T1's nut in its pocket by hand, `T1 M6`. Check the nut with a
   torque wrench or spanners. On the printed test pocket 3000 rpm felt as tight as by hand with
   wrenches; 2000 rpm was looser.
4. `T0 M6`: the tool goes back; the empty check passes.
5. Ten changes between two tools without cutting, watching the setter readings in the log
   ("T1 measured; 0.012 mm longer than at its last pickup"). Scatter over ~0.05 mm means the nut is
   not seating the same way each time.
6. Only then a real job. After heavy roughing, compare the tool's length at its next pickup.

## Settings (machine.json, `atc`)

| Setting | Default | What it does |
|---|---|---|
| `enabled` | false | M6 uses the rack, and does the rack's half of a change to or from a tool with no pocket. |
| `put_away_at_end` | true | At a program's own M2/M30 the tool in the spindle goes back into its pocket (not after an air cut or "only this op"). |
| `pockets[]` `tool`, `x`, `y`, `seat_z`, `kind` | none | One row per pocket. `seat_z`: spindle Z with a fully screwed-on nut resting on the pocket floor. `kind`: `Tool` or `Probe`. |
| `clearance_z` | 0 | Travel height to, from and along the rack. Z is raised to it, never lowered. |
| `max_stickout` | 35 | Longest tool below the nut, for the clearance check (65 with the probe tower). |
| `approach_dy` | 45 | The spindle goes to the pocket's X at this Y offset, then feeds in (the lid opens). Signed: a rack near the Y home end needs a negative one. |
| `lid_feed`, `approach_feed` | 1500 | mm/min under the lid, and down over a pocket. |
| `pitch`, `thread_length` | 1.5, 5.5 | The nut's thread. 5.5 mm was read off photos, not measured. |
| `thread_start_gap` | 3 | The pickup starts the spindle this far above the threads touching. |
| `engage_depth` | 3 | Threading on ends this far below the seat. |
| `ring_travel` | 7 | How far the pocket's sprung ring can be pushed down. |
| `lock_height` | 12 | The pocket's dogs above its floor. |
| `release_start_gap` | 2 | The release starts the spindle with the nut this far above the lock. |
| `release_floor_gap` | 2 | The release plunge stops with the nut this far above the floor. |
| `release_feed` | 6000 | Feed of the release plunge, mm/min. |
| `unload_lift`, `release_lift_feed` | 15, 3000 | Lift after the release wait, in reverse. |
| `feed_ratio` | 0.9 | Z feed while a thread turns, as a share of pitch x rpm. Never over 1. |
| `tool` `start_rpm` / `load_rpm` / `unload_rpm` / `taps` | 3000 / 3000 / 3000 / 0 | Cutters. |
| `probe` ... | 600 / 600 / 1000 / 0 | The touch probe. Never tried. |
| `tap_below_top`, `tap_retract` | 2.5, 5 | Only for extra taps: depth into the lock, lift between. |
| `tap_top_dwell`, `tap_bottom_dwell` | 0.25, 0.1 s | Waits for extra taps and after threading on. |
| `unload_dwell` | 0.4 s | Wait at the bottom of the release plunge. |
| `spin_up`, `spin_down` | 2, 3 s | Waits for the drive to reach a change speed and to stop. |
| `max_rpm` | 3500 | No change speed above this is accepted. |
| `verify_dropoff` | true | The empty check after a drop-off, and after a tool with no pocket is taken out by hand. |
| `empty_check_depth` | 4 | That check searches this far below the tool's pickup touch. |
| `retries` | 1 | Drop-offs tried again. |
| `slip_limit` | 0.3 | A tool measured this much longer or shorter than the length last accepted for it has moved in its collet: the change stops until the operator accepts the new length. |
| `heard_rpm_check` | false | Stop a change if the transducer hears the spindle more than 40 % off the asked speed just before a hit. **Untried**: whether the transducer can hear ~1500 rpm is not known. |

What rcnc remembers (state.json, `atc`): the tool in the spindle, which tools are in their pockets,
and each tool's last setter touch. It is restored at start-up; correct it on the ATC page if a
tool was moved by hand while rcnc was closed.

## The touch probe's pocket

- A wired probe cannot live in the rack. This is for a wireless one.
- It is threaded on at 600 rpm with no taps and released at 1000 rpm. Neither has been tried. Check the maker's maximum spindle speed for the probe before using even that; some
  switch on by being spun, some forbid rotation.
- Outside a change the spindle still refuses to start with the probe loaded.
- Every clamp moves the stylus a little: rcnc forgets the probe's runout at each change and says so.
  Calibrate the probe (or let the next probing cycle measure its runout) before precise probing.
- The probe's tap / bores / vise checks of the guided change are not asked for at a rack change;
  probing cycles then stop as they did before those checks existed.

## Not done yet

- Reverse over the VFD's RS-485 link.
- Stall detection from VFD current (the amps register is still unconfirmed).
- Measuring a tool before it is put away, to catch pull-out during the cut.

## Stick-out and tools that move in their collet

- **True stick-out.** Screw a nut with an empty collet on by hand (never tighten an empty collet) and press
  "Touch the empty collet off on the setter" (ATC page, Rack travel and checks). rcnc remembers where it
  touched (`tool_change.empty_touch_z`). A tool's tip touches the setter its stick-out higher than that, so every
  tool measured afterwards reports its true stick-out; a pocket shows it for its tool when clicked. The touch is
  refused if any tool measured before touched lower than this one: something is still in the collet. Z zero
  is not changed. The same value can still be set from a measured tool whose stick-out is known (Tools page).
- **A tool that moved.** The first time a tool is picked up and measured, its length is accepted. Each later
  pickup is compared with that accepted length, not with the pickup before, so a slow creep adds up. Over
  `slip_limit` the change stops with the tool in the spindle (Z zero already uses the new length): "Accept the
  new length" makes it the reference and carries on; Stop ends the program.
