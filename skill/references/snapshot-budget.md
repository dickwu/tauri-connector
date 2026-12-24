# Large snapshots and overlays

How a snapshot of a big page stays small, where the rest of it is, and how modals and floating windows appear. The parameters are listed under [`webview_dom_snapshot`](mcp-tools.md#webview_dom_snapshot) and [`snapshot`](cli-commands.md#snapshot).

## The budget

The text of a snapshot has a budget of 4000 tokens (about 14,000 characters). This is the default for MCP, the CLI, the Bun scripts and the WebSocket. Change it with `maxTokens`; `maxTokens: 0`, `noSplit: true` or `--no-split` return every row.

A small answer is usually better than a big one. If you know the area, pass its `selector`. If you look for something, search instead: `webview_search_snapshot` also searches the rows that went into files. A message or any other text is found by `webview_find_element`, because a snapshot with refs has no [plain text](#plain-text).

```bash
webview_dom_snapshot()                                      # 4000 tokens, the rest in files
webview_search_snapshot(pattern: "submit|confirm", context: 3)
webview_find_element(selector: "Order saved", strategy: "text")
webview_dom_snapshot(selector: "#orders")                   # one area
webview_dom_snapshot(maxTokens: 0)                          # every row

tauri-connector snapshot -i
tauri-connector snapshot -i -s "#orders"
tauri-connector snapshot -i --no-split
tauri-connector find "Order saved" -s text
```

## What the text leaves out

`meta.inlineComplete: true` means that every row is in the text. Otherwise one of these applies:

| What happened | How you see it | Where the rest is |
|---|---|---|
| **Split**: a part was too large | A line `- [subtree: <label>] (<n> tokens, ...)` in its place, and `meta.split` | In a file: `meta.subtreeFiles[]` has the `label` and the `path` of each |
| **Folded**: five or more similar siblings, such as table rows or list items | The first two, then `... <n> more <label> items`, and `meta.collapsedCount` | In a file, as above. Without a budget nothing is folded |
| **Cut off**: the page was too large or too slow to read | A last line `# ... truncated`, and `meta.truncatedReason`: `maxElements`, `maxDepth` or `time` | Nowhere. Take a snapshot of one part with `selector`, or raise the limit (`timeBudgetMs` up to 10000) |

If the page does not fit into the budget, open overlays come first, so the dialog you are working on stays in the text. The open list of a select in a dialog comes even before the dialog. The place where an overlay belongs then says `- [overlay o1: shown above]`.

Refs in files work like those in the text ([in the CLI not always](cli-commands.md#snapshot), if the app has a plugin up to 0.17.12). Password fields and elements with `data-connector-sensitive` or `data-sensitive="true"` show `[redacted]` instead of their name.

A snapshot never shows the value of an `<input>` or a `<textarea>`, nor what is inside an iframe or a shadow root. Read a value with `tauri-connector get value @e3` or with `webview_execute_js`. `shadowDom: true` adds open shadow roots.

Elements with `aria-hidden="true"`, `inert`, `hidden`, `display: none` or `visibility: hidden` are not in a snapshot either, nor is anything in them. The first two can still be visible to the user: many dialog libraries set them on the rest of the page while a dialog is open. A snapshot with the `selector` of such a part shows it, and `webview_find_element` finds what is in it. Mode `structure` shows the parts with `aria-hidden` and `inert`.

### Plain text

In mode `ai`, the default of the tools and what `snapshot -i` uses, a row shows a text only if it is the name of the element, as for a button, a link, a heading or a table cell. The row of a paragraph, a message, a list item or a text in a dialog does not show it: `<p>Order saved</p>` is `- p`, and a message with `role="alert"` is `- alert`. So a search in this mode does not find such a text.

- **Look for a text** with `webview_find_element(selector: "Order saved", strategy: "text")`, or for a pattern with `strategy: "regex"`. It reads the whole text of every element, but not what is in iframes, shadow roots and the values of fields. It returns hidden elements too: look at `visible`.
- **Wait for a text** with `webview_wait_for(text: "Order saved")`.
- **Read the texts in their places** with `mode: "accessibility"` (CLI: `snapshot` without `-i`). It has rows such as `text "Order saved"`, but no refs. Each text ends there after 200 characters and is split at inner tags: `Order <b>#123</b> confirmed` becomes `text "Order confirmed"` and `text "#123"`. So do not search in it for a whole sentence.

`mode: "structure"` has no text at all, only tag, id, classes and `data-testid`. If a search finds nothing, its `hint` says which texts the mode misses.

## The files

They are in `<log_dir>/snapshots/<snapshotId>/`; `log_dir` is in `.connector.json`.

| File | Content |
|---|---|
| `layout.txt` | The text of the answer |
| `subtree-0.txt`, ... | The parts that were split off or folded |
| `refs.json` | Every ref with role, name and selector (`meta.allRefsPath`) |
| `meta.json` | Time, window and the list of the files |

Read them by path, or with `tauri-connector snapshots list` and `tauri-connector snapshots read <snapshotId> subtree-0.txt`. Only the newest five snapshots with files are kept, so read them soon. If the files cannot be written, `meta.splitFailed` is `true` and `meta.splitError` says why; use `maxTokens: 0` then.

`tauri-connector snapshot --compact` leaves out rows that have neither a ref nor a name. Lines that stand for something missing always stay.

## Overlays and floating windows

A snapshot of the whole page (`ai` or `accessibility`) starts with a line about open modals, drawers, floating windows and docks. `meta.overlays[]` has the same as data:

```
# overlays: o1 "Create order" [focused, modal, z=1000, 640x500] | o2 "Notes" [z=702, 520x420] -- rescope via meta.overlays[].selector
```

- The focused overlay is first, then the others by z-index. In the tree they are marked in place: `[overlay=o1, z=1000, focused, modal]`.
- To see one overlay only, pass its `selector` from `meta.overlays[]`. This works even if several windows of the same kind are open.
- Read the list again after each action. The numbers `o1`, `o2` change when windows come to the front, so never build a selector from them, not even `[data-connector-overlay="o1"]`.
- `modal: true` means that the overlay blocks the page behind it: `aria-modal="true"`, a layer over the whole window, or a backdrop. A floating window has `modal: false`, because the page behind it can still be used. It is a real dialog all the same.
- A snapshot with `selector` has no list of overlays.
- A window that is minimised or closed but still in the DOM (`display: none`) is not shown. If you know its selector, a snapshot of it still shows its content.
- A dialog that is in neither the list nor the tree is probably a Tauri window of its own: `manage_window(action: "list")`, then pass its `windowId`.

**What is recognised.** `role="dialog"` and `role="alertdialog"`, an open `<dialog>` or popover, and any visible element with `position: fixed`, a numeric z-index and at least 96x40 pixels. If you build your own modals, give the root `role="dialog"` with an `aria-label`, or the attribute `data-connector-overlay`. An `id`, `data-modal-key` or `data-testid` that is different for each window gives you a stable selector.

## Portals and Ant Design

Component libraries mount menus, selects and modals at the end of `<body>`. A snapshot shows such a portal under its trigger if `aria-controls` or `aria-owns` connects them, and otherwise at the end of the tree. A snapshot with `selector` has only the portals that an element in that part names this way. Ant Design's lists only render the rows you can see. They are marked `virtual-scroll`: scroll them and take another snapshot to see more.

Useful selectors for Ant Design: `.ant-modal-content`, `.ant-drawer-body`, `.ant-form`, `.ant-table-wrapper`, `.ant-select-dropdown`.
