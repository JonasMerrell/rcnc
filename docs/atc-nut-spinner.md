# Tool rack: automatic tool change by spinning the collet nut

A rack of pockets, each holding one ER20 collet nut with its collet and tool. A pocket stops the nut
turning; the spindle's own rotation unscrews the nut into the pocket (reverse) or screws the next
one on (forward). Tightening comes from the rotor's inertia meeting the pocket's stop ("taps"), not
from motor torque. The sequence and its default numbers come from the simulator in the DMC2
project (`~/dmc2/atc-rapid/sim/REPORT.md`).

`M6 Tn` uses the rack when the tool in the spindle and the wanted tool both have a pocket (or the
spindle is empty). Any other change is the guided change by hand, as before. `M6 T0` puts the tool
away and leaves the spindle empty.

## What rcnc does at a change

1. Spindle and coolant off, wait, Z up to the clearance height. Every sideways move is at that
   height with the spindle stopped. Nothing is a rapid.
2. **Drop-off**: over the old tool's pocket (X, then Y to the approach point, then in along Y, which
   opens the lid). Down to just above the lock. Reverse at the release speed, wait. Feed down into
   the top of the lock and straight back up at 0.75 x pitch x rpm while the nut unscrews. Stop,
   lift clear, back out.
3. **Empty check**: at the tool setter, search down to a little below where that tool's tip touched
   when it was picked up. No touch: the spindle is empty. A touch: the tool is still there, lower
   by however far the nut unscrewed. rcnc tries the drop-off once more, that much higher, then
   stops.
4. **Pickup**: over the new tool's pocket, down to 1 mm above the threads touching. Forward at the
   thread-on speed, wait. Feed down to just below the seat (the nut threads on and seats). Then
   the taps: lift clear of the lock, tap speed, feed down into the top of the lock, twice.
   Stop, lift clear, back out.
5. **Measure** the new tool twice on the tool setter (the existing check). No touch means the nut
   never threaded on: the change stops. With the stick-out check calibrated, a tool that sticks out
   wrongly pauses as before.
6. Back to where the change started, spindle and coolant as they were.

A failed check stops the spindle, lifts Z to the clearance height and raises a red alarm that says
what was found. After that rcnc no longer claims to know what is in the spindle: look, then set it
right under **Tools > Tool rack** before the next change.

Feed Hold or Stop during a change stops it where it is (spindle off, no lift): the nut may be half
on. Treat that like a failed change.

The thread-following moves keep their feed whatever the feed override says. The other moves obey it.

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
2. **Low speeds.** MDI `M3 S600` and `M3 S1500`: check the spindle really turns at about those
   speeds (the analogue speed reference may have a dead band at the bottom). The spin-up wait under
   *Spin sequence* (1.5 s) must be longer than the drive takes to reach 1800 rpm from rest.
3. **Tool setter and stick-out check** set up as for the guided change (Tools page). The empty
   check uses each tool's pickup measurement; for a tool never measured it needs the stick-out
   check calibrated, or it is skipped (rcnc says so).
4. **Sequence geometry** (Tools > Tool rack > Spin sequence) from the real nut and pocket:
   thread length = turns from the first catch to snug x 1.5; lock height = how far the pocket's dogs
   stand above its floor.
5. **Teach each pocket.** Screw a nut (with a collet and a short tool or pin) fully onto the
   spindle by hand. Home. Jog over the pocket and down into it until the nut just rests on the
   pocket's floor, centred (the nut turns freely by hand between the dogs, the same gap all round).
   Press **Teach here** on that pocket's row: X, Y and the seat Z are taken. Repeat per pocket, or
   teach the two end pockets and type the ones between (40 mm pitch). Set each row's tool number
   and kind (the probe's pocket: *Probe*).
6. **Clearance Z** high enough to carry the longest tool over the rack; the page says the minimum.
   rcnc refuses a change if the top of Z is lower than that.
7. **Approach offset**: where the spindle comes in from, relative to the pocket's Y (signed). rcnc
   refuses settings whose approach point is past the Y home switch.
8. Say what is where: **In the spindle** (Set / Empty / Not known) and the **In its pocket** ticks.
9. Tick **M6 changes tools in the rack by itself**. If a setting is wrong the tick is refused and
   the log says why.

## First-run checklist

1. `--sim --sim-rack` on the PC first: run the job; the Tools page shows which changes the rack
   makes and which are by hand, and the backplot draws the rack's moves.
2. On the mill, rack empty, spindle empty, feed override low: MDI `T1 M6` with T1 marked *in its
   pocket* but the pocket really empty. Watch the whole path with a hand on Stop. It ends with
   the alarm "No tool was found on the setter": correct. Check the spindle nose came down centred
   on the pocket and stopped 0.5 mm below the seat.
3. Set the spindle *Empty*, put T1's nut in its pocket by hand, `T1 M6`. Check the nut with a
   torque wrench (simulation: about 20 N·m with 2 taps at 1500 rpm; under 12 N·m: add a tap or see
   the report's calibration tests).
4. `T0 M6`: the tool goes back; the empty check passes.
5. Ten changes between two tools without cutting, watching the setter readings in the log
   ("T1 measured; 0.012 mm longer than at its last pickup"). Scatter over ~0.05 mm means the nut is
   not seating the same way each time.
6. Only then a real job. After heavy roughing, compare the tool's length at its next pickup.

## Settings (machine.json, `atc`)

| Setting | Default | What it does |
|---|---|---|
| `enabled` | false | M6 uses the rack. |
| `pockets[]` `tool`, `x`, `y`, `seat_z`, `kind` | none | One row per pocket. `seat_z`: spindle Z with a fully screwed-on nut resting on the pocket floor. `kind`: `Tool` or `Probe`. |
| `clearance_z` | 0 | Travel height to, from and along the rack. Z is raised to it, never lowered. |
| `max_stickout` | 35 | Longest tool below the nut, for the clearance check (65 with the probe tower). |
| `approach_dy` | -45 | The spindle goes to the pocket's X at this Y offset, then feeds in (the lid opens). |
| `lid_feed`, `approach_feed` | 1500 | mm/min under the lid, and down over a pocket. |
| `pitch`, `thread_length` | 1.5, 9 | The nut's thread. |
| `thread_start_gap` | 1 | The pickup starts the spindle this far above the threads touching. |
| `engage_depth` | 0.5 | Threading on ends this far below the seat. |
| `lock_height` | 8 | The pocket's dogs above its floor. |
| `tap_below_top` | 2.5 | A tap (and the release) goes this far into the top of the lock. |
| `tap_retract` | 5 | Lift between taps (must clear the lock). |
| `unload_lift` | 13 | Lift straight after the release (at least the thread length). |
| `feed_ratio` | 0.75 | Z feed while a thread turns, as a share of pitch x rpm. Never over 1. |
| `tool` `start_rpm` / `load_rpm` / `unload_rpm` / `taps` | 600 / 1500 / 1800 / 2 | Cutters. |
| `probe` ... | 600 / 600 / 1000 / 0 | The touch probe: threaded on, no taps. |
| `tap_top_dwell`, `tap_bottom_dwell`, `unload_dwell` | 0.25, 0.1, 0.15 s | Waits. |
| `spin_up`, `spin_down` | 1.5, 2 s | Waits for the drive to reach a change speed and to stop. |
| `max_rpm` | 2000 | No change speed above this is accepted. |
| `verify_dropoff` | true | The empty check after a drop-off. |
| `empty_check_depth` | 4 | That check searches this far below the tool's pickup touch. |
| `retries` | 1 | Drop-offs tried again. |
| `length_change_warning` | 1 | A tool this much longer or shorter than at its last pickup is reported. |
| `heard_rpm_check` | false | Stop a change if the transducer hears the spindle more than 40 % off the asked speed just before a hit. **Untried**: whether the transducer can hear ~1500 rpm is not known. |

What rcnc remembers (state.json, `atc`): the tool in the spindle, which tools are in their pockets,
and each tool's last setter touch. It is restored at start-up; correct it on the Tools page if a
tool was moved by hand while rcnc was closed.

## The touch probe's pocket

- A wired probe cannot live in the rack. This is for a wireless one.
- It is threaded on at 600 rpm with no taps (about 6.5 N·m in the simulation) and released at
  1000 rpm. Check the maker's maximum spindle speed for the probe before using even that; some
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
