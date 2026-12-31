# CLI commands

Every command of `tauri-connector` with its flags, output and exit code. `tauri-connector <command> --help` prints the flags too, and `tauri-connector examples` a one-page overview.

- [Basics](#basics): targets, output, exit codes
- [Which app a command uses](#which-app-a-command-uses), [environment variables](#environment-variables)
- [Read the page](#read-the-page): `snapshot`, `snapshots`, `find`, `get`, `dom`, `pointed`, `eval`
- [Act on the page](#act-on-the-page): `click`, `fill`, `press`, `scroll`, `drag`, `locator`, `wait`, `act`
- [Screenshots and artifacts](#screenshots-and-artifacts)
- [Element picker](#element-picker)
- [Logs and debug context](#logs-and-debug-context)
- [IPC and events](#ipc-and-events)
- [Windows and app state](#windows-and-app-state)
- [Workflows](#workflows), [batch](#batch)
- [Commands that need no app](#commands-that-need-no-app): `status`, `doctor`, `hook`, `skills`, `update`
- [Bun scripts](#bun-scripts)

## Basics

- **Target.** `<target>` is an `@eN` ref that `snapshot -i` or `find` printed for that window, or a CSS selector in quotes.
- **Window.** `--window-id <label>` (or `--window`) chooses the window for every command that works on one. The default is `main`; `tauri-connector windows` lists the labels. In `batch` and `workflow run` it counts where the file names no window.
- **Output.** Results go to stdout, mostly as JSON. Notes and warnings go to stderr.
- **Errors.** `Error: ...` on stderr, with the code first or in a JSON object. A failure in the page, such as a missing element, is an error like any other. What each code means: [troubleshooting.md](troubleshooting.md#error-codes).

| Exit code | Meaning |
|---|---|
| 0 | The command worked |
| 1 | It failed. A `wait` that times out, a `doctor` run that finds a problem, a `status` that cannot select an app, and a `batch` with a failed or skipped action count as failures |
| 2 | `workflow`: the run is not finished, or its result is not known. `picker` and `select-element`: the user has not chosen yet. Any command: a flag or argument was not understood, and nothing ran |

## Which app a command uses

A port from `--port` or `TAURI_CONNECTOR_PORT` is used as it is. Without one, the CLI looks for running apps in three places:

1. `.connector.json` in the `target/` and `src-tauri/target/` directories of the working directory and its parents. A second app with the same `target/` directory writes `.connector-<pid>.json` beside it.
2. `<app data>/<identifier>/.tauri-connector/.connector.json`, for apps that were not started from a `target/` directory, such as an installed one. `<app data>` is `~/Library/Application Support` on macOS, `%APPDATA%` on Windows, and `$XDG_DATA_HOME` or `~/.local/share` on Linux.
3. Ports 9555 to 9655.

These places only say where to look: the app has to answer and say who it is. Of the apps that match the flags below, the CLI takes the one closest to the working directory: the app of the innermost project around it, then an app that was started in it or in one of its parents, then one with a nearby `.connector.json`, then one whose project is in the same git checkout, then the only running app.

It does not guess:

- Two equally close apps give `ambiguous_app`.
- If the app of a nearby `.connector.json` is gone and no closer app runs, the command fails with `stale_pid_file` instead of taking another one.
- If the closest app runs but does not answer, because it is busy or paused in a debugger, the command fails with `connection_failed`.
- If the only running app belongs to another project, it fails with `project_mismatch`. An app in another checkout of the same git repository counts as another project, for example the main checkout's app while you work in a worktree. So does a Tauri project inside another one, such as an example app in a repository.

The fixes are in [troubleshooting.md](troubleshooting.md#connecting).

Take care in a Cargo workspace with several apps. An app whose executable was started directly, not with `tauri dev` or `cargo run`, names the workspace as its project. If it is the only one that runs, commands from the folder of another app reach it. Pass `--app-id` or `--project` there, or look at `tauri-connector status` first.

These flags work with every command. If no running app matches them, the command fails; it never takes another app.

| Flag | Selects |
|---|---|
| `--project <name>` | The app of this project: project name, Cargo package, app name, app id, directory name or absolute path. Case does not matter |
| `--app-id <identifier>` | The `identifier` from `tauri.conf.json` |
| `--app-instance-id <id>` | One process, as `tauri-connector identity` prints it |
| `--port <port>` | The app on this port, even if it cannot say who it is because its plugin is old or its token is missing |
| `--host <host>` | An app on another machine. Without `--port` its ports 9555 to 9655 are searched |
| `--pid-file <path>` | The app that wrote this `.connector.json` |
| `--any-app` | Accept the only running app even if a stale `.connector.json` or the directory belongs to another one |

Some ids lead to their app without a flag, even if several apps run: the id of a picker, of a capture session and of a picture in the app's memory (`picker get`, `picker cancel`, `ipc capture status`, `ipc capture stop`, `ipc query`, `artifacts show`, `artifacts compare`), and the `runId` of a workflow that you started with this CLI. To cancel or resume the run of another client, pass `--app-instance-id` with the `appInstanceId` from its report.

## Environment variables

| Variable | Meaning |
|---|---|
| `TAURI_CONNECTOR_PORT`, `TAURI_CONNECTOR_HOST` | Defaults of `--port` and `--host` |
| `TAURI_CONNECTOR_PROJECT`, `TAURI_CONNECTOR_APP_ID`, `TAURI_CONNECTOR_APP_INSTANCE_ID`, `TAURI_CONNECTOR_PID_FILE` | Defaults of the flags with the same name |
| `TAURI_CONNECTOR_ANY_APP` | `1` is the same as `--any-app` |
| `TAURI_CONNECTOR_PORT_RANGE` | Ports to scan, as `START-END`. Default 9555-9655 |
| `TAURI_CONNECTOR_APP_DATA_ROOT` | Directory to search instead of the app data directory |
| `TAURI_CONNECTOR_WORKFLOW_TOKEN` | The app's token, for `workflow` and, if the app has one, for the inspection commands ([SETUP.md](../SETUP.md), Step 6b) |

The standalone MCP server reads the same variables. In the app's environment some of them have another meaning: they set the ports that the app opens. See [Ports](../SETUP.md#ports).

## Read the page

### snapshot

```bash
tauri-connector snapshot -i                      # the page as a tree, with @eN refs
tauri-connector snapshot -i -s ".ant-form"       # one part of the page
tauri-connector snapshot -i --no-split           # every row, however long
tauri-connector snapshot --mode accessibility    # roles, names and plain text, no refs
```

| Flag | Default | Description |
|---|---|---|
| `-i`, `--interactive` | off | Give elements refs (mode `ai`), but leave out [plain text](snapshot-budget.md#plain-text) such as paragraphs and messages |
| `--mode` | `ai` with `-i`, else `accessibility` | `ai`, `accessibility`, or `structure` (tag, id and classes, no text) |
| `-s`, `--selector` | | CSS selector of the part to show. No match is an error |
| `-c`, `--compact` | off | Leave out rows without a ref or a name |
| `--max-tokens` | 4000 | Budget for the printed text. Larger parts go to files. `0`: no limit |
| `--no-split` | off | Print every row, whatever the budget |
| `-d`, `--depth`, `--max-elements` | 0 | Limits of the walk through the page. `0`: no limit but the time |
| `--time-budget-ms` | 1000 | Time for the walk, at most 10000 |
| `--no-react`, `--no-portals` | off | Leave out React component names; leave portals where they are in the DOM |

After the tree, stderr tells which files have the larger parts, how many similar rows were folded, why a part of the page is missing, and how many refs there are. Refs of rows in files work too.

An element keeps its ref as long as it does not change, and a window never uses a number twice while the app runs. An `@e5` from an earlier snapshot still works, or the command fails with `stale_ref` or `ref_not_cached`; it never means another element. If it fails, and after a restart of the app, take a new snapshot. `get` can refuse a ref that `click` still accepts: one that only `act --dom`, `debug snapshot --dom` or an MCP tool has shown, once a later snapshot leaves it out. More: [Refs](mcp-tools.md#webview_dom_snapshot), [snapshot-budget.md](snapshot-budget.md).

With a plugin up to 0.17.12 each snapshot counts from `e0` again, so use only the refs of the last one. The CLI keeps them per window, for all terminals and agents of a user: if another one takes a snapshot, `@e5` means the element that it means there, and only the other one sees the warning about it. The CLI then knows the refs that its output has shown and those in the files of `snapshot`. It does not know those that are only in the files of `act --dom`, `debug snapshot --dom` or `batch`, nor those of a `webview_search_snapshot` in a `batch`. If `snapshot` only folded similar rows (`... 7 more`) and left out nothing else, it does not know those of the folded rows either, although a file shows them. With such a ref a command fails with `ref_not_cached` or `stale_ref`.

### snapshots

```bash
tauri-connector snapshots list                       # saved snapshots, newest first
tauri-connector snapshots read <id>                  # layout.txt: the text that was printed
tauri-connector snapshots read <id> subtree-0.txt    # one of the larger parts
tauri-connector snapshots read <id> refs.json        # all refs with role, name and selector
```

A snapshot is saved when parts of it went to files. The newest five are kept.

### find

```bash
tauri-connector find ".ant-table-row" --limit 5
tauri-connector find "Order saved" -s text       # a message or any other text
tauri-connector find "//button[@type='submit']" -s xpath
```

`-s` is `css` (default), `xpath`, `text` (part of the text, with case) or `regex` (ignores case). The last two find the innermost elements that match. They read all text of the page, also what `snapshot -i` leaves out, but not what is in iframes, shadow roots and the values of fields. They return hidden elements too: look at `visible`. `--limit` is 20. The result has `count` (all matches), `truncated`, and `elements[]` with `ref`, `tag`, `id`, `className`, `text`, `rect` and `visible`. Use a `ref` as `@e12` in any command that takes a target.

### get

| Command | Prints |
|---|---|
| `get title`, `get url` | Title and address of the page |
| `get text <target>`, `get html <target>` | Text content, inner HTML |
| `get value <target>` | Value of a field, or its `aria-valuenow` |
| `get attr <target> <name>` | One attribute, `null` if it is missing |
| `get box <target>` | `x`, `y`, `width` and `height` in the viewport |
| `get styles <target> [property]` | All computed styles, or the value of one property: `background-color`, `backgroundColor`, `--my-variable` |
| `get count <selector>` | Number of matches |

`get` only reads. It also works in a quarantined window.

### dom

`tauri-connector dom` prints the page's text and its last snapshot from the app's memory as JSON, at most 20,000 characters of each. `--max-chars <n>` changes that (`0`: no limit) and `--html` adds the page's HTML. If this copy may be outdated, the page is read again first: see [`get_cached_dom`](mcp-tools.md#get_cached_dom).

### pointed

`tauri-connector pointed` prints the element that the user marked last with Alt+Shift+Click in the app. Reading it also clears it. The app does not get this click if a connector command ran in the last 5 minutes; otherwise it does.

### eval

```bash
tauri-connector eval "document.title"
tauri-connector eval "const rows = document.querySelectorAll('tr'); rows.length"
tauri-connector eval --timeout 120000 "await loadAll(); return document.title"
```

The script is an expression, statements whose last expression is the result, or the body of an async function. The details and the possible failures are under [`webview_execute_js`](mcp-tools.md#webview_execute_js). `--timeout` is the deadline in milliseconds (default 30000, at most 600000). `--bring-to-front` shows and focuses the window first. A script counts as a possible change, so use `get` or `find` when you only want to read.

## Act on the page

| Command | What it does |
|---|---|
| `click <target>`, `dblclick <target>` | Clicks the centre of the element with the full sequence of pointer and mouse events |
| `hover <target>` | Runs JavaScript hover handlers. CSS `:hover` styles do not apply |
| `focus <target>` | Focuses the element |
| `fill <target> <text>` | Replaces the value of a field, or the text of a `contenteditable` element. An empty text clears it |
| `type <target> <text>` | Types key by key at the caret; a field without the focus gets the text at its end. Works in Monaco too, where `fill` is refused |
| `press <key>` | A key or combination in the focused element: `Enter`, `Escape`, `Meta+z`, `Control+Shift+ArrowLeft`. `Enter` submits a form or clicks the focused button, like a real key |
| `check <target>`, `uncheck <target>` | Checkbox, radio button or switch. Clicks only if the state differs, and fails if the state does not change |
| `select <target> <value...>` | Chooses options of a `<select>` by value or label |
| `scroll [direction] [pixels]` | Default `down 300`; also `up`, `left`, `right`. With `--selector <target>` it scrolls that element or its nearest scrollable ancestor. Without it: the container in the middle of the window, else the one with the focus, else the page. If that one is already at its end, the next scrollable container around it moves instead, or the page: see `container` in the result |
| `scrollintoview <target>` | Moves the element to the middle of the window. Fails if it stays hidden |

All of them run the same actions as the MCP tools. What they report and when they refuse is under [Acting on the page](mcp-tools.md#acting-on-the-page).

If the app no longer knows a ref, the CLI looks in the page for the element that it stored with it. It acts on this element or fails with `stale_ref`. It never uses an old selector, which may match another element now.

### drag

```bash
tauri-connector drag @e3 @e7
tauri-connector drag "#card" "400,300" --steps 20 --duration 500
tauri-connector drag "[draggable]" ".trash" --strategy html5dnd
```

The target can also be a point in the window, `"x,y"`. `-s`, `--steps` is the number of move events (10), `-d`, `--duration` the total time in milliseconds (300).

`--strategy` is `pointer` (pointer and mouse events), `html5dnd` (HTML5 drag events) or `auto` (default), which chooses `html5dnd` if the element or one around it is `draggable`. [Which library needs which](debug-playbook.md#7-drag-and-drop-does-not-work).

### locator

Finds an element by meaning and can act on it. No ref is needed.

```bash
tauri-connector locator --role button --name Save --action click
tauri-connector locator --label Email --action fill --value ann@example.com
tauri-connector locator --test-id total --action text
```

`--role`, `--name`, `--text`, `--label`, `--placeholder`, `--alt`, `--title` and `--test-id` must all match the same element. `--exact` compares the whole text. `--first`, `--last` and `--nth <n>` choose one of several matches. `--action` is `click`, `double-click`, `hover`, `focus`, `fill`, `type`, `select`, `check`, `uncheck`, `scroll-into-view` or `text`. `fill`, `type` and `select` need `--value`. See [`webview_locator`](mcp-tools.md#webview_locator).

### wait

```bash
tauri-connector wait ".toast" --state visible --timeout 10000
tauri-connector wait --text "Saved"
tauri-connector wait ".spinner" --state detached
tauri-connector wait --url "**/settings*" --load-state load
tauri-connector wait --fn "window.appReady === true"
```

All given conditions must hold at the same time. For `--text`, hidden text counts too. `--state` is `attached` (default), `detached`, `visible`, `hidden`, `enabled` or `editable`. `--load-state` is `domcontentloaded` or `load`; `interactive` and `complete` mean the same two. `--timeout` is 5000 ms. `--bring-to-front` shows and focuses the window first.

If the time runs out, the command fails with `condition_timeout` and exits 1. See [`webview_wait_for`](mcp-tools.md#webview_wait_for).

### act

Acts, waits for the result, and collects what was logged since the action.

```bash
tauri-connector act click @e5 --wait-text Saved --logs --ipc --runtime
tauri-connector act fill @e3 "ann@example.com" --wait-selector ".valid" --dom
tauri-connector act press Enter --wait-selector ".submitted" --screenshot
tauri-connector act drag @e3 --target-selector @e7 --wait-selector ".dropped"
```

The action is `click`, `fill`, `type`, `press`, `hover` or `drag`. `act press Enter` presses the key in the focused element, `act press @e3 --key Enter` in that one. `--wait-selector` and `--wait-text` name the expected result, `--timeout` (5000) how long to wait for it. `--dom`, `--screenshot`, `--logs`, `--ipc` and `--runtime` choose the evidence.

`verdict` is `passed`, `failed`, or `inconclusive` if there was no condition to wait for or it could not be checked. More: [`webview_act_and_verify`](mcp-tools.md#webview_act_and_verify).

## Screenshots and artifacts

```bash
tauri-connector screenshot /tmp/form.png
tauri-connector screenshot --name-hint login -m 1280          # the CLI chooses the file name
tauri-connector screenshot -s @e5 --name-hint submit          # one element
tauri-connector snapshot -i && tauri-connector screenshot --annotate
tauri-connector screenshot /tmp/window.png --source window_native --bring-to-front
```

| Flag | Default | Description |
|---|---|---|
| `[path]` | | A file ending in `.png`, `.jpg` or `.webp`, which also decides the format. Other picture types, such as `.gif`, are refused. Any other path is a directory, in which the CLI chooses the file name. Without a path it uses `--output-dir` or the app's artifact directory |
| `--name-hint` | | Part of a file name that the CLI chooses |
| `--overwrite` | off | Replace an existing file. Without it the picture gets another name beside that file |
| `-f`, `--format` | `png` | `png`, `jpeg`, `webp`, if the path does not decide it |
| `-q`, `--quality` | 80 | 1 to 100, for JPEG only |
| `-m`, `--max-width` | | In pixels. The aspect ratio is kept |
| `-s`, `--selector` | | One element, as ref or CSS selector |
| `--target` | | Instead of `--selector`: a strict locator as JSON, for example `'{"by":"role","value":"dialog"}'` |
| `--annotate` | off | Draw a label on each element in the picture whose `@eN` is from the last `snapshot -i` of the whole page, or from a later read such as `find`. Elements that are new since then have none yet. With a plugin up to 0.17.12, a label can be drawn on another element than `annotations` says. The CLI names these refs in a warning, and they fail with `stale_ref` |
| `--source` | `auto` | `webview_native`, `window_native`, `dom_rendering`: [what they show](mcp-tools.md#webview_screenshot) |
| `--bring-to-front` | off | Unminimize, show and focus the window first. A hidden window draws nothing and fails with `window_not_visible` |

Two more flags change nothing: `--redaction required` is always in force, and `--allow-window-preparation` is always refused.

`downscale.applied` is true when the captured region was reduced from `originalPx` to `imagePx`. A smaller `--max-width` gives `reason: "max_width"` without a budget warning. Cropping alone and changing format alone leave `applied` false.

Read `path` in the output: it is where the picture really is. The output also has `sha256`, `width`, `height`, `sizeKb`, `warnings`, `captureSource`, `viewport`, `viewportCrop`, `downscale` and `artifact`. `artifact.artifactId` (`shot_...`) is the id for the commands below. `viewportCrop.basis` says what the picture shows: `css_viewport` (exactly the page), `client_area` (the window without its title bar), `uncropped` (the whole window) or `not_reported` (old plugin).

If the page changes or reloads during the capture, the picture is taken again. If something keeps moving, you get the picture with the warning `page_changed_during_capture`. If the page keeps reloading, the command fails with `page_navigating` or `capture_context_changed`; try again when it is quiet. If the page does not answer, `screenshot` without `--selector`, `--target`, `--annotate` and `--source` takes a plain picture of the window, in which nothing is blacked out, with the warning `legacy_renderer`. What is blacked out otherwise, and what else can go wrong: [`webview_screenshot`](mcp-tools.md#webview_screenshot).

### artifacts

```bash
tauri-connector artifacts list --kind screenshot -l 20
tauri-connector artifacts show <id>                      # what it is, and its file
tauri-connector artifacts compare <before> <after> --threshold 0.01
tauri-connector artifacts prune --keep 50
```

- `show` and `compare` take ids, or paths of files. `show` knows only files in the list.
- `compare` prints how much differs, and `passed`, which says whether that is at most `--threshold` (0 to 1, default 0). If it is more, the exit code is 1. Take both pictures with the same source, format and size.
- `prune` removes the older entries and their files. `--kind` limits it to one kind, `--manifest-only` keeps the files.
- The picture that belongs to an element picker's result is only in the app's memory. `show <id> --save` writes it to a file.

## Element picker

The user points at an element in the app and confirms it. If the app has a workflow token, set `TAURI_CONNECTOR_WORKFLOW_TOKEN`.

```bash
tauri-connector select-element --request-key pick-1      # start, and wait up to 10 s
tauri-connector picker get <picker-id> --wait-ms 10000   # exit code 2: not chosen yet, ask again
tauri-connector picker cancel <picker-id>
```

`picker start` starts it without waiting. Both start commands take `--timeout-ms` (how long the picker stays open, 5000 to 120000, default 60000), `--wait-ms` (0 to 10000), `--no-screenshot`, and `--screenshot-source` with the values of `--source`.

Exit code 0 means selected, or a successful `cancel`; 2 means still open; 1 is everything else, including an expired picker. If the answer to a start is lost, start again with the same `--request-key` and options and you get the same picker. The result is described under [`webview_select_element`](mcp-tools.md#webview_select_element).

## Logs and debug context

```bash
tauri-connector logs -n 100 -l error,warn
tauri-connector runtime -l error --kind network
tauri-connector logs --previous                           # the run before the last restart
tauri-connector debug mark before-save                    # prints markId
tauri-connector runtime --since-mark <markId>
tauri-connector debug snapshot --dom --logs --runtime --ipc --events --screenshot
tauri-connector clear logs
```

| Command | Flags |
|---|---|
| `logs`: console output of the window | `-n`, `--lines` (20), `-l`, `--level`, `-f`, `--filter`, `-p`, `--pattern`, `--since-mark`, `--previous` |
| `runtime`: uncaught errors, failed requests, navigation | `-n`, `--lines` (100), `-k`, `--kind`, `-l`, `--level`, `-p`, `--pattern`, `--since`, `--since-mark`, `--previous` |
| `debug mark [label]` | |
| `debug snapshot`: several of these in one answer | `--dom`, `--screenshot`, `--logs`, `--ipc`, `--events`, `--runtime`: what to include, all off by default. `--since`, `--since-mark`, `--max-tokens`, `--screenshot-name-hint` |
| `clear <what>` | `logs`, `ipc`, `events`, `runtime` or `all` |

`--level` and `--kind` take lists with commas. `--pattern` is a regular expression and `--filter` a substring; both look at the whole stored entry. `--previous` reads what the same executable logged in its last finished run, for example before a crash; it cannot be combined with `--since-mark`, because marks belong to the present run, and `runtime --previous` takes `--kind` or `--pattern`, not both. The rules are the same for all logs: [Filters](mcp-tools.md#filters).

`logs` prints one line per message: `14:03:21.250 -06:00 ERROR message`, in local time with its offset from UTC. The screenshot of `debug snapshot` and `act` is a JPEG file, whose path is in the output. If entries or a whole part are missing, stderr says which and why. That does not change the exit code.

## IPC and events

```bash
tauri-connector ipc exec greet -a '{"name":"Ann"}'
tauri-connector ipc monitor                               # record from now on
tauri-connector ipc captured -p "save_" -l 50
tauri-connector ipc unmonitor
tauri-connector events listen order-saved,order-failed
tauri-connector events captured -p "order"
tauri-connector events stop
tauri-connector emit order-saved -p '{"id":7}'
```

| Command | Flags |
|---|---|
| `ipc exec <command>`: call a Tauri command as the page would | `-a`, `--args`: JSON object. `--timeout`: milliseconds (15000, at most 600000) |
| `ipc monitor`, `ipc unmonitor`: record the IPC calls of one window | |
| `ipc captured` | `-f`, `--filter`, `-p`, `--pattern`, `--since` (milliseconds since 1970), `--since-mark`, `--previous`, `-l`, `--limit` (100) |
| `events listen <names>`, `events stop` | Names with commas. Both apply to the whole app, or to one window if you give `--window-id` |
| `events captured` | `-p`, `--pattern`, `--since`, `--since-mark`, `--previous`, `-l`, `--limit` (100) |
| `emit <event>`: to all windows | `-p`, `--payload`: any JSON |

If the command's Rust code returns an error, `ipc exec` exits 1. The command may still have changed something.

### Capture sessions

A session of your own, which other clients and `clear` do not touch:

```bash
tauri-connector ipc capture start --commands save_order --result-policy preview
tauri-connector ipc query <session-id> --phase failed
tauri-connector ipc capture status <session-id>
tauri-connector ipc capture stop <session-id>
```

`start` takes `--result-policy` and `--argument-policy` (`metadata` by default, or `preview`), `--commands` (a list with commas) and `--follow-pages`. `query` takes `--cursor`, `--invocation-id`, `--phase` (`started`, `succeeded`, `failed`), `--limit` (100, at most 500) and `--max-bytes` (32768). What the policies show and what a query proves: [`ipc_capture`](mcp-tools.md#app-identity-health-and-ipc-capture-sessions).

## Windows and app state

| Command | Prints |
|---|---|
| `windows` | The windows with label, title and state |
| `windows focus` | Unminimizes, shows and focuses the window (`--window-id`). It does not need the page, so it works when page commands fail with `window_not_visible`. `focused: false`: the system refused the focus |
| `resize <width> <height>` | New size in logical pixels |
| `state` | App name, version, Tauri version, debug or release, system, windows |
| `identity` | Which app answers: app id, versions, project, process instance |
| `bridge` | Which windows have a connected page, and scripts that are still running |
| `runtime-health` | Socket, bridge and page, checked one by one. `--depth` is `transport`, `bridge` or `runtime` (default), `--timeout-ms` 100 to 10000 (2000) |
| `resources` | What a `resource_busy` error refers to: running commands (`active ...`, not from plugins up to 0.17.12) and quarantines with their request id, reason and the time left. Also late results. `resources release <requestId>` or `resources release --all` ends a quarantine: [check the app first](troubleshooting.md#busy-windows-and-quarantines) |

## Workflows

Sends known steps to the app, which runs them. Set `TAURI_CONNECTOR_WORKFLOW_TOKEN`; only `capabilities` works without it. The format of a spec and the fields of a report are in [mcp-tools.md](mcp-tools.md#workflow-tools).

```bash
tauri-connector workflow capabilities
tauri-connector workflow run steps.json --wait-ms 30000
tauri-connector workflow get <runId> --include evidence
tauri-connector workflow get <runId> --evidence-id <id> --offset 0
tauri-connector workflow cancel <runId>
tauri-connector workflow resume <runId> --expected-revision 7 --checkpoint-id <id> --intent reconcile
```

- `run` takes a file, inline JSON, or `-` for stdin. `--wait-ms` (0 to 30000, default 1000) is how long the command waits for the result. The run itself continues in the app. A spec without `windowId` uses `--window-id`; a `windowId` in the spec or in a step wins.
- `get` takes `--cursor`, `--include` (`steps`, `events`, `evidence`), and `--evidence-id` with `--offset` to read one piece of evidence in parts. It never acts.
- `cancel` sends no further steps. Nothing is undone.
- `resume` needs all three flags, with the values from the latest report.

| Exit code | Meaning |
|---|---|
| 0 | Completed, and neither the goal nor the verdict failed |
| 1 | Failed or cancelled, or the request was rejected |
| 2 | Queued, running, paused, interrupted, or the verdict is inconclusive |

A code other than 0 does not prove that nothing happened. If the answer to `run` is lost, send the identical file again, with the same `--window-id`: the app knows its [`runKey`](mcp-tools.md#spec) and gives you the run that exists. For another window it answers `run_key_conflict`.

## Batch

```bash
tauri-connector batch flow.json --mode parallel --save report.json
echo '[{"tool":"bridge_status"},{"tool":"read_logs","args":{"level":"error"}}]' | tauri-connector batch -
```

Runs a list of MCP tool calls and prints one report. The argument is a file, inline JSON or `-` for stdin: an object as for [`batch_actions`](mcp-tools.md#batch_actions), or only the array of actions.

| Flag | Description |
|---|---|
| `--mode` | `sequential` (default) or `parallel` |
| `--continue-on-error` | Also run the remaining actions after a failure, except those that depend on the failed one |
| `--max-parallel` | How many actions may run at once |
| `--save` | Also write the report to this file |

Actions without a `windowId` use `--window-id`. The command exits 1 if any action failed or was skipped.

## Commands that need no app

### status

`tauri-connector status` lists every app it can find, one per line, and the one that other commands would use:

```
connected: 127.0.0.1:9555 (PidFile) project="shop" app=Shop id=com.example.shop plugin=0.18.2
instances:
  ready 127.0.0.1:9555 pid=4711 project="shop" app=Shop id=com.example.shop plugin=0.18.2 file=/src/shop/src-tauri/target/.connector.json
```

| State | Meaning |
|---|---|
| `ready` | It answers |
| `unresponsive` | The app runs, but did not answer within 1.5 s. It may be busy or paused in a debugger. Try again |
| `stale` | The recorded PID still exists but the endpoint refused the connection or answered as another app |
| `failed` | The app runs, but its connector did not start. The reason is in the next line, usually a port that is taken |
| `unauthorized` | It needs the workflow token to say who it is |
| `legacy_plugin` | Its plugin is too old to say who it is |

Both text and JSON lists omit exited local PIDs. On macOS and Linux they also omit stale records when the PID now runs a differently named executable. A refused connection alone never removes an instance. The files stay on disk so a nearby record can still prevent a connection to an unrelated app. If `stale_pid_file` names a file, restart the original app to replace it or remove that file after verifying that its original process has exited.

If no app can be selected, the reason follows `connected: none`, and the exit code is 1. `status` also warns when several `tauri-connector` binaries with different versions are installed, when the CLI and the app's plugin differ, when the local Homebrew formula is old, and when the screen is locked. With `--json` the fields are `resolved`, `resolveError`, `instances`, `versionWarnings` and `screenLocked`.

### doctor

`tauri-connector doctor`, run in the project directory, checks the whole setup and prints a `Fix:` line for each problem.

- **Environment**: the CLI's version, other copies of it on this computer, and the project that was found
- **Plugin Setup**: the plugin dependency and its feature, the registration in the Rust code, the capability, the dev script, and optional frontend parts. The app itself has to depend on the plugin, also if a helper crate registers it. Then the conditions on the app's calls of that crate count too. The code that adds the capability needs the same condition as the plugin
- **Runtime**: the app that every other command would use, whether it is the app of this project, its `.connector.json`, ports and plugin version. An app of another project is a failure, also if both are in one Cargo workspace. If `doctor` cannot tell, it warns. An app that runs but does not answer is a failure too. The flags and variables that [choose an app](#which-app-a-command-uses) count here too. If the flags name an app of another project, the files of that project are checked. `--no-runtime` leaves this section out, for example in CI
- **Integration**: the connector's entries in `.mcp.json` and `~/.claude.json`, the hook, and the copies of this skill in the project and in the home folder. For a copy that is older than the CLI it prints the command that replaces it, scripts included

When the running plugin records an exact `TAURI_CONNECTOR_MCP_PORT` override, a different MCP client port produces a warning. Keep the default URL in the shared `.mcp.json` and use the reported session URL for this run. Selecting a WebSocket with `--port` or a project with `--project` alone does not establish an MCP override. Older plugins do not record the source.

`✓` is fine, `!` a warning, `✗` a failure and `-` only information. Nothing but a failure makes it exit 1.

`--json` prints the same as data, with all repairs in `fixes`, the running app in `app` and the kind of setup in `setup_pattern` ([SETUP.md](../SETUP.md#without-a-cargo-feature)).

### hook

`tauri-connector hook install` adds a `UserPromptSubmit` hook to `.claude/settings.local.json` in the current directory. While the project's app runs, Claude Code then sees its ports and the connector tools with each prompt. Run it again after you moved the project; it repairs the existing entry. If only the repository's `.claude/settings.json` runs the hook, it adds no second entry and only writes the script. `tauri-connector hook remove` takes the hook out of both files. Other settings stay as they are. If a command of yours runs the script and does something else too, both commands stop, change nothing, and name the file and the command. On Windows the hook does not find the app and prints nothing.

### skills

The CLI contains these documents in the version that fits it.

```bash
tauri-connector skills list
tauri-connector skills get cli-commands            # print one
tauri-connector skills path mcp-tools              # write it to a cache directory and print the path
```

### update

`tauri-connector update` downloads the newest release and replaces the CLI binary, after a check that the new one runs. `--check` only looks. On Windows the old version stays beside it as `tauri-connector.old` until the next update. It does not update `tauri-connector-mcp` or the plugin in your app. If you installed with Homebrew, use `brew update && brew upgrade tauri-connector`.

## Bun scripts

Small scripts for places where neither MCP nor the CLI is available. They need `bun` and nothing else, and lie in `scripts/` next to `SKILL.md`:

```bash
SCRIPTS=<directory of SKILL.md>/scripts
bun run $SCRIPTS/snapshot.ts
bun run $SCRIPTS/click.ts "#save"
```

| Script | Arguments |
|---|---|
| `snapshot.ts` | `[mode] [selector]`, `--max-tokens <n>`, `--no-split`, `--no-react`, `--no-portals`. The mode is `ai` (default), `accessibility` or `structure` |
| `find.ts`, `click.ts`, `hover.ts` | `<selector> [strategy]`: `css` (default), `xpath` or `text`. `hover.ts --off` leaves the element |
| `fill.ts` | `<selector or @ref> <text>`, `--window <label>` |
| `drag.ts` | `<selector> <selector or x,y>`, `--steps`, `--duration`, `--strategy` |
| `wait.ts` | `<selector> [milliseconds]`, or `<text> --text [milliseconds]`. Default 10000 |
| `eval.ts` | `<script>`, `--timeout <milliseconds>` |
| `screenshot.ts` | `[path] [max width]`. Default `/tmp/screenshot.png` and 1280. The extension decides the format |
| `logs.ts` | `[lines] [filter]`, `--level`, `--pattern` |
| `events.ts` | `listen <a,b>`, `captured` with `--pattern`, `--since`, `--limit`, or `stop` |
| `state.ts`, `windows.ts [label]` | App state; windows |
| `resources.ts` | `[list]`, `release <requestId>`, `release --all` |
| `workflow.ts` | `capabilities`, or `run`, `get`, `cancel`, `resume` with the MCP arguments as JSON or `@file.json`: `workflow.ts run '{"spec": {...}}'` |

They work in the window `main`. They print JSON, except `logs.ts` and `screenshot.ts`, which print lines of text. They use the newest app that has a `.connector.json` near the working directory, or else the only app that answers on ports 9555 to 9655. Of the environment variables they know these: `TAURI_CONNECTOR_HOST`, `TAURI_CONNECTOR_PORT`, `TAURI_CONNECTOR_PORT_RANGE`, `TAURI_CONNECTOR_PID_FILE`, `TAURI_CONNECTOR_APP_ID`, `TAURI_CONNECTOR_ANY_APP` and `TAURI_CONNECTOR_WORKFLOW_TOKEN`. `TAURI_CONNECTOR_TIMEOUT` is the time in milliseconds that a command without a limit of its own may take in the app (default 15000).
