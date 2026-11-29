# Writing CAM for the DMC2: guidelines for agents

This is for an agent making rCAD CAM and rcnc programs for Jonas's DMC2 mill. The rules marked **(Jonas)** are
his own and are not up for trade-offs. Everything else comes from parts already run on this machine (the test
part, the phone stand, the ingot slider, the lock rings). Where a rule here and a job's own RUN.md disagree, the job wins.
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
- **The mill PC builds rcnc from `main`** (85aec9d on 2026-11-29; the old `mill/2026-11-14` and `mill/<job>`
  branches are history). It is only rebuilt when Jonas says so, and rcnc is never launched remotely.
- **Job files** go in `C:\src\rcnc\jobs\<job>\` on the mill PC, copied there only when Jonas asks, with the
  SHA-256 of every file checked after the copy. Move a replaced program into a subfolder, don't delete it, and
  tell Jonas to reload it in rcnc. The job's RUN.md stays with its `cam.py` on netdash (`~/dmc2/<job>/`).

## The machine

| Item | Value |
|---|---|
| Travel | X 343, Y 234, Z 150 mm. +Y moves the bed back. |
| Feeds | Cutting feed at most 3000 mm/min. Links and rapids are posted at 5000 (X, Y and Z); rcnc's own axis limits are X/Y 8000, Z 6000 mm/min at 2000 mm/s². |
| Tool changes | Manual, **ER20** (30 mm hex nut, shanks up to 13 mm). No tool changer in use yet: a nut-spinning tool rack is being built (~/dmc2/atc-rapid). |
| Spindle | 2.2 kW 220 V spindle (2-pole, 400 Hz at 24k) on an H100 VFD that outputs only 110 V. **The VFD's F004 (reference frequency) is 150**: full torque up to 9000 rpm, weaker above (the 110 V ceiling). **9k is the strong speed** (2026-11-18): see the table below. At 24k it carries only about 450 W. Max 24 000 rpm. |
| Coolant | Flood, low pressure. Throws chips poorly out of deep pockets, and thin light chips worst of all **(Jonas)**. |
| Controller | rcnc (the rCAD post is `rcnc`). Mach3 macros don't apply. |
| Board | BlueSkyT USB. The probe and the tool setter share input 11, so rcnc refuses M3 with the probe loaded. |

The rCAD machine block is the `M` dict in a job's `cam.py`:

```json
{"name": "DMC2", "model": "DMC2", "travel": [343, 234, 150], "max_feed": 3000, "link_feed": 5000, "rapid_z": 5000,
 "tool_changer": false, "spin_up": 4, "spindle_power": 2600, "spindle_efficiency": 0.43, "spindle_rated_rpm": 9000,
 "spindle_above_rated": 0.76, "spindle_never_exceed": 0.85, "spindle_caution": 0.76}
```

Use `"post": "rcnc"`, `"rapid_rate": 5000` and `"probe": {"z_reference": "Vise"}` with `create_cam`, and `"stay_down": true` (rCAD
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
- **Metal removal rate (24k only, superseded for roughing):** the old limits were 14–15 cm³/min, never over 18,
  never over 550 W by rCAD. They belong to the 24k table above. Roughing now runs at 9k from the power budget
  (650 W target, 850 W caution: see Travel between cuts); the 24k numbers still bound anything cut at 24k
  (≤ 400 W).
- **Beyond a proven cut:** any cut past one that has already run fine needs rcnc's **bog guard** armed. Put
  `(RCNC REQUIRE_GUARD)` in the program: it holds the feed when the heard speed sags, and Cycle Start refuses
  without it.
- **Older points disagree:** the test part's 4.65 × 3 and the phone stand's 1 × 12.5 ran although the model
  puts them above the measured pull-out. Don't plan on them until that's understood.

## Tools (all carbide) **(Jonas)**

The tool library was rebuilt from scratch on 2026-11-21: project files `tools/dmc2-tools.csv`, on netdash
`~/dmc2/tools/dmc2-tools.csv`. It holds **geometry only**: no feeds (rCAD suggests them for the stock) and
**no stick-out** (set it per job on each `cam_tool`). Everything is carbide unless noted.

| T | Tool | Notes |
|---|---|---|
| T1 | ALUMINUM chamfer 90 (6.35) | Chamfers and deburring. Use a tip offset so it cuts with the cone, not the weak tip. |
| T2 | 1 mm 4F flat, 3 mm flute, Ø4 shank, 50 OAL | |
| T3 | 1/8 in 4F flat, 3/8 flute, 1-1/2 OAL | dark grey coating |
| T4 | 1/4 in 4F flat, 3/4 flute, 2-1/2 OAL | dark grey coating |
| T5 | 1/4 in 3F DLC LONG, 1 in flute, 2-1/2 OAL | |
| T6 | 1/4 in 4F bull nose R0.04 in (1.016), 3/4 flute, 2-1/2 OAL | dark grey coating |
| T11 | 6 mm 2F ball | Always run at **24 000 rpm / 3000 mm/min**: it barely cuts. |
| T12 | 2 mm 2F ball (R1), Ø4 shank, 50 OAL | copper coating; 4 mm flute is a guess |
| T13 | 3 mm 2F ball (R1.5), Ø4 shank, 50 OAL | gold coating; 8 mm flute is a guess |
| T14 | 4 mm 2F ball (R2), 8 flute, Ø4 shank, 50 OAL | gold coating |
| T21 | 6 × 1 T-slot, 4F, Ø2.5 × 8 neck, Ø6 shank | copper coating |
| T22 | 6 × 2 T-slot, 4F, Ø2.8 × 11 neck, Ø6 shank | neck Ø and shank from the old Fusion entry |
| T23 | Ø4 45° dovetail, 4F, Ø2 × 6 neck, Ø4 shank | real dovetail shape from rCAD PR 170 (until then a 1 mm slot cutter) |
| T24 | 3 FLUTE DLC 1/4 (6.35, 19.05 flute) | The roughing/finishing end mill. DLC coated, so good in aluminium. |
| T31–T34 | NFC single-profile 60° thread mills Ø2.35 (0.5–0.7), Ø3.15 (0.5–0.8), Ø4.0 (0.5–1.0), Ø4.8 (0.5–1.5 pitch) | set the pitch per job |
| T41–T44 | SpeTool tapered balls R0.25/0.5/0.75/1.0 at 5.12/4.16/3.2/2.24° per side, 1/8 shank, 15 flute | TiAlN; rCAD diameter = 3.175 (shank) |
| T99 | YIDOFENG 3D touch probe, stick-out 40 | Ø2 ball, 12 mm reachable stylus. NPN-NO. |

- **Library:** import with `import_tool_library` on `dmc2-tools.csv` and `"material": "carbide"`. Old jobs
  still point at `~/dmc2/tools/fusion-library.csv` (T1/T11/T24 only); leave it alone.
- **Tool ids:** `cam_op` matches tool **ids** before numbers, so add tools in a fixed order. In the slider
  job the chamfer mill had to be added first to get id 1.
- **Stick-out:** put it on every tool. The program header writes it, rcnc's tool change window shows it,
  and the deflection and chatter models depend on it. Use the shortest stick-out that clears the part and
  the jaws, and check the ER20 nut (34 mm across, 19 tall) against the highest feature when the tool is at its lowest.
- **Alarms:** 24 000 rpm in aluminium flagged chatter on the slider, so 22 500 was used. Follow the
  simulation's `best_rpm` advice. Treat the "479 m/min, burnt tool" warning as known for these tools.

## Workholding **(Jonas)**

- **Vise:**
  - A two-station vise clamped on the fixture plate: the **centre block is the fixed jaw of both stations**.
    Right station: fixed jaw on the part's −X side. Left station: fixed jaw on its +X side. It closes along X.
  - The parts sit on the vise's **built-in parallels**, and Z0 is the part's bottom on them. That is rcnc's
    "Vise" Z reference, 40.610 below the tool setter's top.
  - The right station's jaws grip the bottom **4.7 mm**; the left station's were cut on 2026-11-26 and grip
    only **3.33 mm** at the faces. Beside the jaws, keep the tool at least 0.3 mm over them (**Z5.0** right).
  - The moving jaws sit about 1.9 mm off along Y from the fixed ones, so a moving bar's end can be within
    0.2 mm of a pass run along a 100 mm block's end: keep such passes above the bars or between them in X.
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
- **Shims in the program:** a program whose work stands on shims carries one `(RCNC REQUIRE_SHIM: <station>: <which shims>)`
  line per station that uses them. Cycle Start from Idle then asks "Shims in?" and starts only on "Shims are in"
  **(Jonas, 2026-11-26)**. Without the shims the work sits lower and every cut goes that much deeper: the Eclipse
  car's op 1 ran without its 1.67 mm shims and cut 1.37 mm off both left-station jaws (the left station now grips
  only 3.33 above its ledges at the faces). rCAD's posts list the shims as `fixture … shim …` header lines;
  `mark_shim.py` (jobs/ingot-slider) turns them into the REQUIRE_SHIM lines for the stations the program runs.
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
- **Remove as much material as possible in op 1, so op 2 has as little work as possible (Jonas, 2026-11-29).**
  Op 1 has the strong hold (the vise on solid stock); op 2 holds a finished, often thin part, in soft jaws or
  on little grip, and must cut light.
  - In op 1, rough everything the holding allows: down to the jaw clearance (Z5.0) outside the part, through
    pockets and holes, the lanes between parts, and the stock's ends. Leave the carrier only as thick as it has
    to be to hold the part and carry op 2's reference features.
  - Don't raise op 1's roughing floor to solve some other problem without counting what it hands to op 2: the
    rings' carrier slab went from 6.1 to 8 mm to lift an end-trim pass over the jaw bars, which gave op 2 a
    third more to remove, in printed jaws.
  - Report what op 2 is left with (volume and time) in the review.
- **Soft jaws (3D printed or cut): lessons from the lock rings (Jonas, 2026-11-29).**
  - **The pocket must be open along the vise's closing direction.** Sweep the part's outline towards the gap
    between the jaws, so each jaw slides on and off the part and bears only on faces that look at it. The
    first ring jaws copied the whole lobed outline: 0.49 mm of undercut a side, the rings only dropped in from
    above, the jaws stopped on the lobes without clamping, and the block pulled out in op 2.
  - **Check it before printing:** slide the jaw off the part along X in shapely; any overlap means it traps.
    Also close it 0.1 past touching and look at how much of the outline bears.
  - **The vise closes along X**, and rCAD's automatic `cam_soft_jaws` assume Y: draw the jaws yourself.
  - **Ask which station they fit.** The ring jaws only go in the left station.
  - **Power limit in 3D printed ABS soft jaws (Jonas, 2026-11-29): target 150 W, cap 200 W, stepdown at most
    1.5 mm** for everything cut while only the printed jaws hold the part (`power_target=150, power_cap=200`
    on the roughing; finishing and facing passes stay under the same cap). This replaces the usual 650 W
    target / 850 W caution there. The rings' block pulled out at 300 W / 2.4 mm, though in jaws that could
    not clamp; 150 W is the starting number and is not yet proven by a finished part, so update it after the
    first clean run. Leave op 2 as little as op 1's holding allows.
  - A part in printed jaws can sit turned: see the two reference features under Locating each setup.
- **Before changing an earlier op, ask whether parts have already been cut with it.** Once they have, that
  op is frozen and only the later ops may change (the rings' op 1 was re-posted after every block had run).

## Locating each setup

- **Op 1:** `T99 M6`, then `(RCNC Z_REFERENCE Vise)`, then
  `(RCNC FIND_STOCK SIZE=x,y,z AT=x,y,z TOL=… DEPTH=… KEEPZ=1)`.
  - Find stock touches the top and both sides at DEPTH below the top. DEPTH must be within what the stylus
    can reach: 10 mm, not 20.
  - **Prefer `VISE=-1` (right station) or `VISE=1` (left)**: rcnc moves over the stock by itself from the
    saved vise location (Find vise location on the Probe page) and takes X from the fixed jaw the stock lies
    against. `JAWAT=x` names the work X of that jaw when it isn't the stock's own face. With `VISE=`, X is
    always set from the jaw, so use it only where the part really is located by the jaw.
  - `JAWX=-1 JAWZ=` (touching the jaw beside the stock) is the older way and only works when the stock is
    shorter than the jaws.
- **Op 2 starts with Find stock, then the precise feature probe (Jonas, 2026-11-18).** After the flip the
  op 1 work offset no longer fits (the gauge sat 4.5 mm over in X and 5.8 mm in Y), and Find bores alone came
  down on the top beside the bore. So: `FIND_STOCK ... KEEPZ=1` for a coarse X/Y, then `FIND_BORES` (or the
  notch probe) for the exact one. The header comment tells Jonas to jog the probe over the middle of the part;
  Find stock finds the sides only if it starts within about 8 mm of centre.
  - **The Find stock SIZE is what op 1 really left at the height the probe touches**, not the nominal bar:
    the gauge's bar measured 119.04 long there against 120.45 in the job (one sawn end was 1.25 mm out over the
    height) and Find stock refused twice. rCAD (PR 156) now takes the size from op 1's simulated stock; sawn
    ends still are not square, so ask Jonas for a measurement at that height or give TOL 1.5.
  - **Rotation:** Find bores reports the part's turn. The gauge sat -0.094 deg
    (about 0.16 mm per 100 mm, probably the vise's squareness to Y), which put about 0.07 mm of step at the
    ends of the walls. rcnc PR 18 (work-rotation) compensates it: after Find bores the program's X/Y turn
    with the part about the work origin for the rest of that program (`ROTATE=1`, the default when `ROT=` is
    given; `ROTATE=0` only checks). `ROT=` stays the most allowed. It shows as "Rotated x°" beside G54, is
    logged as "rotation applied", goes in the cut log, and clears at M30, Stop, a new program or new probing.
    G53 moves are never turned; G92 / G10 L20 X/Y are refused while turned. This is in the mill PC's build
    (checked 2026-11-29).
  - The probe's sizes are not measurements yet: it read bores about 0.05 mm large (8.045 / 8.055 for 8.000)
    and a 50.3 mm block 50.03 to 50.10 wide (2026-11-28). rcnc now has a Calibrate probe wizard on the Probe
    page (ball size in X and Y, and a Z offset against a trusted Z reference); until Jonas has run and saved
    it, expect those errors. Centres are not affected. Taking Z from a probed face needs the Z offset saved.
- **Op 2: locate from a feature op 1 cut, before roughing.**
  - **(Jonas)** Prefer a small **notch op 1 cuts into the carrier** (stock op 2 removes) over bores or other
    features in the finished part.
  - Probe it before any roughing, so nothing has to be re-located later.
  - Use `(RCNC FIND_BORES A= B= D= TOP= DEPTH= TOL= ROT=)` for two bores, and `(RCNC PROBE_Z …)` for a Z
    face. There is no slot/notch probe yet; ask for one in rcnc when a job needs it.
- **Always give op 2 two reference features that op 1 cut (Jonas, 2026-11-29).** Every two-op job gets them,
  planned in op 1 from the start, not added when op 2 turns out to need them:
  - **What:** two drilled or bored holes through the carrier, or notches cut into the carrier's side. They
    must be reachable by the probe after the flip, and cut by op 1 in the same setup as the part, so they
    carry op 1's X/Y exactly.
  - **Two, far apart:** one feature gives X/Y only. Two give the part's rotation as well, and in 3D printed
    soft jaws the part is likely to sit turned. Put them as far apart as the part allows and use them with
    `FIND_BORES ... ROT=` so the program turns with the part.
  - **Plan the tool for it:** a through hole needs the stick-out to clear the part's top (the lock rings'
    through bores were dropped because the collet nut met the ring tops at T24's 24 mm stick-out; the answer
    was to plan a longer stick-out or a notch in the carrier's side, not to do without).
  - **Don't fall back on these**, all tried on the lock rings (2026-11-28/29):
    - Raw stock faces or sawn ends: not square, and not where op 1 put the part.
    - A band op 1 trims on the block's ends below the roughing floor: after the flip a lip of raw stock sits
      above the band and the probe meets the lip first (it read 100.42 where the band was 99.7).
    - X from the saved vise location plus the printed jaw's dimensions (`VISE= JAWAT=`): it was 0.44 mm off
      the probed block centre. Fine as the place to start probing from, not as the work offset.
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

- **At most 3 cutters per operation** **(Jonas)**: every change is by hand.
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
- **Rough from the power budget (rCAD `power_target`, in master).** Give adaptive roughing a target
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
- Run it with `~/t3/rcad/cad-rust-app/target/release/rcad run cam.json > out 2> err` (the current master
  build; `~/src/cad-rust-app` is an older checkout). Every tool call prints a
  JSON line; summarise them with a small script (see `jobs/phone-stand/adaptive-handoff/variants/rep.py`).
- Try settings as variants of the same JSON, one simulation at a time. Keep the ones that win and say why.
- Examples:
  - `jobs/phone-stand/` (with `adaptive-handoff/` for the scripts);
  - the ingot slider, `~/dmc2/slider` (rcnc branch `mill/ingot-slider-vise`);
  - the lock rings, `~/dmc2/atc-rapid/ringcam` (soft jaws, `VISE=`, a `params.py` shared by the scripts);
  - `jobs/dmc2-testpart/`.
