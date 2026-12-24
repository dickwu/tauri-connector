# How workflows work

A workflow is a short list of known steps that the app runs by itself. This page explains what the app does with it and why. How to write a spec and read a report is in [mcp-tools.md](../skill/references/mcp-tools.md#workflow-tools), the commands are in [cli-commands.md](../skill/references/cli-commands.md#workflows).

The plugin owns the runs. The CLI and both MCP servers only send a spec and read reports, so a client can disconnect, come back and read the same run. None of them has a second implementation of the steps.

| Part | Code |
|---|---|
| Spec, expressions, validation, outcomes | `crates/client/src/workflow/`, `crates/client/src/outcome.rs` |
| Runs, leases, journal, redaction | `plugin/src/workflow/` |
| Finding elements, acting and observing in the page | `plugin/src/workflow/page.js`, with the helpers that single commands use |

## Access

- Workflows need a token of at least 32 bytes, set with `ConnectorBuilder::workflow_token(...)` or `TAURI_CONNECTOR_WORKFLOW_TOKEN`. Only `workflow_capabilities` works without it.
- The token is checked again before each step. After the app changes or removes it, no further step is sent.
- A run belongs to the token that started it. With another token it is not found.
- Steps only run in the app's own pages: the bundled ones, the `devUrl` and the window URLs of the Tauri configuration. Anywhere else a step fails with `origin_not_injected`.
- Keep the token out of specs, `inputs` and logs.

Clients that speak the WebSocket protocol themselves send:

```json
{ "id": "request-id", "type": "workflow", "operation": "workflow_run", "args": { "spec": {}, "authToken": "..." } }
```

`spec` must be a valid spec. An app that supports this has `workflowProtocolVersion: 1` in its `bridge_status`.

## One run

1. **Accept.** The app validates the spec and computes a fingerprint of it with a private key. If the `runKey` is new, the run is written to the journal. If the same spec was sent before, the caller gets the existing run. A different spec with the same key is refused with `run_key_conflict`. `waitMs` is not part of the fingerprint.
2. **Wait.** One run works at a time, and up to 19 more wait. A click or a key can change anything in the page and in the backend, so a run holds all windows and the backend while it works. It waits for commands that use them. A [quarantine](../skill/references/troubleshooting.md#busy-windows-and-quarantines) stops it at once: the run is `paused` with `resource_busy`. Waiting counts towards `deadlineMs`.
3. **Prepare a step.** The app fills in values from inputs and earlier steps. It checks that the page was not reloaded since the run's last step in this window. If the step has an `expect`, it starts to observe before it acts.
4. **Record, then act.** The journal notes the step before anything is sent. If that note cannot be saved, the step is not sent. The page then finds the target, scrolls it into view and acts on it once. While the target is missing, ambiguous, covered or disabled, nothing has been sent, so the app looks again until `locatorTimeoutMs`.
5. **Check.** If the step has an `expect`, it must become true before the step's time is over. Otherwise the run is `paused` with `postcondition_failed`, and structural evidence from around the target is kept.
6. **Goal.** After the last step the `goal` is checked. If it does not hold, the run is `failed`. Without a goal, `goalStatus` is `not_requested`.

A step that was sent is never sent again, whether its answer is late, lost or an error.

## Outcomes

Each step has three separate results:

| Field | Values | Question |
|---|---|---|
| `execution` | `not_dispatched`, `completed`, `failed`, `outcome_unknown` | Was it sent, and did it answer? |
| `verification` | `not_requested`, `passed`, `failed`, `inconclusive` | Did the expectation hold? |
| `effect` | `none`, `possible`, `confirmed` | Can it have changed something? |

`mayHaveEffects` stays `true` after a cancellation. `originalTestVerdict` stays as it was after a later check, so a failed test never turns into a passed one.

An observation shows the state of the page, not its cause. It does not prove that the backend saved something. The report says so: `correlation: "state_only"`, `businessPersistence: "unobserved"`.

## After an uncertain write

If a write was sent and its result is unknown, the app closes everything the run held: other writes, in any window, are refused with `resource_busy`. Reads stay possible. This quarantine ends when the page answers after all, when someone [releases it](../skill/references/troubleshooting.md#busy-windows-and-quarantines), after 60 seconds, or when the app restarts. `resourceIsolation` in the report shows whether it is still active.

A step that failed for a known reason causes no quarantine. The windows are free again as soon as a run ends or pauses, also after a failed expectation.

## Continue, reconcile, cancel

- **`continue`** goes on with a paused step that was not sent. It needs the current `revision` and `checkpointId`, the same app process, the same page and time left before the original deadline. If the step before has an `expect`, that is checked again first. If it no longer holds, the run pauses again with `precondition_failed`. Finished steps never run twice.
- **`reconcile`** looks at the `expect` of an uncertain step once more, for one second. The result is in `lateOutcome`. It sends nothing, ends no quarantine and changes no verdict.
- **`workflow_cancel`** sends no further steps. A step that is already on its way can still finish. Nothing is undone.

## Journal

The journal makes `runKey` reliable across lost answers and restarts. It is in `workflow/` in the [log directory](../README.md#how-it-works) of the app instance:

| File | Content |
|---|---|
| `events.jsonl` | One record per state change, with the redacted report |
| `events.old.jsonl` | The previous history, after the file was full |
| `fingerprint.key` | The key for the fingerprints. Without it repeated runs cannot be recognised |
| `owner.lock` | Keeps a second process out |

- Records contain no steps, inputs or query results. They have keyed fingerprints of the spec, the `runKey` and the token.
- A full journal (64 MiB or 100,000 records) is copied to `events.old.jsonl`, in place of an older copy. The journal then keeps only the newest record of each run, starting with the newest runs, up to half of each limit. Runs that do not fit are only in the copy, and their `runKey`s count as new. The newest record of a run usually has 1.5 to 2.5 KB, so more than the last 10,000 runs stay.
- Lines that cannot be read, as after a power failure, are moved to `events.damaged-<hash>.jsonl`. The other records stay in use. `workflow_run` reports this, and a full journal, in `warnings`.
- If the journal cannot be used, workflows fail with `persistence_unavailable`, and the next call tries again. Everything else in the connector keeps working. If the app's data directory cannot be used, the logs go to the system's temporary directory, but the journal never does. If only the state of a running workflow could not be saved, its report has a `persistenceWarning`.
- The files are private to the user. This is only implemented for macOS and Linux, so workflows do not run on Windows.
- After a restart, old runs can be read but not continued: an unfinished one is `interrupted` with `app_instance_changed`. The app replays nothing, and old quarantines are not restored.
- The app keeps up to 1000 runs or 64 MiB in memory. Of older runs only the report is left, and other requests for them fail with `run_expired`.
- A second running instance of the app has a journal of its own.

This is a bounded history that recognises repeated runs. It is not a transaction log.

## Evidence

A report shortens what is larger than `maxInlineBytes` and marks it in `coverage`. `workflow_get` with an `evidenceId` reads one piece completely, in parts. `offset` and `nextOffset` count UTF-8 bytes: pass `nextOffset` on as it is, and stop at `null`. Failure evidence has tags, roles and states of the elements around the target, but no texts or values.

## Not supported

- Custom JavaScript, other IPC commands, `@eN` refs, parallel steps, loops and branches.
- Conditions about changes over time, such as "was visible for a moment", and `networkidle`.
- Native input. Clicks and keys are DOM events.
- Shadow DOM and frames.
- Undoing steps, or continuing a run after the app restarted.

What was tested for the first version, 0.15.0, is in [workflow-implementation-status.md](workflow-implementation-status.md).
