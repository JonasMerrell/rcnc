# Proposal for rCAD's rcnc post: an explicit op marker

For the rCAD threads (`~/t3/rcad/cad-rust-app`, `src/cam_post.rs`, `gcode_job`). rcnc has no hard
dependency on this. It works today without it.

## Today

rcnc's op index (Program page → Operations) finds ops from what the post already writes:

- `(<op name> - <kind label>)` after a blank line, at the start of every **toolpath**. The kind label
  must be one of `OpKind::label`'s values.
- An op starts earlier when the lines before it belong to it. That covers its station switch
  (`(station N: …)`, `G53 G0 Z0`, `G5x`, `(RCNC Z_REFERENCE …)`), a `(PAUSE before …)` … `(END PAUSE)`
  block, and a `(BORES PAUSE)` … `M0` block written straight before the header.
- Files that aren't from rCAD are split at their M6 lines.

This works on every file in `jobs/`, but it guesses in three places:

1. **The header is per toolpath, not per op.** An op with two toolpaths writes its header twice. rcnc
   merges repeats with the same name in the same station. Two different ops with the same name, one after
   the other, would merge too.
2. **The kind list is copied from rCAD.** A new `OpKind`, or a renamed label, makes rcnc stop seeing that
   op's header. Its lines then fold into the op before it.
3. **The lines that belong before the header are recognised by shape.** That covers the station switch
   and the two pause forms. Any new setup block the post writes before an op's header would be left in
   the previous op.

## Proposal

Once per op, at the first line that belongs to it (before its station switch and its pause), write:

```
(RCNC OP <op name> - <kind label>)
```

For example:

```
(RCNC OP Probe carrier bore A - Probe)
(BORES PAUSE)
M5
M9
(MSG,Blow the chips out of the two carrier bores …)
M0
(Probe carrier bore A - Probe)
…
```

- Write it once per op, at that op's first toolpath in the job order. If the job order comes back to an op
  later (multi-station jobs can), write it again there.
- Keep writing the existing `(<name> - <kind>)` header. Other controllers and people reading the file use
  it.
- Names go through `comment()` as now: ASCII, no parentheses.

rcnc already reads this marker. When a file has any `(RCNC OP …)` lines, they alone delimit the ops and
the guesses above are skipped (`machine::runfrom::split_ops`, test `rcnc_op_markers_win`).

## What rcnc does with ops (for context)

- **Index:** each op's name, tool, line range and estimated time, and which op is running.
- **Start from an op:** rcnc rebuilds the modal state at the op's first line: tool and TLO, work offset
  and its Z reference, units, plane, distance and feed modes, F, S and spindle direction, coolant, and
  G61/G64. It writes a start-up: the tool change through rcnc's own M6 routine if the wrong tool is in,
  then `G53 G0 Z0`, the spindle up to speed, a rapid over to the op's first X/Y, then down to the Z the
  program travels at.
- **Run only this op:** the same start-up, then the op, then `G53 G0 Z0`, M5 and M9 at its end.

Nothing more is needed from the post for that. The one assumption worth keeping is the one it already
meets: every op starts with the tool in the air (`G0 Z<safe>` before the next header).
