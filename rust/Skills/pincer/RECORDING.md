# Recording and replay

Record only when the user requests it. Keep the recording controls and actions
on one persistent MCP connection, or pass the same nonempty, non-`default` `session` label
on every CLI call; see [RUNTIME.md](RUNTIME.md). When the actions
pass a `session` label, you may pass the same label to `start_recording`.
`stop_recording` and `get_recording_state` accept `session` like every tool
but ignore it: `stop_recording` stops whichever recording is active.

## Start, observe, stop

These are tool calls on that connection (or CLI calls that carry the same `session` label):

```text
get_recording_state({})
start_recording({"output_dir":"/absolute/run-dir/trajectory","record_video":true})
get_recording_state({})
# Run the authorized workflow; verify at checkpoints.
stop_recording({})
get_recording_state({})
```

Choose an unused output directory: turn numbering restarts at 1. Video is
off by default; explicitly set `record_video:true` when requested. Inspect
`video_active` and `last_error`, not just the successful tool status. Per-turn
capture may continue even when video initialization failed.

A recording keeps only its owner's actions. With a `session` label, it keeps
that session's calls. Without one, it keeps every action call on the connection
that started it, including calls that pass a `session` label; calls from other
connections, including one-shot `pincer <tool>` processes, write no turns.
Read-only tools, the recording tools and `start_session` / `end_session`
write no turns either. A recording started with CLI
`pincer recording start` has no owning session and records every
session's actions.

There is still one recorder per runtime. Manual `stop_recording` stops
whichever recording is active, regardless of its starting session. Do not
start over or stop another run's recording. If a recorder is already active,
coordinate with its owner rather than taking it over.

Stop and inspect `last_video_path` before ending the connection. A disconnect
can tear down owned recording; a runtime restart loses in-memory state.
Confirm the expected files exist, inspect images, and decode the finalized
video before claiming success. A file path alone does not prove a playable
or correctly scoped recording.

CLI `recording start|status|stop` commands also exist, but do not form a
session-preserving action loop by themselves. Inspect their help rather than
assuming the convenience command supports every raw-tool argument.

## Platform boundaries

- macOS video uses ScreenCaptureKit/SCRecordingOutput (macOS 15+), under the
  responsible runtime's grant. Permission status is not proof of live capture.
- Windows video uses ffmpeg `gdigrab`; the runtime must be in the interactive
  desktop session.
- Linux X11 video uses ffmpeg `x11grab`, except on a rootless XWayland (its
  root window has no pixels, as in the default XWayland mode on KDE Plasma
  Wayland), where video start is refused and `last_error` says why. Native
  Wayland video uses the GNOME Shell helper's frames encoded with ffmpeg when
  the helper runs, and `wf-recorder` otherwise (wlroots compositors); no
  portal is involved. See [LINUX.md](LINUX.md).
  A successful desktop PNG does not establish video availability.

## What each turn folder contains

Each action writes to `turn-NNNNN/` (five-digit zero-padded counter):

- `before_state.json` and `after_state.json`: application accessibility
  state immediately before and after the action. They carry the same
  `tree_markdown` and `element_count` shape as `get_window_state`. Each walk
  is bounded by `start_recording`'s `state_timeout_ms` (default 1000, like
  `get_window_state`'s `timeout_ms`). A walk that runs out of time keeps the
  partial tree, and `evidence.json` marks that phase `truncated` with
  `truncation_reason`, `nodes_visited`, `nodes_pending`, and `timeout_ms`. If
  an accessibility provider stops answering, the turn continues without
  state and records `state_capture_timeout`. For an action refused before
  dispatch, such as a click with an unknown or expired `capture_id`, the
  state walk is skipped and the state is recorded as `not_applicable` with
  the classification `action_refused_before_dispatch`. Pass
  `include_accessibility_tree: false` to record without state.
- `before.png` and `after.png`: target-window images immediately before
  and after the action; on native Linux Wayland they are the whole output
  instead. Window capture remains scoped to the target when
  another window covers it.
- `evidence.json`: capture status for each phase. Missing expected capture
  has an explicit classification instead of disappearing from the turn.
- `app_state.json` and `screenshot.png`: compatibility aliases for
  `after_state.json` and `after.png`.
- `action.json`: `tool`, `arguments` as the tool received them (with the
  target `pid` and `window_id` only when the call named them), `result_summary`,
  `result_error`, an ISO-8601 `timestamp`, and `click_point` when applicable.
  `arguments` shows `[redacted]` for `clipboard_write`'s `text`, `image_path`
  and `file_path`, `browser_dialog`'s `prompt_text` and `browser_download`'s
  `destination_root`, and keeps only the count of `browser_set_input_files`'s
  `files`. A `run_steps` or
  `run_script` step that named its target by role/name holds the
  `element_token` it resolved to. A turn with a token also has `element` when
  the token's row had a label and the runtime still remembers that read: the
  role and label of the token's row, and that read's `pid` and `window_id`.
- `click.png`: for click-family actions (`click`, `double_click`,
  `right_click`): a copy of the pre-input image with a red marker drawn at
  the click point. Usually that source is `before.png`. When Windows scrolls
  an element into view during an action, it retains an additional
  `click_source.png` immediately before coordinate input. In that case,
  `action.json` names `click_point_image: "click_source.png"`, and
  `evidence.json` records `click.source_image` and the `click_source` capture
  status. The original before/after images and state remain intact.
  **Both addressing modes are covered:** explicit
  `x, y` clicks are marked at the raw `x`, `y` arguments, and
  `element_token`-addressed clicks at the element's center
  via the live AX/UIA/AT-SPI cache, in window coordinates. Native Wayland
  recording retains the whole output image on every compositor, but only
  native Hyprland converts both kinds of marker to output coordinates; there,
  pixel markers also account for the target window's origin and any snapshot
  resize or zoom. Absent for non-click tools.
  It is also absent, and explicitly
  classified as not applicable, when the driver refuses a click before target
  resolution; no input was aimed in that case. A successful plain macOS AX,
  Linux AT-SPI, or Windows UIA element click (Invoke, Toggle, SelectionItem, or
  ExpandCollapse)
  can activate a control without a visible point, such as an offscreen button.
  In that case, `semantic_action_without_point` records why
  there is no marker. The action must carry explicit accessibility transport
  and known delivery metadata; its before/after state, images, and requested
  video remain required. This exception does not apply to pixel clicks,
  Windows SendInput clicks, uncertain delivery, or failed marker rendering.
  Out-of-image points are rejected, never moved to an image edge. Other dispatched clicks whose markers
  cannot be resolved or rendered remain evidence failures.

Beside the turn folders, the output directory holds `session.json` (start
time in Unix epoch milliseconds, in a field named `started_at_monotonic_ms`,
video and cursor-sample status, rewritten on stop), `cursor.jsonl`
(about 30 pointer samples a second; always empty on Linux) and, with video,
`recording.mp4`. `stop_recording` reports `output_dir` and `turns_written`
for the recording it ended.

## Replay is a new action sequence

`replay_trajectory` invokes recorded arguments in turn order; it is not a
semantic task planner. Only single actions replay (the desktop and browser
input tools, `launch_app`, `kill_app`, `bring_to_front` and
`browser_navigate`); a turn naming any other tool, such as `clipboard_write`,
is refused as `not_replayable`. It accepts `dir`, `delay_ms`, `stop_on_error`,
`include_failed_turns`, `max_turns` (default 200), and `timeout_ms` (default
300000). Turns whose `action.json` has `result_error: true`
(for example a refused call followed by its retry) are skipped unless
`include_failed_turns` is true, and counted in `skipped`.
Read its live schema before use, and obtain authorization for the actions
being replayed.

Recorded PIDs, window IDs, element tokens, browser refs, and geometry can all
be stale. Read-only snapshots are not part of the action sequence. A turn with
`element` acts on the single element with that role and label in the recorded
window, found again at replay (`refound` in the result counts them); without
`element` or a single match, it runs with its recorded token. Pixel/key actions also need
the original target identity, layout, and focus; they are not portable merely
because they lack an element token.

In practice: a pixel click is refused until the replaying session has called
`get_window_state` on the recorded window, so read each recorded window
first. If the app was relaunched, its pid changed and every turn fails;
rewrite `pid` and `window_id` in each `action.json`'s `arguments`, and in its
`element` for a turn that named a token, to the new values, or reset the app
instead of relaunching it.

Use trajectories as evidence unless current targets and preconditions are
independently established. Never replay canceled, partial, or unknown actions
to discover whether they originally landed. If recording remains enabled
during replay, the replay itself may produce new turns; keep source and output
directories distinct.
