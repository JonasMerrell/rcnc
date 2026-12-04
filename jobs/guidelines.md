# Writing CAM for the DMC2: guidelines for agents

This is for an agent making rCAD CAM and rcnc programs for Jonas's DMC2 mill. The rules marked **(Jonas)** are
his own and are not up for trade-offs. Everything else comes from parts already run on this machine (the test
part, the phone stand, the ingot slider). Where a rule here and a job's own RUN.md disagree, the job wins.
Then say so.

## Safety and how to work

- **Never move the machine yourself.** Nothing gets sent to the mill and nothing gets run on it unless
  Jonas asks for that exact thing. Programs, setup sheets and simulations are yours to make; running them
  is his.
- **Don't change a program Jonas may already be running** unless the simulation shows a real problem.
  If it does, tell him first.
- **netdash has limited memory.**
  - Run one simulation or one cargo build at a time, and pass `-j2` to cargo.
  - Close GUI containers when you're done with them.
  - Commit work in progress often.
  - A new rCAD worktree rebuilds OpenCascade (about 33 min) unless `target/OCCT` is reflinked in.
- **The mill PC builds rcnc from `mill/2026-11-14`**, or from a job branch such as `mill/<job>`. Each job's
  files go in `jobs/<job>/` with a RUN.md beside them. That PC is only rebuilt when Jonas says so.

## The machine

| Item | Value |
|---|---|
| Travel | X 343, Y 234, Z 150 mm. +Y moves the bed back. |
| Feeds | Max feed 3000 mm/min, Z rapid 3000. |
| Tool changes | Manual, ER16. No tool changer yet (the ATC design is in ~/dmc2). |
| Spindle | 2.2 kW 220 V spindle (2-pole, 400 Hz at 24k) on an H100 VFD that outputs only 110 V. **The VFD's F004 (reference frequency) is 150**: full torque up to 9000 rpm, weaker above (the 110 V ceiling). **9k is the strong speed** (2026-11-18): see the table below. At 24k it carries only about 450 W. Max 24 000 rpm. |
| Coolant | Flood, low pressure. Throws chips poorly out of deep pockets, and thin light chips worst of all **(Jonas)**. |
| Controller | rcnc (the rCAD post is `rcnc`). Mach3 macros don't apply. |
| Board | BlueSkyT USB. The probe and the tool setter share input 11, so rcnc refuses M3 with the probe loaded. |

The rCAD machine block is the `M` dict in a job's `cam.py`:

```json
{"name": "DMC2", "model": "DMC2", "travel": [343, 234, 150], "max_feed": 3000, "rapid_z": 3000,
 "tool_changer": false, "spin_up": 4, "spindle_power": 2600, "spindle_efficiency": 0.43, "spindle_rated_rpm": 9000,
 "spindle_above_rated": 0.76, "spindle_never_exceed": 0.85, "spindle_caution": 0.76}
```

Use `"post": "rcnc"` and `"probe": {"z_reference": "Vise"}` with `create_cam`, and `"stay_down": true` (rCAD
`tighten_links`) on the setup before posting. With rCAD PR #152/#154 the power the spindle has falls above 9000
rpm as (9000 / rpm)^0.76: never-exceed **950 W at 9k, about 765 at 12k, 450 at 24k**; caution **850 / 684 / 403 W**
(`loads[].power_rating`).

### What the spindle can take (measured 2026-11-17/18) **(Jonas)**

**Since 2026-11-18 the VFD is at F004 = 150** (it was 400: the spindle got half its flux at every speed). The
1/4" 3-flute (T24, 24 out), 12 deep, F004 = 150, sag over the no-load speed:

| rpm | Model W -> sag |
|---|---|
| **9000** | 484 3.2%, 589 3.6%, 676 4.2%, 759 5.0%, 850 6.5%, 949 6.6%, 1049 9.0%: **all steady** |
| 12000 | 590 5.2%, 676 5.7%, 759 7%, 839 9% (no runaway) |
| 24000 | 446 4.3-4.7% settled; 494-499 crept: the edge |

- **Rough at S9000** with the 1/4", up to about **650-700 W** (caution 850, never-exceed 950). 24k is for light
  finishing only (≤ 400 W).
- **Top-surface roughing at S12000** where the load fits (≤ 684 W): the chips fling better than at 9k **(Jonas)**.
- After the first long 9k job, feel the spindle body: F004 = 150 over-fluxes it a little under 9k (no-load 2.7 A).

The older table below is for F004 = 400 (before 2026-11-18): 24k only.

The 1/4" 3-flute DLC end mill (T24) at 24 000 rpm, 24 mm stick-out, in 6061. The speed is heard from the
transducer on the spindle head.

| Cut | MRR cm³/min | Model W | Result |
|---|---|---|---|
| 0.6 × 6 at 2400 | 8.6 | 351 | 1.8% sag, steady |
| 1.0 × 6 at 2400 | 14.4 | 531 | 3.2% sag, steady |
| 0.6 × 10 at 2500 | 15.0 | about 550 | comfortable (Jonas) |
| 0.6 × 12 at 2500 | 18.0 | 656 | **on the edge** (Jonas; it was written "comfortable" before, wrongly) |
| 1.4 × 6 at 2400 | 20.2 | 647 | 7.5% sag and never settled: **pull-out** |
| **1.8 × 6 at 2400** | 25.9 | 872 | **bogged and broke T24** (stick-out gauge op 1a, 32 tall bar on the 4.7 mm grip) |

The planning rules that follow:
- **Stepover:** about **1 mm or less (≤ 15% of D)** when roughing with the 1/4". Removal comes from depth and
  feed, not width **(Jonas)**.
- **Metal removal rate:** aim at **14–15 cm³/min** (about 3% sag). **Never plan over 18**, nor over **550 W**
  by rCAD; the bulk of a cut sits at 450–500 W.
- **Beyond a proven cut:** any cut past one that has already run fine needs rcnc's **bog guard** armed. Put
  `(RCNC REQUIRE_GUARD)` in the program: it holds the feed when the heard speed sags, and Cycle Start refuses
  without it.
- **Shims:** a program whose work stands on shims carries one `(RCNC REQUIRE_SHIM: <station>: <which shims>)`
  line per station that uses them. Cycle Start from Idle then asks "Shims in?" and starts only on "Shims are in"
  **(Jonas, 2026-11-26)**. Without the shims the work sits lower and every cut goes that much deeper: the Eclipse
  car's op 1 ran without its 1.67 mm shims and cut 1.37 mm off both left-station jaws (the left station now grips
  only 3.33 above its ledges at the faces). rCAD's posts list the shims as `fixture … shim …` header lines;
  `mark_shim.py` (jobs/ingot-slider) turns them into the REQUIRE_SHIM lines for the stations the program runs.
- **Older points disagree:** the test part's 4.65 × 3 and the phone stand's 1 × 12.5 ran although the model
  puts them above the measured pull-out. Don't plan on them until that's understood.

## Tools (all carbide) **(Jonas)**

| T | Tool | Stick-out | Notes |
|---|---|---|---|
| T24 | 3 FLUTE DLC 1/4 (6.35, 19.05 flute) | 24 | The roughing/finishing end mill. DLC coated, so good in aluminium. |
| T11 | 6 mm 2-flute ball | 21 | Always run at **24 000 rpm / 3000 mm/min**: it barely cuts. |
| T1 | ALUMINUM chamfer 90 (6.35) | 22 | Chamfers and deburring. Use a tip offset so it cuts with the cone, not the weak tip. |
| T99 | YIDOFENG 3D touch probe | 40 | Ø2 ball, 12 mm reachable stylus. NPN-NO. |

- **Library:** import the tool library with `import_tool_library` and `"material": "carbide"`; the CSV says
  HSS, which is wrong. The library is `~/dmc2/tools/fusion-library.csv`.
- **Tool ids:** `cam_op` matches tool **ids** before numbers, so add tools in a fixed order. In the slider
  job the chamfer mill had to be added first to get id 1.
- **Stick-out:** put it on every tool. The program header writes it, rcnc's tool change window shows it,
  and the deflection and chatter models depend on it. Use the shortest stick-out that clears the part and
  the jaws, and check the ER16 nut against the highest feature when the tool is at its lowest.
- **Alarms:** 24 000 rpm in aluminium flagged chatter on the slider, so 22 500 was used. Follow the
  simulation's `best_rpm` advice. Treat the "479 m/min, burnt tool" warning as known for these tools.

## Workholding **(Jonas)**

- **Vise:**
  - Clamped on the fixture plate, **fixed jaw on the LEFT (−X)**.
  - The parts sit on the vise's **built-in parallels**, and Z0 is the part's bottom on them. That is rcnc's
    "Vise" Z reference, 40.610 below the tool setter's top.
  - The jaws grip the bottom **4.7 mm**. Beside the jaws, keep the tool at least **Z5.0** (0.3 mm over them).
  - Jaw length is 95.5 mm.
- **Never put new holes in the vise.**
- **Fixture plate:** M8 holes in two 25 mm grids, the second grid offset by half a pitch (12.5 mm in X and Y)
  so its holes sit in the middle of the first grid's squares. Move the moving jaw's base by whole 25 mm
  holes on the same grid, and say which hole in RUN.md.
- **No vise stops**, and nothing that adds height that gets in the way.
- **Shims:** a thin shim under the stock is fine when the jaw band is too short. The slider's brass sat on
  a 1 mm shim, with Z taken from the probed top. Make it shorter than the jaws so trimming the ends misses it.
  Taking Z from a probed top only works for a face that is already machined or that op 1 faces off; a raw
  face breaks the Z rule below. Otherwise add the shim's thickness to the Vise reference.
- **Fixtures in rCAD:** put the jaws in `create_cam` as `fixtures` boxes so the simulation checks them.
  Give the vise its `on_table` position.
- **Two-op parts: the whole outside profile in op 1 (Jonas, 2026-11-18).** The stick-out gauge's walls were
  finished partly in op 1 and partly in op 2; the blend between them was very good but still just felt with a
  fingernail. Don't split a wall between ops:
  - Op 1 finishes the part's **entire outside profile, full height**, the walls running on past the part's
    bottom into the carrier stock below it. Op 2 then only takes the carrier off, faces the bottom and cuts
    the bottom-side features: no wall seam between ops.
  - That needs the stock held **below the part's bottom**: a carrier taller than the vise's 4.7 grip plus
    the 5.0 jaw clearance (e.g. a 16 mm part needs about 16 + 1 overrun + 5 = 22 mm above the parallels), or
    the part held some other way that leaves the full wall reachable.
  - The flute must cover the wall plus the overrun: a 16 mm wall + 1 mm with the 19.05 mm flute of T24 is
    fine, deeper walls need a longer tool or a stepped finish (and then the seam is in op 1, on one setup).
  - Op 2 grips the finished walls: soft jaws or protected jaws, and the walls are its X/Y reference
    (probe them or bores op 1 made) — don't re-cut them.

## Locating each setup

- **Op 1:** `T99 M6`, then `(RCNC Z_REFERENCE Vise)`, then
  `(RCNC FIND_STOCK SIZE=x,y,z AT=x,y,z TOL=… DEPTH=… KEEPZ=1)`.
  - Find stock touches the top and both sides at DEPTH below the top. DEPTH must be within what the stylus
    can reach: 10 mm, not 20.
  - Bolts or clamps standing on the stock: add `CLEAR=mm` (to `FIND_STOCK` and `FIND_BORES`), the height
    above the top to cross at: the tallest thing on the stock plus 3 mm. Without it the probe crosses only
    5 mm above the top (the Find stock setting "Above the top") and runs into them.
  - `JAWX=-1 JAWZ=` takes X from the fixed jaw, but only when the stock is shorter than the jaws.
  - `XFACE=-1` (or `1`) takes X from that one face of the stock and the job's X size; the other X face is not touched
    and the X size is not checked. For a plate with one end at the edge of the table or of the travel.
  - `VISE=-1` (fixed jaw on the stock's -X side, right station) or `VISE=1` (left station) takes X from the
    vise location saved by Find vise location (Probe page) instead of touching the jaw, works for stock of any
    length, and refuses (sets nothing) if the stock's face reads more than TOL off that jaw. The operator only taps
    the stylus and presses Continue: rcnc moves over the stock (X from the jaw and SIZE/AT, Y at the vise's
    middle, so the stock must span the jaws' middle) and probes it, no jogging. "Over the stock" stops there
    first to fine-tune; a jog of more than 1 mm before Continue probes from where the operator put it. Needs Find vise
    location run once (again whenever the vise is moved); JAWAT= works with it.
- **Op 2 starts with Find stock, then the precise feature probe (Jonas, 2026-11-18).** After the flip the
  op 1 work offset no longer fits (the gauge sat 4.5 mm over in X and 5.8 mm in Y), and Find bores alone came
  down on the top beside the bore. So: `FIND_STOCK ... KEEPZ=1` for a coarse X/Y, then `FIND_BORES` (or the
  notch probe) for the exact one. The header comment tells Jonas to jog the probe over the middle of the part;
  Find stock finds the sides only if it starts within about 8 mm of centre.
  - **The Find stock SIZE is what op 1 really left at the height the probe touches**, not the nominal bar:
    the gauge's bar measured 119.04 long there against 120.45 in the job (one sawn end was 1.25 mm out over the
    height) and Find stock refused twice. rCAD (PR 156) now takes the size from op 1's simulated stock; sawn
    ends still are not square, so ask Jonas for a measurement at that height or give TOL 1.5.
  - **Rotation:** Find bores reports the part's turn but rcnc so far only shifts X/Y. The gauge sat -0.094 deg
    (about 0.16 mm per 100 mm, probably the vise's squareness to Y), which put about 0.07 mm of step at the
    ends of the walls. rcnc PR 18 (work-rotation) compensates it: after Find bores the program's X/Y turn
    with the part about the work origin (`ROTATE=1`, the default when `ROT=` is
    given; `ROTATE=0` only checks). `ROT=` stays the most allowed. It shows as "Rotated x°" beside G54, is
    logged as "rotation applied" and goes in the cut log.
    The turn is **saved with the work offset** (parameter 5230 for G54, 5250 for G55, ..., as LinuxCNC's
    `G10 L2 R`): it stays through M30, a Stop, another program and a restart of rcnc, so an add-on or restart
    program without Find bores cuts where the first one did. Each program says "G54 is turned x°" when it
    starts. It goes when Find stock or Find bores probe again, when that offset's X or Y is set again (zeroed,
    edited in the table), with the ✕ beside "Rotated x°", or with `G10 L2 P1 R0`; `G10 L2 P1 R0.05` sets one.
    G53 moves are never turned; G92 X/Y and G10 X/Y are refused while turned (clear it first). Until PR 18 is built on the mill
    PC, expect that error on anything op 2 cuts that must meet op 1.
  - The probe reads bores about 0.05 mm large (8.045 / 8.055 for 8.000): uncalibrated trigger travel, not the
    bore. Don't use probed diameters as measurements yet.
- **Op 2: locate from a feature op 1 cut, before roughing.**
  - **(Jonas)** Prefer a small **notch op 1 cuts into the carrier** (stock op 2 removes) over bores or other
    features in the finished part.
  - Probe it before any roughing, so nothing has to be re-located later.
  - Use `(RCNC FIND_BORES A= B= D= TOP= DEPTH= TOL= ROT=)` for two bores, and `(RCNC PROBE_Z …)` for a Z
    face. There is no slot/notch probe yet; ask for one in rcnc when a job needs it.
- **If you must re-locate after roughing** (e.g. Find stock on raw stock, then Find bores later), the
  radial allowance left must be bigger than the possible shift. On the phone stand the re-locate moved
  0.38 mm against 0.3 mm left, so one side didn't clean up. Leave **≥ 0.6 mm** radial stock for the
  passes after it.
- **Blow chips out first:** put a chip pause before any probing of op 1 features, with an MSG saying to
  blow out the bores or notch. A burr or chip in a bore made Find bores fail. rcnc now offers Probe again,
  but don't rely on that.

## Toolpaths

### Roughing

- Use **adaptive** (constant engagement) for pockets, around plinths and at corners. Don't let a contour
  plough into corners: that bogged the spindle.
- **Climb only, in laps all the way round the part (Jonas, 2026-11-18).** Adaptive clearing and contours cut
  climb, never conventional, and outside roughing goes as full laps round the part stepping inward (contour
  offset loops, or adaptive that follows the outline), not as separate straight strips per side built from
  trace ops on sketch lines (that is what the gauge's jobs did).
  - With M3 (clockwise) climb means the material is on the RIGHT of the direction of travel: clockwise round an
    outside profile, counter-clockwise round the inside of a pocket. rCAD's adaptive had this backwards until
    2026-11-18 (branch climb-loops): the gauge's adaptive roughing all ran conventional. rCAD now has a test
    that checks the side of the material for contour, adaptive and pocket; check the direction in the render
    anyway.
  - In rCAD: a `contour` op (side outside) with `stepdown` and `max_engagement` (fraction of Ø) roughs the
    whole band round the part in laps: offset loops from the outermost material in, each clipped to where
    material is (so the square stock's corners get their own short laps), climbing, linked at depth with
    `stay_down`. Its `stepover` is a fraction of Ø too (0.132 = 0.84 mm on T24).
  - **Corners:** roll round outside corners on an arc (no stop and turn). Where a lap would take more than the
    load check allows (square stock corners over a rounded part corner, inside corners), add corner-clearing
    laps or relief passes so the engagement stays bounded; never a full-width bite. Check the worst-load
    location after any change of direction or corner handling.
- Leave **0.3 mm** on walls and **0.2 mm** on floors, more if a re-locate follows (see above).
- Roughing peak spindle power: **under the caution at its speed** (F004 = 150: 850 W at 9k, 684 at 12k, 403 at 24k),
  never over the never-exceed. Read it from `loads[].power_w` / `power_rating`.
- **Depth at 9k: moderate, 5-7 mm**, with a wider step over for the same watts **(Jonas)**: 11-13 deep strips at
  9k packed chips on top of the bar, and at 9k the chips "don't really get flung at all". Prefer thick short chips.
- Every S change is followed by **3 s in air** (G4 P3) before the tool goes near the work: the bog guard learns
  that speed's no-load speed there (`add_dwell.py` in jobs/stickout-gauge).
- Keep air cutting low (`air[].air_pct`), but not at the cost of overload spikes.
- rCAD's adaptive still has open bugs: links over "cleared" bands that aren't cleared, and wall bands wider
  than the stepover. Check the worst-load location (`loads[].at`, `width`) every time.

### Finishing **(Jonas)**

- **Every surface gets a finishing pass.** Floors too, e.g. where the phone sits.
- Walls: **one full-height contour pass** where the flute reaches. Use leads, not ramps.
  - Since PR 146, contours default to arcs onto and off the wall (half the tool's diameter), a 1.5 mm
    overlap past the seam, a lift as the tool leaves, and a light 0.03 mm last lap when cutting to size.
  - Put the seam on a straight, out of sight (the `seam` point); the default is the longest straight side.
- **Ball finishing:** stepover **about 0.03–0.04 × D** (0.2 mm on the 6 mm ball); 0.06 × D left big cusps.
  - Use scallop (constant cusp), or parallel only on the shallow areas plus waterline on the steep ones at
    the same spacing.
  - Semi-finish slopes first, so the ball never takes a deep cut.
- **Deburr every edge.** Use the chamfer mill (deburr or chamfer ops, with a tip offset), or a ~0.2 mm edge
  break with the ball where the chamfer mill can't reach. This includes bore and pocket mouths and the edges
  op 2 creates.
  - **The chamfer mill only where the face beside the edge falls away at least as steeply as its cone**
    (45° for a 90° mill): walls, holes, steps. Next to a shallower face (a dish's rim, a gentle slope) the cone
    and the tip offset cut into that face all along the edge: op 1 of the stick-out gauge (2026-11-18) gouged
    its thumb dish round the rim this way. Break those edges with the ball. rCAD's chamfer op now leaves such
    an edge out with a warning ("left out the edge near …"); read the warnings.
  - **Chamfer mill bites: at most 0.3 mm per pass, measured square to the chamfer face, and the last pass at
    size takes 0.1 mm** **(Jonas, 2026-11-26)**. Count any stock left on the faces beside the edge (a band or
    wall left 0.3 for the chamfer to take): the first pass's bite is (its width + that stock) / √2. A bigger
    chamfer is cut as several chamfer/deburr ops of growing width, each with the same tip offset under its own
    lower edge, e.g. 1.7 with 0.3 beside it = 0.07, 0.44, 0.82, 1.19, 1.56, 1.7 (`chamfer_passes()` in the
    slider job's `cam.py`). The 0.3 edge breaks (0.21 deep) stay one pass. rCAD's chamfer and deburr ops cut
    one pass at the width given, so split them in the job script. Why: the Eclipse thick-rail base's 1.7 rail
    chamfer, posted as one pass that also took the 0.3 band stock (about 1.4 mm deep), came out poorly.
- **No ramp entries on finish contours (Jonas, 2026-11-18).** Enter in space that's already cleared (straight
  down there, then the arc lead-in at full depth) or from outside the stock; ramp or helix only where the
  entry really has to go into material, and then rather start off the part's or the stock's edge. Same for
  lead-outs. Op 2's wall finish ramped down 5.5 mm in ~36 small arcs where the roughing had already cleared.

### Chips

- Deep, narrow pockets and grooves pack chips (low-pressure flood, thin chips).
- **A chip-clearing M0 pause (with a MSG) before any finishing pass that follows 9k roughing** **(Jonas)**.
- Check the simulation's `chips[]` (`chip_fill`). Where the chip model cautions, add a **chip pause** after
  the rough: G53 Z0, M5, M9, an `(MSG,…)` saying what to blow out, M0, restart the spindle and coolant, and
  dwell (see `jobs/phone-stand/add_chip_pause.py`). Re-run the pause script after every re-post.

### Chatter

- Check `chatter[].margin`: under 1 is stable, and lower is better.
- It isn't calibrated to the mill yet, so use it to compare toolpaths. The advice it gives (best rpm,
  shorter stick-out) is worth following.

## More rules from the real runs

- **Keep tool changes as few as possible** **(Jonas, 2026-12-03)**: every change is by hand. Use the fewest that still hit all the accuracy targets and the rest of these guidelines. There is no fixed limit on cutters per operation.
- **Chamfer tip offset:** about 1 mm below the chamfer's lower edge. The first part's chamfer, cut near the
  tip, had a poor finish. Check the clearance to floors and fixtures.
- **Z never comes from a raw stock face** **(Jonas)**. The first part came out 16.13 thick against 16 that way.
- **Nothing on the vise may stand above the jaw top** **(Jonas)**: it gets in the way of the tool and holder.
- **Batches use both stations of the vise** **(Jonas)**.
- **Flips:** say on the setup sheet which way the part is flipped, and mirror the probed feature
  coordinates to match (the phone stand's bores were at Y+19.25 in op 1 and Y−19.25 in op 2).
- **Program start:** `G21 G17 G40 G49 G80 G90 G91.1 G94 G64`, then `G54`. All retracts are `G53 G0 Z0`, so
  the machine must be homed; rcnc refuses Cycle Start otherwise. Spindle and coolant off before `T99 M6`.
- **Restart programs:** G54 survives Stop, Open and a restart. A restart program starts at the step that
  failed and must not probe partly cut stock again (see `jobs/phone-stand/op2-finish.nc`).
- **When Jonas is waiting at the machine:** make the quick `.nc` edit and push it first, and tell him the
  moment the file is on the mill PC. Re-post and re-simulate properly afterwards.
- **Say what was only simulated and what was really cut.** Unproven so far: the PR 146 contour seam and
  the finer ball stepover.
- **Vertical edges:** give outside vertical corners (and slot mouths at an end face) a small radius or chamfer in the CAD so the wall contour breaks them; a chamfer mill can't reach a vertical edge (stick-out gauge, 2026-11-17).
- **Measure the stock and confirm it with Jonas before any CAM.** Nominal sizes are not measurements: the stick-out gauge was planned for a "1x1" bar, and the bar was 32 × 32. **(Jonas)**
- **No file dialogs while a program runs or is paused (2026-11-17).** rcnc crashed 6 minutes into the ball
  finish of the gauge's op 1 with a Windows file dialog open: a shell plug-in (OneDrive's) inside the dialog
  took the whole program down, and the run's cut log and recording were lost because they were written only at
  the end. Fix: rcnc PR 17 (dialogs in a helper process, cut log saved every 10 s); OneDrive is being removed
  from the mill PC. rcnc lives in `C:\src\rcnc` there, not in OneDrive.
- **After a crash or an rcnc restart:** home first, then check G54 on screen against the logged value before
  judging it wrong, and prove it over a known feature (MDI to a bore centre) before cutting. Restart from the
  tool change of the tool that was cutting; re-cutting a finished surface at the same depth is harmless.
- **A tool being "well above the part" does not show its section finished:** 3D finishing lifts to the
  clearance height after every pass. Look at the surface.
- **Keep this file current:** when a cut bogs, chatters, packs chips or leaves a mark, add the lesson here.

### Travel between cuts **(Jonas)**

- Don't waste time in air: op1-top (2026-11-17) spent about 10 of its 40 min feeding down through air from Z34
  and returning over the full 134 mm between one-way strips.
- Set `"stay_down": true` on the setup (rCAD `tighten_links`): with the stock simulated, the tool travels between
  cuts only as high as the stock still there needs (+1 mm), stays down at depth through cleared space or past
  the stock's end, and rapids down to 1 mm over the stock before an entry, feeding only the rest. Tool changes
  and speed changes keep the full retract.
- **Climb by default; two-way only for open-slab straight roughing (Jonas, 2026-11-18).** Every pass is climb
  by default and always for finishing; laps round the part are climb only (they have no air return to save).
  Two-way (every other pass conventional) is allowed ONLY for roughing an open slab with straight passes (e.g.
  taking the top off the bar), where the plan shows it saves time over one-way passes with stay-down returns,
  and with stock left for a climb finish. Report the time of both and which was picked.
- **Rough from the power budget (rCAD `power_target`, branch power-target).** Give adaptive roughing a target
  (default 650 W at 9k, caution 850 W; 12k: 565 W, caution 684 W) and a cap (`power_cap`, the caution): rCAD
  picks the stepover so the steady cut takes the target at the feed, and lowers the feed only where the
  engagement rises (corners, entries), instead of narrowing the whole op. Use F3000 (the machine's max) and
  chip thinning for the feed; depth per level stays 5–7 mm at 9k (chip packing, Jonas), not the full flute.
  Climb by itself doesn't raise the removal rate (power per mm³ is about the same either way): the gain is in
  using the budget and in cutting less air.
- Report the air time per operation in the review (rapids and feed moves not in material) and check the
  simulation shows no rapid into stock (`problems`).
- **Finish one region before moving to the next (Jonas, 2026-11-18).** Within an operation, group the cuts by
  region and finish one area (all its depth levels) before travelling to the next, taking the nearest area
  next. Don't bounce around the part: on op1-top the adaptive steps hopped end to end and nearly all the time
  was air. rCAD's `stay_down` now orders the cuts this way (`order_by_region`): a cut waits only for earlier
  cuts that overlap its area (so depth levels and rough-before-finish hold), and keeps its direction (climb
  finishes stay climb). Report the long links (moves over ~20 mm between cuts) per operation alongside the
  air time, before and after.

## Checks before handing over

0. **Never hand over a program without the SIM OK stamp.** rCAD's `export_gcode` simulates the exact
   toolpaths it writes and refuses when the simulation finds any problem; a clean program carries
   `(SIM OK: 0 problems in rCAD's stock simulation of these toolpaths, hash …)` under its title.
   `allow_problems` only writes a `<name>.UNSAFE.nc` to look at — never hand that over. After the
   post-processing scripts (pauses, dwells, Find stock), run `verify_gcode` on the final file: it simulates
   the file's own moves on the setup and must say `ok`. Hand over only that file, from that run: op2-bottom
   9080c8d was picked up from a different rCAD run than the one that simulated clean.
1. `simulate_cam` for every setup reports no problems. Read the following for each op, and quote them in
   RUN.md:
   - time;
   - air %;
   - peak spindle load %;
   - worst load and where;
   - chatter;
   - chip fill;
   - anything the finish passes leave rough (`unfinished`).
2. Fixtures and jaws aren't hit. Nothing goes below Z5.0 beside the jaws.
3. Each program runs to the end in the rcnc simulator:
   - `RCNC_JOB=file.nc cargo test --release -p cnc-machine runs_a_job_file -- --ignored`;
   - with `RCNC_STOCK`/`RCNC_BORES` set as the job needs.
   - a plate bolted to the bed (`Z_REFERENCE Table`): `RCNC_ON_TABLE=10`; a side that keeps the work zero of
     the one before (Find bores only): `RCNC_G54=0,0`; a long program: `RCNC_MAX_S`.
   This catches probing, tool change and soft-limit problems.
4. The program header lists every tool with its stick-out. The setup sheet (`export_setup_sheet`) is beside
   the program (`<name>.html`).
5. RUN.md says:
   - how to set the vise (which hole) and what to clamp;
   - the tools and their stick-outs;
   - each op's steps, times and spindle peaks;
   - where the chip pauses are and what to do at them;
   - how each op is located;
   - the checks above.
6. Show the result:
   - renders or simulation pictures of the toolpaths and the finished stock;
   - an HTML playback of op 2 if it's 3D (`~/dmc2/stand/websim`).

## rCAD workflow that has worked

- Write a Python `cam.py` that builds the `rcad run` JSON (`cam.json`): open the part document, import the
  library, `create_cam` per setup, `cam_tool`s, `cam_op`s, `simulate_cam`, `render_cam`, `export_gcode`,
  `export_setup_sheet`.
- A later setup inherits the earlier setups' stock automatically, so op 2 sees what op 1 cut.
- **Several setups in one program (two vise stations):** the op 1 setup leads an rCAD *job*.
  - `create_cam` takes `with: ["<op 2 setup>"]`. Each setup keeps its own `on_table`, stock, fixtures and
    `work_offset` (1 = G54, 2 = G55, …).
  - `export_gcode`, `simulate_cam`, `export_setup_sheet` and `export_cam_simulation` on the lead do the whole job
    in one file: tools grouped across stations, and one simulation with both stations on the machine.
    `stations: [...]` keeps only some (first and last cycles).
  - It needs rcnc with per-work-offset Z references (PR 14).
  - Use a machine model with both vise stations' jaws closed (see `jobs/ingot-slider/vise_machines.py`).
  - Set each setup's `on_table` z so that its stock box bottom (which for op 2 includes op 1's facing) is where it
    sits on the vise.
  - Example: `jobs/ingot-slider/cam.py`.
- Run it with `~/src/cad-rust-app/target/release/rcad run cam.json > out 2> err`. Every tool call prints a
  JSON line; summarise them with a small script (see `jobs/phone-stand/adaptive-handoff/variants/rep.py`).
- Try settings as variants of the same JSON, one simulation at a time. Keep the ones that win and say why.
- Examples:
  - `jobs/phone-stand/` (with `adaptive-handoff/` for the scripts);
  - `jobs/ingot-slider/` on `mill/ingot-slider` (~/dmc2/slider);
  - `jobs/dmc2-testpart/`.
