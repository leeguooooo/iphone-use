# iphone-use-mcp

MCP stdio server that wraps the `iphone-use` daemon's agent HTTP API,
giving MCP clients (Claude Desktop, Claude Code, etc.) native tool access
to a real iPhone. The daemon drives the phone through its native XCTest Runner.

## Prerequisites

The `iphone-use` daemon must already be running on the Mac connected to the
configured iPhone. Direct also requires runner and its USB loopback relays:

```bash
iphone-use serve
```

## Installation

The recommended installer puts a release-matched bridge inside the app:

```text
/Users/YOUR_ACCOUNT/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp
```

Every tagged GitHub Release also includes
`iphone-use-mcp-macos-universal.tar.gz` and its `.sha256` file for standalone
installation. Build from the workspace only for development:

```bash
cargo build --release -p iphone-use-mcp
# Binary at: target/release/iphone-use-mcp
```

## Configuration

| Env var | Default | Description |
|---|---|---|
| `IPHONE_USE_URL` | `http://127.0.0.1:44321` | Base URL of the daemon |
| `IPHONE_USE_TOKEN` | _(none)_ | Bearer token / password (omit for open-mode daemons) |
| `IPHONE_USE_MCP_TOOLS` | `all` | Which tools are listed and callable: `all`, `core`, `readonly`, or a comma list of tool names (see [Tool profiles](#tool-profiles-and-annotations)) |
| `IPHONE_USE_MCP_TOKEN` | _(none)_ | With `--listen`: the bearer token HTTP clients must send; required for a non-loopback address (see [MCP over HTTP](#mcp-over-http)) |
| `IPHONE_USE_MCP_PREWARM` | `0` | Set `1` to opt into phone pre-warming on MCP startup/status. Discovery does not contact the daemon by default. |

Each stdio connection has a small bridge process with a single-thread async
runtime. Its HTTP client/pool is created only on the first daemon request;
initialize, tool discovery and idle sessions do not wake the phone. The
device daemon is shared by every client targeting that instance, not started
per conversation. Hosts decide when to launch stdio servers. To share the
MCP process too, use the HTTP listener below; it has two async workers, a
shared HTTP pool, and separate owners/snapshots/runs for each session.

## MCP client config

### Claude Desktop (`~/Library/Application Support/Claude/claude_desktop_config.json`)

```json
{
  "mcpServers": {
    "iphone-use": {
      "command": "/Users/YOUR_ACCOUNT/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp",
      "env": {
        "IPHONE_USE_URL": "http://127.0.0.1:44321",
        "IPHONE_USE_TOKEN": "your-password"
      }
    }
  }
}
```

**Telling resident processes apart** (issue #46): with several agent sessions
open, `ps` shows many identical `iphone-use-mcp` rows. Add an optional
`"args": ["--label", "my-project"]` to the server entry — the tag is ignored
functionally but appears in `ps`/Activity Monitor argv, so each process is
attributable to its session or project.

### Claude Code (project `.claude/settings.json` or `~/.claude/settings.json`)

```json
{
  "mcpServers": {
    "iphone-use": {
      "command": "/Users/YOUR_ACCOUNT/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp",
      "env": {
        "IPHONE_USE_URL": "http://127.0.0.1:44321",
        "IPHONE_USE_TOKEN": "your-password"
      }
    }
  }
}
```

Remote Mac (daemon on a different machine on the LAN):

```json
{
  "mcpServers": {
    "iphone-use": {
      "command": "/Users/YOUR_ACCOUNT/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp",
      "env": {
        "IPHONE_USE_URL": "http://192.168.1.50:44321",
        "IPHONE_USE_TOKEN": "your-password"
      }
    }
  }
}
```

## MCP over HTTP

`iphone-use-mcp --listen 127.0.0.1:8765` serves the same tools over MCP
streamable HTTP at `http://127.0.0.1:8765/mcp` instead of stdio, for agents
that connect to a URL rather than spawn a process, or run on another machine.

- **Token.** When `IPHONE_USE_MCP_TOKEN` is set, every request must carry
  `Authorization: Bearer <token>`; anything else gets `401`. Without a token
  the server binds only a loopback address (`127.0.0.1`, `::1`) and refuses
  to start on any other — the tools drive a real phone. On loopback rmcp also
  rejects a `Host` that is not a loopback name (DNS rebinding).
- **Sessions.** Each MCP session has its own handler and presents its own
  phone owner, `<owner>-<n>` (`IPHONE_USE_OWNER`, else `mcp-<pid>`), so two
  connected agents never share one lease: the second is refused with
  `phone_owned` while the first drives. A person's remote viewer (the iOS
  app, the `/phone` page) takes no lease; for a few seconds after each of
  their gestures control calls answer `human_active` (nothing sent), which
  the client waits out and resends for up to about 15 s.
- `IPHONE_USE_URL`, `IPHONE_USE_TOKEN`, `IPHONE_USE_MCP_TOOLS` and
  `IPHONE_USE_MCP_STRUCTURED` apply as for stdio. Ctrl-C stops the server.

```bash
IPHONE_USE_MCP_TOKEN=$(openssl rand -hex 24) iphone-use-mcp --listen 0.0.0.0:8765
```

```json
{
  "mcpServers": {
    "iphone-use": {
      "type": "http",
      "url": "http://192.168.1.50:8765/mcp",
      "headers": { "Authorization": "Bearer <IPHONE_USE_MCP_TOKEN>" }
    }
  }
}
```

The token travels in clear text over plain HTTP: on an untrusted network put
the listener behind TLS (a reverse proxy, or an SSH tunnel to a loopback
listener).

## Saved deterministic flows

After one exploratory run, save the stable steps in a versioned JSON file and
replay them without an MCP client or model. The installed MCP binary is also the
flow CLI:

```bash
MCP="$HOME/Applications/iPhoneUse.app/Contents/MacOS/iphone-use-mcp"
"$MCP" flow validate examples/flows/open-spotlight.json
IPHONE_USE_TOKEN="$TOKEN" "$MCP" flow run examples/flows/open-spotlight.json
IPHONE_USE_TOKEN="$TOKEN" "$MCP" flow run \
  examples/flows/search-spotlight.json --input 'query=咖啡'
```

Flow v1 uses the same step objects as `phone_run_steps` (except the snapshot-bound `set_value`, which flows and suites refuse):

```json
{
  "version": 1,
  "name": "Search Spotlight",
  "description": "The query value is supplied only for the current run.",
  "inputs": {
    "query": {
      "type": "string",
      "description": "Spotlight search words for this run.",
      "required": true
    }
  },
  "steps": [
    {"kind":"shortcut","name":"home","after_ms":300},
    {"kind":"shortcut","name":"spotlight"},
    {
      "kind":"wait_for",
      "expect":{"present":[{"kind":"TextField"}]},
      "timeout_ms":3000,
      "poll_ms":100
    },
    {"kind":"type","input":"query","clear":true}
  ]
}
```

`flow validate` is offline and performs the same bounds checks as the MCP
adapter. `flow run` first requires a Direct daemon with `drivable=true`, then
submits one guarded batch. It never retries a failed or unknown result. For
reviewability and tamper resistance, the CLI rejects symlinks, non-regular
files, files owned by another uid, group/world-writable files, files over
64 KiB, unknown fields, and unsupported versions. Flow v1 supports explicit
string placeholders: `flow run --input KEY=VALUE` resolves them only for that
invocation before submitting the guarded batch. Missing, unknown, duplicate,
undefined, and unused inputs fail before any daemon or device action. Values
are never written back to the flow file. Command-line values can still appear
in shell history or process inspection, so never use this mechanism for
passwords, tokens, one-time codes, private message content, or payment actions.

The `/phone` browser UI can create this file without hand-writing JSON: open
**流程**, start recording, operate the phone, then return to review,
reorder, remove, and download the steps. Only acknowledged actions are
recorded. Typed text becomes a named runtime input while the literal text is
discarded; the browser asks for a fresh in-memory value before each one-shot
run and never writes that value to downloaded JSON. Exact accessibility labels
are preferred; coordinate taps, long-presses, swipes, and drags are visibly
marked fragile. Bounded before/after element-tree comparisons add a `wait_for`
checkpoint only when a new unique accessibility identifier or foreground
application can be proved; arbitrary labels and values are never copied into
automatic checkpoints because they may contain private content. Otherwise the
short fallback delay is shown for review. If another action could not be
persisted, the browser labels the download an incomplete draft and disables
one-shot execution. A parameterized flow can be downloaded before values are
filled, but browser execution remains disabled until every required runtime
value is present. Complete browser-side flows additionally require an explicit
no-irreversible-actions review checkbox. On a later visit, **打开脚本** imports the
saved JSON after strict client-side validation, restores the reviewable steps,
and asks for fresh runtime values. The browser importer deliberately rejects
literal `type.text` values and optional inputs: browser-replayable text must use
a required named input so a saved file cannot silently retain private content.

See [`examples/flows/open-spotlight.json`](../../examples/flows/open-spotlight.json).

### The official flow registry

[`leeguooooo/iphone-use-flows`](https://github.com/leeguooooo/iphone-use-flows) is the
single supported source of reviewed per-app flows. The CLI mirrors it into a local
store and runs flows by id:

```bash
"$MCP" flow update                      # fetch index.json + every flow, verify sha256, validate, write 0600
"$MCP" flow list [--category C] [--app A] [--verified] [--json]
"$MCP" flow info <app>/<flow>           # metadata, inputs, step templates, source, sha256
IPHONE_USE_TOKEN="$TOKEN" "$MCP" flow run <app>/<flow> [--input K=V]... [--confirm]
"$MCP" flow add <file> --as <app>/<flow> # install your own; kept across updates
"$MCP" flow remove <app>/<flow>
"$MCP" flow sources                     # official URL, override, store path
```

| | |
|---|---|
| Store | `$IPHONE_USE_FLOWS_DIR` or `~/.iphone-use/flows` (0700; files 0600; `.index.json` caches validated metadata) |
| Source override | `IPHONE_USE_FLOWS_SOURCE=<dir or https base>` for development and CI; there is no `sources add` |
| Flow id | `<app>/<flow>`, lowercase slugs; `flow run`/`validate` also accept a file path |
| Metadata | optional `app`, `category`, `risk` (`read_only`\|`navigation`\|`side_effect`), `locale`, `tags`, `verified_on[]` |
| Gate | `risk: side_effect` needs `--confirm` (CLI) or `confirm: true` (MCP); nothing is sent otherwise |

`flow update` aborts on the first checksum or validation failure and leaves the store
untouched; an official flow that disappears from the index is removed locally, flows
added with `flow add` are kept, and a local flow may not shadow an official id.

### Compat: matching flows to the app version on the phone

`flow list`, `flow list --json`, `phone_flow_list`, and the `registry` block in
`phone_elements` report a `compat` verdict per flow, computed from the flow's
`verified_on[].app_version` (and optional `app_version_min`) against the installed
version. Apple system apps compare against the **iOS version**, because their own
version string is a placeholder. Verdicts: `verified`, `untested-newer`,
`incompatible`, `broken` (tag), `needs-verification` (tag), `draft`, `unknown`.
`flow run` / `phone_flow_run` refuse `broken` and `incompatible` unless `--force` /
`force=true`; `untested-newer` runs and asks for a checkpoint plus a `verified_on` update.

Installed versions come from `GET /agent/apps` when the daemon provides it
([#76](https://github.com/leeguooooo/iphone-use/issues/76)); with a loopback daemon the
CLI falls back to `xcrun devicectl device info apps --include-all-apps` on this Mac
(~2.5 s, cached 10 min in the store). `flow apps [--json]` prints the inventory.

### Nightly re-verification

`scripts/flow-reverify.py run` (on the Mac that owns the phone) runs every installed
official flow that is hardware-verified, `read_only`/`navigation`, not tagged
`no-canary`, and whose inputs are satisfiable from `example_inputs`, under the owner
lease `flow-reverify`. Passing flows get their `verified_on` entry for this device
refreshed; failing flows are tagged `needs-verification` and reported with
`flow report`. One PR per night (`reverify/<date>`) on the registry; nothing merges
itself.

Each run ends in one of three verdicts, and only two of them write anything:

| Verdict | Effect |
|---|---|
| `verified` | Refreshes this device's `verified_on` entry and clears `needs-verification` |
| `failed` | Tags `needs-verification` and files a `flow-broken` issue |
| `skipped` | **Nothing.** No refreshed date, no tag, no issue |

`skipped` covers a night that answered nothing: the phone was locked, owned by
another session, handed to a person, not drivable, or the run produced an
unknown outcome or a result that could not be read. Calling that a failure
would file a broken-flow issue against a flow that is probably fine and stop
`flow list` recommending it; calling it a pass would refresh a verification
date for a run that never happened. Both are wrong, so it is its own verdict. `enable` / `disable` / `status` manage a daily 03:30 launchd job; it skips
quietly when another session owns the phone, a hold is active, or the phone is not
drivable.

Contributing back is one command each way (both use the user's `gh` login and are
outward-facing, so the CLI/MCP never run them without being asked):

```bash
"$MCP" flow publish <file|id> --as <app>/<flow> [--alias Health --alias 健康] [--app-name "Apple Health"] [--note "..."] [--draft]
"$MCP" flow report  <app>/<flow> [--result @run.json | --result '<json>'] [--note "..."]
```

`flow publish` forks the registry if needed, adds the file (and `app.json` for a new app,
with `aliases` = the app's foreground label per language), regenerates `index.json`,
pushes a branch, and opens a PR (draft when `verified_on` is empty). `flow report` files an
issue with the failed step template and a redacted daemon result: `text`, `value`, `label`,
`candidates`, and `elements` fields are stripped so screen content and typed input never
reach a public issue.

The MCP also brings the registry to the agent: `phone_elements` responses carry a
`registry` block (installed flows for the app on screen, matched through `app.json`
`aliases`; or a nudge to run `phone_flow_update`), a `phone_run_steps` success of 3+ steps
carries a `registry.hint` to save it as a flow, and a failed `phone_flow_run` names
`phone_flow_report` and keeps the failure so the report needs only a note.

## Tools exposed

| Tool | Arguments | Description |
|---|---|---|
| `phone_status` | `fields?` | Query backend, canonical target, `drivable`, device-runner readiness, lifecycle, and recovery hints |
| `phone_capabilities` | — | What this build supports for the configured backend, and whether the phone can be driven now. Read-only: wakes nothing, takes no owner lease |
| `phone_metrics` | `limit?` | Latest performance aggregates for this client on the selected instance: recorded HTTP calls, p50/p95, batching, unknown outcomes and losses. Default 5 runs per section, max 20, shared 12 KiB row budget; omissions are explicit. No phone connection or lease. |
| `phone_reconnect` | `wait_secs?` (1–300) | Restart the daemon-managed device runner once; with `wait_secs`, return when drivable, blocked (`setup_blocked_on`) or timed out, else poll `phone_status`; never changes backend or target |
| `phone_hold` | `secs` | Keep the phone through a bounded human-in-the-loop pause (a PIN, a code): the idle watchdog does not release it for `secs` (0 clears, max 14400) |
| `phone_request_control` | `action`, `request_id?` | Request, yield, decline or cancel a 60-second handoff. Only the controller may yield. |
| `phone_release_owner` | — | Release this session's owner lease when the task is done |
| `phone_login` | `item?`, `user?`, `submit?`, `code_via?`, `code_from?` | Sign the app on screen in from the user's own vault entry (bitwarden-use), inside the daemon; the password never reaches the model |
| `phone_ocr` | — | Read normalized Vision text boxes from a fresh screenshot, without requesting an accessibility tree or returning an image. |
| `phone_screenshot` | `max_side?`, `overlay?`, `inline?` | With `inline:false` return only path, width and height. The last eight files per instance are temporary and removed on normal MCP exit. By default capture current screen → PNG image content; `overlay=true` draws each interactive element's frame and `phone_elements` index on it |
| `phone_thumbnails` | `instances` | Preview cached images for 1–16 distinct names without taking control. |
| `phone_instances` | — | List installed local instances and bounded read-only status; never reconnects or claims a phone. |
| `phone_home_layout` | `page?` | Read all home pages, Dock, folder pages and widget stacks without UI input. `page` selects one zero-based page. Page indexes include hidden/Focus-filtered pages and differ from visible page-control numbers. Grid positions are derived from reported icon order and widget spans; `positions_complete=false` / null positions mean unknown. No pixel coordinates or layout restore. Requires a paired physical target reachable through usbmuxd; obeys private holds. |
| `phone_elements` | `query?`, `limit?`, `selector?`, `ocr?`, `include_hidden?`, `scope?`, `since?`, `read_mode?`, `max_depth?`, `max_nodes?` | The UI as a flattened element list — prefer over screenshots for reasoning. `query` keeps rows whose label/identifier/value/placeholder contain the text; `limit` caps the rows. Kept rows keep their index and the snapshot, so taps still work. Duplicate targets include normalized `bounds=[x,y,w,h]` in text and `normalized_bounds` in full structured results, derived from returned rect and screen dimensions. `include_hidden=true` expands off-screen/not-drawn rows with original indexes and a `hidden` marker instead of the five-label summary; scroll them into view and read again before acting. The 200-row / 32 KiB text budget still applies. `ocr=auto` adds text read from pixels (Vision) when the tree has no interactive rows, `ocr=force` always; those rows are listed under the tree with `phone_tap` coordinates |
| `phone_tap` | `x`, `y` (0–1), `observe?`, `confirm_checkout?` | Single tap at normalized position. With daemon `IPHONE_USE_CHECKOUT_TAP_GUARD=1`, visible purchase cues or an incomplete current tree refuse raw taps. `confirm_checkout=true` requires explicit user authorization of this actual action; use snapshot-bound elements to close paywalls. The tap step in `phone_run_steps` accepts the same flag. |
| `phone_tap_element` | `element`, `snapshot`, `observe?` | Snapshot-bound indexed tap; stale trees are rejected without tapping |
| `phone_tap_text` | `text`, `observe?` | Tap one exact OCR line with at least 90% confidence, twice confirmed in the same position. The existing checkout guard stays on. |
| `phone_tap_label` | `label`, `observe?` | Exact-label tap; requires one unique match and sends nothing on ambiguity |
| `phone_scroll` | `x`, `y`, `dx`, `dy`, `observe?` | Scroll-wheel gesture; negative `dy` scrolls content up |
| `phone_type` | `text` or `continue_token`, `clear?`, `budget_ms?`, `submit?`, `observe?` | Type Unicode; bounded input may return a single-use original-field continuation. `submit=true` (also on the `type` step) presses Return once after the focused field reads back as the text; `submit_withheld` means it was not pressed: check the screen, then `phone_key` `return` |
| `phone_key` | `name`, `observe?` | Named key: `return`, `escape`, `space`, `tab`, `delete`, `up`, `down`, `left`, `right` |
| `phone_shortcut` | `name`, `observe?` | System shortcut: `home`, `spotlight`, `lock`, `switcher` (App Switcher, needs a hardware bridge), `save_screenshot`, `volume_up`, `volume_down`. `lock` turns off and locks the screen without post-lock observation. Screenshot requests require a capable Runner and an independent saved-image check. Volume requires a physical device and a capable Runner; ACK confirms the request, not the volume level. Do not replay uncertain presses. Without a bridge, `switcher` is refused with `needs_hardware_bridge` |
| `phone_run_steps` | `steps`, `observe?` | Run up to 24 guarded action/wait steps in one MCP call; includes long-press/swipe/drag (`points` supports 2–16 stops with `dwell_ms`, travel `duration_ms` per segment, total hold/travel/dwell <= 10s), strict `tap_locator`, bundle-id `launch_app`, `open_url` (links; non-http schemes need `IPHONE_USE_ALLOW_URL_SCHEMES` on the daemon), `alert`, `picker`, `perform` (toggle a switch, adjust a slider), `set_value` (replace an ordinary field's text by `element`+`snapshot`; password fields refused), `keyboard_dismiss_only`, full preflight, one device lock, and first-failure stop |
| `phone_jev_run` | `goal`, `app?`, `max_steps?` | Hand a whole goal to the fast on-phone agent; returns `done` / `blocked` with its step history |
| `phone_flow_list` | `category?`, `app?`, `verified?`, `detail?` | Installed registry flows, one row each (id · risk · compat · inputs — description); `detail=true` for every field. Check this before exploring an app step by step |
| `phone_flow_info` | `id` | One flow's metadata, inputs, and step templates (never runtime values) |
| `phone_flow_run` | `id`, `inputs?`, `confirm?`, `force?`, `verify?`, `write_fixture?` | Run an installed flow once through the device runner; `side_effect` needs `confirm=true`, `broken`/`incompatible` compat needs `force=true` |
| `phone_flow_draft` | `save_as?` | Draft a flow from this session's recent actions, with a `todo` list to fix before saving |
| `phone_flow_update` | — | Mirror the official registry (checksum + strict validation); network only, phone untouched |
| `phone_flow_publish` | `source`, `id`, `app_name?`, `aliases?`, `note?`, `confirm` | Fork/branch/PR a validated flow into the registry via `gh`; `confirm=true` only after the user agreed |
| `phone_flow_report` | `id`, `note?`, `confirm` | File a registry issue for a failed flow using the captured last failure (redacted); `confirm=true` only after the user agreed |
| `phone_run_start` | `run_id`, `complete_trace?` | Mark one task's start for the daemon's task metrics; this session's calls carry the run until `phone_run_end` (optional — runs are otherwise inferred from idle gaps) |
| `phone_run_end` | `run_id`, `turn_ids?` | Close the task and return its summary: HTTP calls (not model turns), batches, observed and flow calls, stale/unknown, failures, p50/p95; model round trips only for a declared complete trace |
| `phone_logs` | `action?`, `process?`, `contains?`, `level?`, `since?`, `limit?` | The phone's system log: `start` capturing, `read` (default; filters by process, text, level; pass the answer's `next` as `since`), `stop`, `clear`. One line per log line |
| `phone_crashes` | `name?`, `process?`, `limit?` | List the phone's crash reports, or read one by `name` (the model reads its first 48 KB). Read-only |
| `phone_set_location` | `lat`, `lon` \| `clear` | Simulate the GPS location until `clear=true`; counts as one action |
| `phone_record` | `action` | Record the screen to an MP4 on the daemon's Mac: `start`, `stop` (returns path, length, size), `status` |
| `phone_install_app` | `path?` \| `url?`, `fresh?` | Install an `.ipa`/`.app` from a path on the daemon's Mac or an https URL (≤ 2 GB); `fresh=true` uninstalls first. Apps in `IPHONE_USE_BLOCKED_APPS` are refused |
| `phone_app_notes` | `bundle`, `text?` | Per-app notes kept by the daemon across sessions: read without `text`, replace with it (Markdown, ≤ 16 KB). Also shown in the `registry` block when the agent enters the app |

For heavy screens, `phone_elements(read_mode="bounded", scope="interactive")`
sends a native depth/node-capped source request first (defaults 8 / 500; configurable
with `max_depth` 1–16 and `max_nodes` 1–1500). It is a text-only partial diagnostic
view, not complete action evidence or a delta baseline. `scope` alone filters
after reading. `since` and `scope="changed"` apply to ordinary complete reads.
See [bounded reads](../../docs/agent-reference.md#bounded-element-reads-for-heavy-screens).

Canvas flows can place an `assert_image` step before a coordinate action:
`{"kind":"assert_image","expect":{"reference_png":"<base64 PNG>","region":[x,y,w,h],"min_similarity":0.98}}`.
It checks one fresh screenshot's fixed normalized region; no full image is
returned. `image_mismatch` and `image_unreadable` stop before the next input and
retain earlier delivery receipts. References must be opaque/detailed PNG crops
(at most 48 KiB base64 and 1 megapixel); configure the threshold and region to
distinguish the intended menu from alternate layouts. See [canvas image
preconditions](../../docs/agent-reference.md#canvas-image-preconditions).

### Tool profiles and annotations

Every tool carries MCP `annotations`: `readOnlyHint`, `openWorldHint`, and for
tools that act, `destructiveHint` and `idempotentHint`. Clients that honour
them can auto-approve the read-only ones and confirm the rest. The read-only
set is `phone_status`, `phone_capabilities`, `phone_apps`, `phone_screen`,
`phone_screen_frame`, `phone_screenshot`, `phone_ocr`, `phone_elements`, `phone_home_layout`, `phone_crashes`,
`phone_metrics`, `phone_flow_list` and `phone_flow_info`. `phone_flow_draft` is non-read-only in
normal discovery because its optional `save_as` writes a new local file. The
`readonly` profile retains its read-only draft mode: discovery marks it read-only
and omits `save_as`; attempts to supply that argument are still refused by the
handler. Neither mode sends phone input.

`IPHONE_USE_MCP_TOOLS` in the server's `env` narrows the surface:

| Value | Listed and callable |
|---|---|
| `all` (default) | every tool |
| `core` | every tool except the six developer tools (`phone_logs`, `phone_crashes`, `phone_record`, `phone_install_app`, `phone_set_location`, `phone_app_notes`): the whole driving surface, minus the schemas an ordinary session never uses |
| `readonly` | the read-only set above plus `phone_flow_draft` without `save_as`: observation and draft reads, with no phone actions or file writes |
| `phone_status,phone_elements,phone_tap` | exactly the named tools (`phone_screen` brings `phone_screen_frame` along for the panel); unknown names are reported on stderr and ignored |

A hidden tool is left out of `tools/list`, and a call to it anyway is refused
with an error that names `IPHONE_USE_MCP_TOOLS`; nothing reaches the phone.
The setting is read once when the server starts.

```json
"env": { "IPHONE_USE_MCP_TOOLS": "readonly" }
```

### Reading a result: the text block and `structuredContent`

**The text block is written for the model; `structuredContent` is for
programs.** Both describe the same result.

* **Text is compact.** An observed act tool returns the settled change, not the
  JSON. `phone_elements` returns one line per element. A `phone_run_steps`
  success returns the verdict and the end screen. A failed batch returns
  `FAILED <error> · step N of M`, the step list, the failed step's own error
  detail, `retry_safe` (`retry_safe=false: DO NOT replay`) and the end screen.
  `phone_flow_list` returns one row per flow; `detail=true` returns every field
  as JSON. `phone_flow_run` returns `ok · flow X · N steps completed`,
  `FAILED flow X: …` or `UNKNOWN outcome for flow X`, plus outputs, verify and
  diagnosis. `phone_status` and `phone_capabilities` return the JSON itself
  (cut at 8 KiB). `phone_screenshot` returns an **image** block by default. Use `phone_status({"fields":["drivable","hint"]})` for compact polling. Missing keys return null.
* **`structuredContent` is slim by default.** It holds the top-level fields a
  program branches on (`ok`, `outcome`, `retry_safe`, `error`, `failed_step`,
  `completed`, `applied_actions`, `snapshot`, …) and `summary`, which is the
  text block. Set `IPHONE_USE_MCP_STRUCTURED=full` in the server's `env` for
  the daemon's whole JSON: every step, the observation and the element tree.
  Set it to `off` to send the text alone. A result whose text is already the
  JSON (`phone_status`, `phone_capabilities`, `phone_flow_list detail=true`)
  keeps its full structure in every mode.
* **Why slim by default.** Clients do not all show the model the same part of
  a result. Claude Code (2.1.294, measured) gives the model **only
  `structuredContent`** when a successful result has one, and only the text
  for an error. Codex CLI (0.161.0, measured) gives it both. A full payload
  therefore puts the whole element tree or batch in front of the model. Slim
  keeps that cost down, and the model still gets the compact text, either
  directly or as `summary`.
* Errors raised *before* a call reaches the phone (a bad argument, a refused
  precondition, a transport failure) are explanatory text. Their structure
  carries either `outcome:"not_sent"` with `retry_safe:true`, or
  `outcome:"unknown"` with `retry_safe:false`.

Branch on the explicit `retry_safe` boolean, never on `outcome`. When you need
a machine-readable state, use `phone_status` or `phone_capabilities`.

`observe: true` (off by default, because the settle wait is latency an action
does not otherwise pay) asks the daemon to watch the screen after the action
and returns `settle`, `snapshot` and `delta` alongside the result. Read
`settle.reason`:

| `reason` | Meaning |
|---|---|
| `stable` | The screen stopped changing within the budget |
| `budget_exhausted` | The observation window ran out. Says **nothing** against the action itself |
| `observation_failed` | The read broke. Also not a statement about the action |

`stale: true` marks a tree from the previous successful read rather than the
current screen; `sparse: true` marks an empty or container-only tree, which is
never reported stable.

When a result cannot be confirmed, these tools say so in a form a program can
branch on rather than in prose:

| `outcome` | `retry_safe` | When |
|---|---|---|
| *(absent — success)* | — | The daemon confirmed the action with `ok:true` |
| `not_sent` | `true` | Nothing was sent — either refused locally (e.g. an empty `snapshot`) or reported as such by the daemon. Either source is valid evidence; the `retry_safe` boolean is what makes it actionable |
| *(from the daemon)* | *(from the daemon)* | An explicit refusal — an object saying `ok:false` — keeps its own fields, including its own `retry_safe` |
| `unknown` | `false` | Everything else: an unparseable or oversized body, a non-JSON error page, a dropped connection |

**Branch on `retry_safe`, not on `outcome`.** It is the explicit boolean the
daemon (or, for a local refusal, this client) sets; `outcome` describes what
happened, and the two are not interchangeable. A daemon-reported
`not_sent` with `retry_safe: true` is just as valid evidence as a local
refusal — but `outcome: "not_sent"` alone never implies a whole batch can be
replayed, because earlier steps in it may already have run.

This uncertainty vocabulary is not limited to Rule 1: any tool that reports
`retry_safe` means the same thing by it. Check the tool's own result for the
field rather than assuming from which rule it follows.

`unknown` means the request may well have reached the phone. **Do not resend
automatically** — check `phone_elements` or `phone_screenshot` to see whether it
took effect.

## Typical session flow

0. `phone_flow_list()` — if a registry flow already does the task, `phone_flow_run(id)` and skip the rest
1. `phone_status()` — confirm `ok=true` and `drivable=true`
2. `phone_elements()` — inspect semantic controls and keep its snapshot token
3. `phone_tap_element(element, snapshot)` — tap the chosen row; refresh if the snapshot is stale
4. Use `phone_screenshot()` + `phone_tap(x, y)` only for pixel-only controls
5. Once a segment is understood, combine it with `phone_run_steps()` and put a
   semantic `wait_for` between page transitions
6. Repeat from step 2 when a checkpoint fails

If managed Direct is released or offline, call `phone_reconnect()` once and
poll `phone_status()` until `reconnecting=false` and `drivable=true`. Follow
`hint` / `setup_blocked_on` instead of retrying in a loop. While setup is
making progress without a blocker, `setup_phase` and `setup_message` explain
the current stage (for example an Xcode build after an update).

## Implementation notes

- Uses the official [rmcp](https://crates.io/crates/rmcp) crate v1.7.0 with
  `transport-io` (stdio) and `schemars` features.
- All daemon errors surface as MCP tool errors with the daemon's HTTP status
  and body text.
- The client adds the daemon's required mutation guard header automatically.
  `phone_run_steps` is not a blind macro: the daemon validates the whole batch,
  caps waits and step count, excludes uninstall, and reports `retry_safe=false`
  whenever replaying the entire sequence could duplicate an applied action.
  Completed step results and the last failed wait observation are returned for
  repair. A transient stale runner source session is rebuilt once within the same
  wait deadline.
  A `502`/`504` `outcome_unknown` may already have executed on the phone, so
  inspect the current screen before deciding whether to retry.
- Logs to **stderr** at `INFO` level by default; set `RUST_LOG=debug` for
  verbose output.  Stderr is forwarded to the MCP client's diagnostics view
  and never mixed with the stdio protocol stream.

### Phones on another computer

After `iphone-use hosts add` (see [the guide](../../docs/guide.md#let-agents-drive-phones-on-another-computer)),
`phone_instances` also lists `macmini/i13` and each single-phone tool accepts that
name as `instance`. A call that cannot reach it is `not_sent` with
`host_unreachable`, `host_not_paired` or `unknown_remote_phone`; no other phone
is used. The addresses and credentials are in `~/.iphone-use/hosts.json` (0600),
read on every call.

### Preview several phones

Call `phone_thumbnails({"instances":["default","macmini/i13"]})` with names from
`phone_instances`. Up to four lookups run concurrently. Rows keep the requested
order, including offline, private and unsupported targets. Each row includes
`instance`, `available`, `drivable`, `owner`, `human_handoff`, `released`,
`source`, `captured_at_ms` and `image_index`. The index counts only image blocks,
starting at zero. Clear the tile when the index is null, even on an error.
A reachable daemon can have no image. Never act from a cached preview.

The authenticated daemon endpoint `GET /agent/thumbnail` returns the same
availability fields and `source`. Its `frame` is null or an object with
`mime_type` (`image/png`), base64 `data` and `captured_at_ms` (daemon receipt
time in Unix milliseconds). The longest side is at most 192 px. The daemon
reuses a live frame under 500 ms old or a settled frame from an observed action
under 30 seconds old. It skips busy runners, starts no stream or capture, and
never claims a lease. A private hold returns HTTP 423. Older daemons may return
404. Neither case falls back to a screenshot.

### Selecting an installed instance per call

Call `phone_instances` to list local installed daemons. Each single-phone
tool accepts an optional `instance` name, such as `i13` or `default`:
`phone_status({"instance":"i13"})`, then
`phone_tap({"instance":"i13","x":0.5,"y":0.5})`.
Omitting it keeps the daemon configured when this MCP server started, including
explicit remote URL/token configurations. An explicit name resolves only that
instance's private LaunchAgent and local port; unavailable/unsafe configurations
fail without fallback or reusing environment credentials. It does not change any
daemon's target, restart a service, or grant permission to reconnect a parked phone.

Use the same explicit instance throughout an operation. Each has separate
snapshot, run and progress state; a concurrent call keeps its own pinned target.
A batch or flow stays on one instance. The screen panel waits for its opening
tool's target and sends that instance with frame and Home calls. Installed local
LaunchAgents are supported; simulator-only records are not discovery targets.

Local daemon calls bypass process/system HTTP proxies. Automatic credentials
are loaded only for a parsed loopback URL matching the selected LaunchAgent's
port and without URL userinfo. An explicit remote URL/token keeps its configured
transport; a different local port requires its own explicit credentials.

`phone_read_value` reads `element` + `snapshot` from `phone_elements` or one exact
identifier/label as a bounded full AX value. Use one target mode at a time.
Indexed reads verify the current complete tree and unique live bounds; stale
references or ambiguous candidates refuse, including duplicate/unlabeled fields
whose identity cannot be established. Read again after a stale result. It reads
without focusing the field or claiming a lease. Completeness is explicit; secure
fields and unsupported Runners refuse. The value appears once in tool text.

Password fields refuse `phone_type` and `type` steps with
`secure_field_use_set_value`. Use `phone_login` for an existing-account login
from the user's vault. For signup, change-password or other non-login password
entry, use `phone_hold(secs=120, private=true)` and let the user enter it.
Wait for the user to explicitly confirm completion, then clear the hold with
`phone_hold(secs=0)` before resuming screen reads. Timer expiry is not confirmation;
if entry is still in progress, renew the private hold without reading the screen.
The `phone_run_steps` `set_value` step refuses password fields with
`secure_field_use_phone_login` before anything is written, and the MCP server
sends it only to a daemon whose `GET /agent/capabilities` reports
`supported.set_value_refuse_secure: true` (otherwise `set_value_unsupported`,
nothing sent). Only HTTP `POST /agent/input` with `type: "set_value"` writes a
password field. Do not tap password characters on the on-screen keyboard.

`key` is accepted for `name` in `phone_key` and the `key` step, and
`bundle_id` for `bundle` in the `launch_app` step (not both at once).

`phone_apps()` with no `query` lists the selected phone's installed inventory.
Use no `country` or `limit` for that listing; `source` may be omitted or
`installed`. With `query`, search and its source/country/limit options behave
as before. Listing does not wake the Runner or claim ownership.

The historical daemon authentication limiter's plain-text `429 too many
attempts` reply is a pre-dispatch refusal: action and batch tools report
`auth_rate_limited`, `outcome: "not_sent"`, `retry_safe: true`, and
`retry_after_secs`. Arbitrary proxy/Runner 429 responses retain their own
verdict or an unknown outcome; status alone does not authorize replay.

Default MCP owners carry public process correlation (boot/PID namespace, PID,
start stamp) in addition to their owner name. Updated macOS/Linux daemons can
reclaim verified local leases after process exit or PID reuse without guessing
from a PID alone. Foreign/legacy identities and OS-inspection failures retain
normal lease rules. Active private handoffs defer reclamation; the process
reaper does not clear holds, privacy, or restart the Runner. Restart both MCP
and daemon after upgrading to register correlation for new leases.

### Observation and handoff

Start a separate MCP process with `IPHONE_USE_OBSERVER=1` for status, screen, elements, screenshot and OCR reads without automatic reconnect or prewarm. Other tool calls return `observer_not_controller`. Normal authentication and screen privacy still apply.

From a regular session, call `phone_request_control(action="request")` when another session owns the phone. The current owner can read `phone_status.control_request` and call the same tool with `action="yield"` or `"decline"` and the exact `request_id`. The requester can cancel with that ID. Requests expire after 60 seconds. Confirm ownership and read a fresh snapshot before driving.

For slow screens try `phone_elements(read_mode="bounded")`. The `phone_reconnect(wait_secs=...)` budget includes the transition request. On an unconfirmed transition poll `phone_status` and wait for `drivable=true` before input. Do not repeat the transition blindly.
