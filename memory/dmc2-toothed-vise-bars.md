---
name: dmc2-toothed-vise-bars
description: New toothed replacement insert bars for the DMC2 two-station vise (design job opened 2026-11-26): Jonas's direction, options A/B/C, files, open questions
metadata:
  type: project
---
- Started 2026-11-26 after the left-station jaw cut (see [[dmc2-vise-geometry]]). Jonas: "I want bars with teeth." Then: "We can use the dovetail cutter to do it. It will be a stepped bar. It will be a total new bar."
- Vise is very likely the **Saunders Machine Works Gen3 Modular Vise, M12 dual station** (CAD part names match SMW's kit list; Gen3 inserts use M5). Not confirmed with Jonas. SMW sells no toothed Gen3 insert bar; the nearest is "Castle Grip" (hardened toothed clamp pieces, about $20 each, STEP on SMW's Gen3 page) which mounts beside the bars instead of replacing them.
- Bar facts read from vise.step: 12.7 x 95.5 x 8.7. It sits in a 12.7-wide pocket, 4.57 deep below the ledge, so the ledge is the pocket's front wall (1.9 wide). 4 vertical M5 SHCS: counterbore Ø8.73 x 4.84 deep, then a Ø5.25 hole; centred 6.35 from the face. The moving jaw body backs the bar up to 2.48 below its top, so the back face must stay flat; toothed/smooth flippable bars don't work.
- Options (rCAD `~/dmc2/cad/toothed-bars/toothed-bars-options.json` + `-ABC.step`, renders + section.png in the same folder). Bar frame: face x=0, vise ledge z=0.
  - A: 1.8 x 1.0 step lip sitting on the vise ledge; 2 lengthwise pull-down grooves by T23 (floor 1 deep, 45° roof, pitch 1.25); smooth land 3.25..top for probing.
  - B (recommended): A plus T1 cross V-grooves at 2 mm pitch, giving pyramid pull-down teeth. Needs a 3rd op with the bar on its back.
  - C: no step, 3 T23 grooves from the ledge up.
- Known detail: a 1.0 deep groove leaves only ~1.0 wall to the M5 counterbore. Planned fix: 0.7 deep teeth.
- Probing: Find vise location face_depth 2 lands in the teeth. Set it to about 0.6 (the land), then re-run Find vise location after fitting the bars (needed anyway with new bars).
- Waiting on Jonas: which vise; measured cut step; both stations or left only; material; step height (1.0? match the 1.67 shims?); A vs B vs C. Nothing programmed.
- Related: [[dmc2-vise-setup-preferences]], [[dmc2-find-vise-location]], [[dmc2-dovetail-cutter]]
