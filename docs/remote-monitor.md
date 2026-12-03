# Run journal and remote monitor

rcnc keeps a journal of every program run and can serve a web page of the machine and of past runs,
and take files uploaded from it.

## What it can't do

The monitor **can't touch the machine by construction**. The `monitor` crate never gets the controller's
handle or command channel. It receives snapshots through a `SnapshotTap`, which the controller thread
offers with `try_send` and never waits on, and it has no channel back. The server answers `GET`/`HEAD`,
plus `POST /api/uploads/<name>`, and returns `405` for anything else.

There is no feed hold, stop, start, load, offset, wear or file editing on it. An upload is only saved as a
new file; it is opened at the machine. A feed-hold button would be a separate, deliberate change.

## Journal

`<data folder>\runs\<UTC time>-<program>.jsonl` (`%APPDATA%\rcnc\runs` on the mill PC,
`...\rcnc\sim\runs` for `--sim`). It holds one JSON object per line, with `t` (unix seconds) and `ev`. Next
to each journal is `<same name>.nc`, the exact program text that ran.

- **Written as it happens.** Each record goes straight to the file in a single write, so a crash or kill
  of rcnc loses nothing already written. The file is synced to disk at most 1 s after a record, and at
  once for an alarm, an E-stop, a crash note and the run's end. If a power cut leaves the last line
  half-written, the reader skips that line and flags the run.
- **Records:**
  - `run_start`: program name and path, an FNV-1a hash, the tool table, work offsets, G92 and the
    persistent parameters, position, ops, a machine summary and the full config.
  - `op_start` / `op_end`, from the op index.
  - `lines`: the executing lines seen, at most every 0.5 s and always before any other record.
  - `tool_change`, `tool_measured` (length and wear), `tool_length_offset` (G43 TLO and wear) and
    `comp_wear`.
  - `spindle_command`, plus `spindle` once a second while it runs: commanded rpm against the VFD's
    rpm, Hz, A and VA.
  - `override`, `adaptive_feed`, `hold`, `pause` / `resume` (M0, M6), `probe`, `input` (home switches,
    probe and E-stop changing), `alarm`, `estop`, `controller_gap` (the controller published nothing for
    over 0.5 s) and `crash` (the window's panic hook).
  - `log`: every message the controller logs, so the listening and VFD feed holds are in it too.
  - `run_end`: the result (`completed`, `stopped`, `alarm`, `estop`, `disconnected`, `quit` or `crashed`),
    the executing line, the last line done, and the position. `crashed` is written by rcnc's crash
    handler after it has stopped the machine (a panic, or a Windows exception such as a graphics driver's
    access violation, named with its module and offset), or, when rcnc died in a way it couldn't catch,
    by the crash guard process with only the result and a message (see `docs/gpu-crashes.md`).
- Lines are the program's own, 1-based, the same as in the alarms.

### Executing, done and queued

The board reports the line of the segment it is playing, which rcnc works out from its queue count.
That is the **executing** line. rcnc reads ahead up to 200 moves (about 0.25 s of motion queued on the
board). That **queued** line has *not* been cut. The page shows both, labelled.

**Done** means the board has played past that line. The queue plays in program order, so when the
executing line moves forward from `a` to `b`, the lines `a` to `b-1` have run, including short ones that
went by between two polls. The line executing when a run stops is never counted done. After an alarm or
E-stop, restart **at** it, using "From here" on its op or a run from that line.

## Turning the server on

Use Settings → *Run journal and remote monitor* (saved to `machine.json` under `monitor`):

```json
"monitor": { "journal": true, "server": true, "bind": "0.0.0.0", "port": 7351, "token": "<32 hex chars from New token>", "keep_runs": 500 }
```

- It is **off by default**: it opens a new listener on the mill PC's network, which should be a
  deliberate choice made together with a firewall rule.
- It won't start without a token of at least 12 characters. A new token applies at once. The server
  switch, address and port apply the next time rcnc starts.
- To sign in, use any user name with the token as the password (HTTP Basic). Scripts can send
  `Authorization: Bearer <token>`. You can also open `/?token=<token>` once: this sets a cookie and
  removes the token from the address bar.
- Each connection gets its own thread, with a 10 s I/O timeout and at most 32 at a time. Extra
  connections are closed. A stalled client holds only its own thread.

### Windows firewall (mill PC)

Allow inbound TCP on the port only from the reverse proxy host and the LAN, for example:

```powershell
New-NetFirewallRule -DisplayName "rcnc monitor" -Direction Inbound -Protocol TCP -LocalPort 7351 -RemoteAddress <proxy-ip>,<lan>/24 -Profile Private -Action Allow
```

### Outside access

Put a TLS reverse proxy in front of it that is reachable only over the LAN or a VPN, and never forward a
router port to it. With Caddy:

```caddy
@rcnc host rcnc.<your-domain>
handle @rcnc {
	reverse_proxy <mill-pc-ip>:7351 {
		flush_interval -1
	}
}
```

## Uploads

The **Upload** tab sends files to the mill PC: pick them or drop them on it (phone or desktop). On by
default once the server is on (Settings: *Take files uploaded from the page*, applies at the next
start).

- **Where:** `<data folder>\uploads` (`%APPDATA%\rcnc\uploads`), or the folder set in Settings.
- **Only saved:** never loaded, run or used to replace anything. A name already taken is saved as
  `name (2).nc`, so the program open in rcnc (which rcnc reloads when its file changes) can't be
  swapped from the network. rcnc shows each new upload over the program with an **Open** button
  (enabled only when the machine is stopped) and notes it in the log, with where it came from.
- **What:** G-code (`nc tap ngc gcode gc cnc nc1 txt`), setup sheets and drawings (`html htm pdf png jpg
  jpeg svg dxf`), models (`step stp stl 3mf`) and `json csv`. Up to 64 MB a file, and 2 GB in the folder
  (delete old ones by hand). No paths, hidden files, Windows device names or characters Windows refuses.
- **Whole or nothing:** the body goes to a hidden `.part` file and is renamed only once every byte is in
  and synced. A cut-off or stalled upload (10 s with nothing coming) leaves nothing.
- **Signed in, and from the page:** it needs the token (Basic, Bearer or the cookie; not `?token=`) and
  the header `X-Rcnc-Upload: 1`. A page on another site can't add that header without a CORS preflight,
  which the server refuses, so it can't upload with the cookie. From a script:

  ```sh
  curl -u x:<token> -H 'X-Rcnc-Upload: 1' --data-binary @part.nc http://<mill-pc>:7351/api/uploads/part.nc
  ```

## Trying it without the mill

```sh
cargo run -p cnc-monitor --example sim_monitor -- 17351
# open http://127.0.0.1:17351/?token=sim-monitor-token
```

The simulator runs a two-op demo over and over and E-stops every other run partway through the pocket.
