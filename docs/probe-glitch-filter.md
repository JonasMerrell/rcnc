# Probe glitch filter and the slow-touch median

Two guards against electrical noise on the probe / tool-setter input. Both are in
Settings → Probing (the glitch filter) and Settings → Tool change (the touches).

## Glitch filter (`probing.trip_confirm_ms`, `probing.max_glitches`)

The motion board stops a probe move by itself, on the **first** sample of the
probe input it sees active. rcnc can't filter inside the board, and it only reads
the board's inputs about every 25 ms. So the filter works at the other end: a stop
counts as a touch only once the input has read on **continuously** for
`trip_confirm_ms` with the axis at rest.

- Real touch: the stylus stays pressed, the input stays on, the touch counts after
  the confirm time. Its position is where the board stopped, the first sample of
  the stable run. The confirm time passes with the axis standing still, so it adds
  **no offset** to the reading at any feed. Nothing needs compensating.
- Noise spike: the board stops early, but the input is off again at rest (or goes
  off before the confirm time is up). rcnc logs a glitch and sends the rest of the
  same move, at the same feed, from where it stopped.
- More than `max_glitches` glitches on one move fail it ("a noisy probe input").
- A spike that only rcnc's polls saw while the board kept moving is logged as well,
  and no longer counts as the touch or trips the overrun check.

Defaults: 60 ms, 5 glitches. 0 ms switches the filter off (the first reading at
rest counts, as before). The filter can't be set in single milliseconds: with 25 ms
between readings, anything under 25 ms means one reading. 60 ms means more than two
fresh readings in a row. Each touch takes 60 ms longer.

It applies to every move that stops on the probe: setter touches, work probing
(G31/G38.x, the probing routines, Find stock, calibration) and the guarded
positioning moves.

### Reading the log

```
Probe: glitch 1 on this move (3 since start-up): the board stopped at Z30.5120, 4.211 s into the move, but the input was off again at rest
Probe: touched Z29.9985 after riding through 1 glitch
```

"off again at rest": the spike was shorter than one poll. "on for N ms at rest, then
off": it lasted longer but less than the confirm time. Glitch lines on the real machine
confirm electrical noise. If none show up while readings still scatter, look elsewhere
(the tool's seating, chips on the setter).

What the filter **can't** catch: noise that holds the input on for the whole confirm
time with the axis stopped. That reads as a touch. The slow-touch median below
catches a single bad touch like that.

## Slow touches (`probing.setter.slow_touches`, `repeat_tolerance`)

Every setter measurement (tool change, Tool touch-off, Set Z, empty collet) takes
`slow_touches` slow touches (default 3, at least 2) after the fast search, and logs
them all:

```
Setter touches at Z 30.0000, 30.0950, 30.0010: spread 0.0950 mm, using Z30.0005
Warning: setter touch 2 of 3 (Z30.0950) is an outlier, 0.0945 mm off the others; left out. ...
```

- All within `repeat_tolerance` of each other: the reading is their **median**.
- Otherwise, with 3 or more touches: if exactly one touch disagrees with **every**
  other touch by more than the tolerance, and the others all agree, that one is
  left out with a warning, and the reading is the median of the others (for 3, the
  average of the two that agree).
- Anything else ("readings differ"): the change pauses as before.

With `slow_touches` = 2 it is the old check: within the tolerance, their average.
Calibrate setter and Calibrate probe (Z) still take their own two touches.
