# Vimputer control protocol

Build Kanata with Cargo's `vimputer_control` feature. The build disables the TCP server, `--port`, `-p`, and the TCP message subcommand. Enabling `cmd` in the same build is a compile error.

## Start a service or engine

- **macOS service.** Launch the executable with `--control-socket PATH --client-requirement REQ --staged-dir DIR`. The socket directory and canonical ancestors must be root-owned and writable only by root. A sibling lock guards the socket path. The service checks each peer's kernel audit token against the startup code-signing requirement through Security.framework before reading a command. Use a requirement identifying the intended client and signer. A failed check closes the connection. The service starts without an engine and uses the same executable for its child.
- **Direct engine.** On Linux or macOS, create a connected Unix stream socketpair and start Kanata with `--control-fd N --staged-dir DIR --cfg build/main.kbd --nodelay --no-wait`. Inherit exactly one endpoint as FD `N` (at least 3). The endpoint is the credential. The engine marks it close-on-exec and starts its normal input backend. Its initial build ID is the stage-relative config path and its generation is `null` until its first successful `install`. The direct adapter parks by stopping and reaping the engine and resumes by starting a fresh one.
- **Windows direct engine.** Build the console binary with `winiov2,vimputer_control`. Start it in the interactive user's session with `--control-stdio --staged-dir DIR --cfg build/main.kbd --nodelay --no-wait`. Requests arrive on inherited stdin, replies and events leave on inherited stdout, and diagnostics go to stderr. The engine installs its Windows hook after the first successful install. On control EOF or write failure, it releases tracked output and exits.
- Validate a staged config without opening hardware or a transport using `--check --staged-dir DIR --cfg build/main.kbd`.

## Framing

Each frame is one UTF-8 JSON object followed by LF. Requests, including LF, must fit in 16,384 bytes. An oversized or unterminated line closes the connection. Each request supplies an unsigned 64-bit `id`. Use distinct IDs for outstanding requests. Replies include their request ID. Events share the stream and can interleave with replies. One authorized client at a time can connect to the service. Disconnecting a Unix client cancels its capture. Disconnecting the Windows parent shuts down its direct engine. A slow client can be disconnected.

## Service lifecycle

### Resume

```json
{"id":1,"verb":"resume","path":"build-7/main.kbd","build_id":"build-7","generation":7,"hold":[],"desktop_facts":["app.safari"]}
{"type":"ok","id":1,"status":{"state":"running","pid":1234,"build_id":"build-7","generation":7,"active_layer":"base"}}
```

When parked, the service starts a child with the requested initial config over its own inherited socketpair. It sends the child `install` with the supplied path, build ID, generation, hold list and desktop facts, then relays the reply. The new child waits for that install before starting input. If already running, the service sends `install` to the existing child. The successful reply confirms the install. Device discovery and seizure follow the stock input backend.

Before spawning a child, the macOS launchd service checks the signed Kanata
executable's privacy grants. An error with `error: "input_monitoring_required"`
or `error: "accessibility_required"` means that the named grant is missing.
The service remains parked.

To request a grant from the logged-in user's session, open the same signed
Kanata app bundle with `--request-permissions`. It requests Accessibility
first, then Input Monitoring on a later invocation if still needed. It exits
successfully without reading a config, opening keyboard devices, or starting
a control transport.

Open the bundle with `--permission-check <result-file>` to write
`{"accessibility": bool, "inputMonitoring": bool}` and exit without prompting.

### Park

```json
{"id":2,"verb":"park"}
{"type":"ok","id":2,"status":{"state":"parked"}}
```

The service sends SIGTERM, allows two seconds for exit, and sends SIGKILL if the child is still alive. The service reports `parked` after reaping the child and keeps accepting requests. Park is idempotent. A normal service shutdown also stops and reaps the child.

### Unexpected exit

```json
{"type":"engine_exited","generation":7,"status":{"code":1}}
{"type":"engine_exited","generation":null,"status":{"signal":9}}
```

The service emits one `engine_exited` when it observes an unexpected exit. `generation` is the last generation the service received in a successful reply for that child, or `null` if none was received. `status` contains either the normal exit code or the terminating signal number. The service remains parked until the adapter asks to resume. The adapter owns retry and backoff.

## Engine requests

Keyboard recording is available over the Unix control channel. Windows rejects recording requests.

A direct connection accepts `install`, `status`, `capture_start`, `capture_stop`, `finish_hud_edit` and `set_desktop_facts`. The service relays them to its running child. When parked, it answers `status` itself and rejects the other verbs. Use `resume` with the desired build to start again.

### Install

```json
{"id":3,"verb":"install","path":"build-8/main.kbd","build_id":"build-8","generation":8,"hold":["vim-mode-visual"],"desktop_facts":["app.safari"]}
{"type":"ok","id":3,"status":{"state":"running","pid":1234,"build_id":"build-8","generation":8,"active_layer":"base"}}
```

`build_id` is a nonempty client-supplied string. `generation` is a client-supplied unsigned 64-bit integer that Kanata reports verbatim. `hold` is a required array of `defvirtualkeys` names in the new build. Kanata presses them in list order and ignores repeated names. Use `[]` to load the layout with all virtual keys initially clear.

`path` is stage-relative or absolute underneath the canonical stage. Top-level includes and zippychord dictionaries resolve relative to the main config or under the same absolute stage root. Kanata rejects parent traversal and symlinks inside the stage. Unix opens each component relative to the stage directory handle. Windows opens staged files under the canonical stage and rejects reparse points and alternate streams. Inline `defchordsv2` is supported. Its file include form is disabled. Publish complete builds before installing them.

Install takes the engine lock through parsing, validation, releasing prior outputs, replacing the layout, clearing transient state, pressing the requested virtual keys, and queuing the reply. A parse failure or unknown `hold` name leaves the running build and generation in place. Input waiting for the engine lock sees the new layout with those presses already applied. This also applies when reinstalling the same path with a different hold list.

### Desktop facts

```json
{"id":9,"verb":"set_desktop_facts","generation":8,"desktop_facts":["app.safari"]}
```

`desktop_facts` contains the full set of matching desktop selectors. Each name must be defined in `defvirtualkeys` and begin with `app.` or `touch.`. Install and resume accept the same field and default it to `[]`. A live update requires the current generation and replaces the selectors atomically under the engine lock. An empty array clears them. Switch predicates see them as active `(input virtual ...)` conditions. The update generates no key events and preserves the active layer, held keys, timers, capture and HUD edit sessions.

### Status

```json
{"id":4,"verb":"status"}
{"type":"ok","id":4,"status":{"state":"running","pid":1234,"build_id":"build-8","generation":8,"active_layer":"base"}}
```

Running status includes the engine PID, installed build ID, generation and active layer name. Parked status is `{"state":"parked"}` and has no engine or loaded build.

### Capture

```json
{"id":6,"verb":"capture_start","session":42,"idle_ms":10000}
{"type":"ok","id":6,"status":{"state":"running","pid":1234,"build_id":"build-8","generation":8,"active_layer":"base"}}
{"type":"capture_key","session":42,"generation":8,"key":"tab","code":15,"phase":"down"}
{"type":"capture_key","session":42,"generation":8,"key":"tab","code":15,"phase":"up"}
{"id":7,"verb":"capture_stop","session":42}
{"type":"capture_ended","session":42,"generation":8,"reason":"stopped"}
{"type":"ok","id":7,"status":{"state":"running","pid":1234,"build_id":"build-8","generation":8,"active_layer":"base"}}
```

Both requests take a client-supplied unsigned 64-bit `session`. `idle_ms` is an integer from 1 through 30000. Start requires a successful install and an idle recorder. Stop takes the active session ID and succeeds idempotently when there is no active session. A different active session is an error.

After the start reply, Kanata reports the down and up edges of physical keys before remapping and consumes them before either layout or OS output. `key` is the lowercase Kanata `OsCode` name and `code` is its platform-specific numeric code, including consumer keys. For keyboard and consumer HID usages without an `OsCode` on macOS, the name is `hid:<page>:<usage>` (hexadecimal) and the code is the numeric usage. Mouse input stays on the usual path. Hardware repeats produce no new edges. A release follows the disposition of its press. A key already held before capture releases normally without an event. If capture ends with a key still down, its later release is consumed without an event, including across a new session.

```json
{"type":"capture_ended","session":43,"generation":8,"reason":"expired"}
{"type":"capture_ended","session":44,"generation":8,"reason":"disconnected"}
```

The idle timer starts at acceptance and resets on each captured edge. Explicit stop, park and a successful install end capture with `stopped`. A failed install leaves the session in place. The event carries the generation capture started in, so a successful install can produce the previous generation's `capture_ended` before its reply. If the service loses its child channel during capture, it reports `disconnected` to the current client when the child has sent no terminal event. Closing the client connection returns input to the engine and discards that client's pending capture events. Capture events are delivered only to the owning connection and are never replayed.

### HUD edit

The generated layout switches to an `edit.` layer and sends `(push-msg <token> vimputer-hud-edit)`. The engine removes the marker and includes an `edit_ticket` on the normal message frame. Each edit entry has a new ticket, including repeated entries into the same layer.

```json
{"type":"message_push","generation":8,"message":["t32"],"edit_ticket":3}
{"id":8,"verb":"finish_hud_edit","generation":8,"ticket":3}
```

The request requires the current build generation, the current ticket and an active `edit.` layer. Under the engine lock it consumes the ticket and activates the installed layout's `vimputer-hud-exit` virtual key. The generated key switches to base and sends the layer-end event. This is the pointer equivalent of pressing Escape in edit mode. An acknowledgement follows the exit events.

### Errors

```json
{"id":5,"verb":"SetMouse","x":1,"y":2}
{"type":"error","id":5,"error":"invalid or unsupported request"}
```

`id` is null when Kanata cannot decode a request ID. Extra fields and unsupported verbs are rejected. The control surface excludes subscriptions, arbitrary virtual-key activation, mouse positioning and file reload. The controlled config parser also refuses `lrld`, `lrld-next`/`lrnx`, `lrld-prev`/`lrpv`, `lrld-num`, `lrld-file`, `setmouse`, and `set🖱`.

### Engine events

```json
{"type":"message_push","generation":8,"message":["t3",["argument","value"]]}
{"type":"layer_change","generation":8,"active_layer":"navigation"}
```

An authorized connection automatically receives push messages and layer changes. Each executed `push-msg` emits one event. Its payload is an array of strings or nested arrays. Each engine event carries the generation of the layout that produced it, including `null` for the direct engine's initial layout before `install`. The successful `install` or `resume` reply precedes events from that install. The service relays engine events. Events go to the current client without replay after disconnect. On reconnect, request `status` for the current snapshot.

## Lazy modifier action

`(lazy-modifier lctl)` arms Left Control at its source coordinate. Kanata activates it before resolving the next physical partner and releases it with the source key. Virtual input events leave it armed. The compiler can pair it with a time-limited tap action so the tap deadline and modifier lifetime are independent.
