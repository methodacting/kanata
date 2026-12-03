# Vimputer control protocol

Build Kanata with Cargo's `vimputer_control` feature. The build disables the TCP server, `--port`, `-p`, and the TCP message subcommand. Enabling `cmd` in the same build is a compile error.

## Start a service or engine

- **macOS service.** Launch the executable with `--control-socket PATH --client-requirement REQ --staged-dir DIR`. The socket directory and canonical ancestors must be root-owned and writable only by root. A sibling lock guards the socket path. The service checks each peer's kernel audit token against the startup code-signing requirement through Security.framework before reading a command. Use a requirement identifying the intended client and signer. A failed check closes the connection. The service starts without an engine and uses the same executable for its child.
- **Direct engine.** On Linux or macOS, create a connected Unix stream socketpair and start Kanata with `--control-fd N --staged-dir DIR --cfg build/main.kbd --nodelay --no-wait`. Inherit exactly one endpoint as FD `N` (at least 3). The endpoint is the credential. The engine marks it close-on-exec and starts its normal input backend. Its initial build ID is the stage-relative config path and its generation is `null` until its first successful `install`. The direct adapter parks by stopping and reaping the engine and resumes by starting a fresh one.
- Validate a staged config without opening hardware or a transport using `--check --staged-dir DIR --cfg build/main.kbd`. The Windows inherited pipe is deferred.

## Framing

Each frame is one UTF-8 JSON object followed by LF. Requests, including LF, must fit in 16,384 bytes. An oversized or unterminated line closes the connection. Each request supplies an unsigned 64-bit `id`. Use distinct IDs for outstanding requests. Replies include their request ID. Events share the stream and can interleave with replies. One authorized client at a time can connect to the service. Disconnecting the client leaves a running child alone. A slow client can be disconnected.

## Service lifecycle

### Resume

```json
{"id":1,"verb":"resume","path":"build-7/main.kbd","build_id":"build-7","generation":7,"hold":["app-safari"]}
{"type":"ok","id":1,"status":{"state":"running","pid":1234,"build_id":"build-7","generation":7,"active_layer":"base"}}
```

When parked, the service starts a child with the requested initial config over its own inherited socketpair. It sends the child `install` with the supplied path, build ID, generation and hold list, then relays the reply. The new child waits for that install before starting input. If already running, the service sends `install` to the existing child. The successful reply confirms the install. Device discovery and seizure follow the stock input backend.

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

A direct connection accepts `install` and `status`. The service relays them to its running child. When parked, it answers `status` itself and returns an error for `install`. Use `resume` with the desired build to start again.

### Install

```json
{"id":3,"verb":"install","path":"build-8/main.kbd","build_id":"build-8","generation":8,"hold":["vim-mode-visual","app-safari"]}
{"type":"ok","id":3,"status":{"state":"running","pid":1234,"build_id":"build-8","generation":8,"active_layer":"base"}}
```

`build_id` is a nonempty client-supplied string. `generation` is a client-supplied unsigned 64-bit integer that Kanata reports verbatim. `hold` is a required array of `defvirtualkeys` names in the new build. Kanata presses them in list order and ignores repeated names. Use `[]` to load the layout with all virtual keys initially clear.

`path` is stage-relative or absolute underneath the canonical stage. Top-level includes and zippychord dictionaries resolve relative to the main config or under the same absolute stage root. Kanata opens regular files through its stage directory handle and rejects parent traversal and symlinks inside the stage. Inline `defchordsv2` is supported. Its file include form is disabled. Publish complete builds before installing them.

Install takes the engine lock through parsing, validation, releasing prior outputs, replacing the layout, clearing transient state, pressing the requested virtual keys, and queuing the reply. A parse failure or unknown `hold` name leaves the running build and generation in place. Input waiting for the engine lock sees the new layout with those presses already applied. This also applies when reinstalling the same path with a different hold list.

### Status

```json
{"id":4,"verb":"status"}
{"type":"ok","id":4,"status":{"state":"running","pid":1234,"build_id":"build-8","generation":8,"active_layer":"base"}}
```

Running status includes the engine PID, installed build ID, generation and active layer name. Parked status is `{"state":"parked"}` and has no engine or loaded build.

### Errors

```json
{"id":5,"verb":"SetMouse","x":1,"y":2}
{"type":"error","id":5,"error":"invalid or unsupported request"}
```

`id` is null when Kanata cannot decode a request ID. Extra fields and unsupported verbs are rejected. There are no subscription, virtual-key, mouse-position, or file-reload requests. The controlled config parser also refuses `lrld`, `lrld-next`/`lrnx`, `lrld-prev`/`lrpv`, `lrld-num`, `lrld-file`, `setmouse`, and `set🖱`.

### Engine events

```json
{"type":"message_push","generation":8,"message":["t3",["argument","value"]]}
{"type":"layer_change","generation":8,"active_layer":"navigation"}
```

An authorized connection automatically receives push messages and layer changes. Each executed `push-msg` emits one event. Its payload is an array of strings or nested arrays. Each engine event carries the generation of the layout that produced it, including `null` for the direct engine's initial layout before `install`. The successful `install` or `resume` reply precedes events from that install. The service relays engine events. Events go to the current client without replay after disconnect. On reconnect, request `status` for the current snapshot.
