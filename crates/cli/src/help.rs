//! The overview that `tauri-connector examples` prints.

pub const OVERVIEW: &str = r##"
tauri-connector CLI - interact with Tauri apps

USAGE:
  tauri-connector <command> [args...]

WORKFLOWS:
  workflow capabilities             Inspect application support
  workflow run spec.json --wait-ms 30000
  workflow get <runId>               Read a run, also after a disconnect or app restart
  workflow get <runId> --evidence-id <id> [--offset <nextOffset>]
  workflow cancel <runId>            Stop future dispatch; no rollback
  workflow resume <runId> --expected-revision 7 --checkpoint-id <id> --intent reconcile
  Set TAURI_CONNECTOR_WORKFLOW_TOKEN to the trusted host workflow token.
  Exit codes: 0 completed, 1 failed/cancelled, 2 running/paused/unknown.

CONNECTION:
  Resolves the connector endpoint as:
  --host/--port > TAURI_CONNECTOR_* env > .connector.json > port scan
  Every command uses the same discovery as `status`: a verified live
  .connector.json under the cwd or its ancestors (incl. src-tauri/target),
  else the single verified running app (several: ambiguous_app).
  --project, --app-id or --app-instance-id choose between running apps,
  --window-id between the windows of the app (default main).

STATUS:
  status [--json]                    Show discovered instances and selected endpoint
  bridge                             Show connected internal webview bridge clients
  resources                          Show running commands and quarantines
  resources release <id>|--all       Lift a quarantine after checking the app

SNAPSHOT:
  snapshot [-i] [-c] [-d N] [-s "#selector"] [--max-tokens N] [--no-split]
    Print the page as a text tree. Flags:
      -i  Give refs (@eN) to the elements you can act on, but leave out plain text
          such as paragraphs and messages
      -c  Compact: rows with a ref or a name; markers for left-out rows stay
      -d  Max depth
      -s  Scope to CSS selector
      --max-tokens      Max tokens for inline result (0=unlimited, default 4000);
                        the rest goes to subtree files
      --no-split        Print every row inline, no subtree files
      --time-budget-ms  How long the page may take (default 1000, max 10000)

SNAPSHOTS:
  snapshots list                    List recent snapshot sessions
  snapshots read <uuid> [file]      Read a subtree file (default: layout.txt)

INTERACTIONS (use @eN refs from snapshot -i):
  click <@ref|selector>              Click an element
  dblclick <@ref|selector>           Double-click
  hover <@ref|selector>              Hover over element
  drag <source> <target> [opts]      Drag element to target
  focus <@ref|selector>              Focus an element
  fill <@ref|selector> <text>        Clear and fill input
  type <@ref|selector> <text>        Type text character by character
  check <@ref|selector>              Check checkbox
  uncheck <@ref|selector>            Uncheck checkbox
  select <@ref|selector> <val...>    Select option(s)
  scrollintoview <@ref|selector>     Scroll element into view

KEYBOARD:
  press <key>                        Press a key (Enter, Tab, Escape, etc.)

SCROLL:
  scroll [up|down|left|right] [amount] [--selector <sel>]

GETTERS:
  get title                          Page title
  get url                            Current URL
  get text <@ref|selector>           Text content
  get html <@ref|selector>           Inner HTML
  get value <@ref|selector>          Input value
  get attr <@ref|selector> <name>    Attribute value
  get box <@ref|selector>            Bounding box
  get styles <@ref|selector> [prop]  Computed styles, or one property
  get count <selector>               Element count

WAIT:
  wait <selector> --state visible    Wait for element state
  wait --text "Success"              Wait for text
  wait --url "**/settings*"          Wait for URL glob
  wait --fn "window.ready === true"  Wait for JS condition
  wait --load-state load             Wait for the document (or domcontentloaded)

SCREENSHOT:
  screenshot [path] [--selector @eN] [--annotate] [-f png|jpeg|webp] [-q 80] [-m 1280]
    A path ending in .png, .jpg, .jpeg or .webp is the file, and that ending
    decides the format. Any other path is a folder (default: the app's
    artifacts/screenshots). An existing file stays and the new one gets another
    name, unless --overwrite is given. -q is for JPEG only.

LOCATOR:
  locator --role button --name Save --action click
  locator --label Email --action fill --value user@example.com

ARTIFACTS:
  artifacts list [--kind screenshot]  List artifact manifest entries
  artifacts show <id|path> [--save]   Show metadata and file; --save writes a
                                      capture kept in memory to one
  artifacts compare <before> <after> [--threshold 0.01]
                                      Exits 1 if they differ by more than that
  artifacts prune --keep 50           Prune older artifacts

DEBUG:
  debug mark [label]                 Create a timestamp mark
  debug snapshot [--dom --logs]      Collect bundled debug context
  act click @e5 --wait-text Success  Act, wait, and collect fresh evidence
  act press @e5 --key Enter          Press a key on an element

LOGS:
  logs [-n 20] [-f "filter"] [-l warn,error]   Console logs
  runtime [-n 100] [-l error] [-k network]     Captured runtime failures/navigation/network
  clear logs|ipc|events|runtime|all            Clear persisted captures
    logs, runtime, ipc captured and events captured also take:
      --since-mark <markId>  Only entries since a `debug mark`
      --previous             The log of the app's previous run (after a crash)

DOM:
  dom [--max-chars N] [--html]       The page's text and last snapshot as JSON

FIND:
  find <selector> [-s css|xpath|text|regex] [--limit N]

WINDOW:
  windows                            List windows
  windows focus                      Unminimize, show and focus the window
  resize <width> <height>            Resize window
  pointed                            Alt+Shift+Click element info

IPC:
  ipc exec <command> [-a '{"k":"v"}'] [--timeout 15000]
                                      Execute Tauri IPC command
  ipc monitor                         Start IPC monitoring
  ipc unmonitor                       Stop IPC monitoring
  ipc captured [-f filter] [-l 100]   Get captured IPC traffic

EVENTS:
  events listen <event,...>           Record Tauri events of the whole app, or
                                      of one window with --window-id
  events captured [-p regex] [-l 100] Get recorded events
  events stop                         Stop recording
  emit <event> [-p '{"k":"v"}']       Emit custom Tauri event

OTHER:
  eval <js-expression>               Execute JavaScript
  batch spec.json                    Run a list of MCP tool actions
  state                              App metadata
  skills list|get|path               Read bundled skill docs from this binary
  doctor [--json] [--no-runtime]     Diagnose current project setup
  examples                           This overview

EXAMPLES:
  tauri-connector snapshot -i -c
  tauri-connector click @e7
  tauri-connector fill @e5 "user@example.com"
  tauri-connector screenshot --name-hint debug -m 1280
  tauri-connector snapshot -i && tauri-connector screenshot --annotate --name-hint map
  tauri-connector locator --role button --name Save --action click
  tauri-connector act click @e7 --wait-text Success --logs --ipc --runtime
  tauri-connector drag @e3 @e7 --steps 15 --duration 500
  tauri-connector drag "#item" ".drop-zone" --strategy pointer
  tauri-connector find "Submit" -s text --limit 5
  tauri-connector ipc exec greet -a '{"name":"world"}'
  tauri-connector emit my-event -p '{"foo":42}'
  tauri-connector resize 1024 768
  tauri-connector eval "document.title"
"##;

#[cfg(test)]
mod tests {
    use super::OVERVIEW;
    use crate::args::Cli;
    use clap::{CommandFactory, Parser};

    /// The words of a shell command, without their quotes.
    fn words(command: &str) -> Vec<String> {
        let mut words = vec![String::new()];
        let mut quote = None;
        for c in command.chars() {
            match (c, quote) {
                (' ', None) => words.push(String::new()),
                ('"' | '\'', None) => quote = Some(c),
                (c, Some(open)) if c == open => quote = None,
                (c, _) => words.last_mut().unwrap().push(c),
            }
        }
        words
    }

    #[test]
    fn every_example_can_be_run_as_it_is() {
        let (_, examples) = OVERVIEW.split_once("\nEXAMPLES:\n").unwrap();
        let commands: Vec<&str> = examples.trim().split('\n').collect();
        assert!(commands.len() > 5);
        for command in commands.iter().flat_map(|line| line.split(" && ")) {
            if let Err(error) = Cli::try_parse_from(words(command.trim())) {
                panic!("{command}: {error}");
            }
        }
    }

    #[test]
    fn every_flag_in_the_overview_exists() {
        fn collect(command: &clap::Command, flags: &mut Vec<String>) {
            let long = command.get_arguments().filter_map(|flag| flag.get_long());
            flags.extend(long.map(|name| format!("--{name}")));
            for command in command.get_subcommands() {
                collect(command, flags);
            }
        }
        let mut flags = Vec::new();
        collect(&Cli::command(), &mut flags);
        let named = OVERVIEW
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .filter(|word| word.starts_with("--"));
        for flag in named {
            assert!(flags.iter().any(|known| known == flag), "{flag}");
        }
    }
}
