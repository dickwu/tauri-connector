//! Command-line definitions. `run/` maps them to commands.

use std::ffi::OsStr;
use std::path::PathBuf;

use clap::builder::{
    NonEmptyStringValueParser, PossibleValue, PossibleValuesParser, StringValueParser,
    TypedValueParser,
};
use clap::{Parser, Subcommand};

use crate::{commands, inspection};

const LOG_LEVELS: [&str; 5] = ["error", "warn", "info", "log", "debug"];
const RUNTIME_KINDS: [&str; 5] = [
    "window_error",
    "unhandledrejection",
    "network",
    "navigation",
    "resource_error",
];

/// One of a few words, in any case and with or without blanks around it.
#[derive(Clone)]
struct OneOf(PossibleValuesParser);

impl OneOf {
    fn new<T: Into<PossibleValue>>(words: impl IntoIterator<Item = T>) -> Self {
        Self(PossibleValuesParser::new(words))
    }
}

impl TypedValueParser for OneOf {
    type Value = String;

    fn parse_ref(
        &self,
        command: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<String, clap::Error> {
        let word = value.to_string_lossy().trim().to_lowercase();
        self.0.parse_ref(command, arg, OsStr::new(&word))
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        self.0.possible_values()
    }
}

/// Words with commas between them. People write `error, warn` or leave a comma
/// at the end, so blanks around a word and empty words do not count.
#[derive(Clone)]
pub struct ListOf<P>(P);

impl<P: TypedValueParser<Value = String>> TypedValueParser for ListOf<P> {
    type Value = Vec<String>;

    fn parse_ref(
        &self,
        command: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &OsStr,
    ) -> Result<Vec<String>, clap::Error> {
        let list = StringValueParser::new().parse_ref(command, arg, value)?;
        let mut words: Vec<&str> = list.split(',').map(str::trim).collect();
        words.retain(|word| !word.is_empty());
        if words.is_empty() {
            // The parser of the words reports that there is none.
            words.push("");
        }
        let words = words.iter().map(OsStr::new);
        words
            .map(|word| self.0.parse_ref(command, arg, word))
            .collect()
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        self.0.possible_values()
    }
}

/// Names that only the app can check.
pub fn names() -> ListOf<NonEmptyStringValueParser> {
    ListOf(NonEmptyStringValueParser::new())
}

/// `document.readyState` has another name for each of them.
fn load_states() -> OneOf {
    OneOf::new([
        PossibleValue::new("domcontentloaded").alias("interactive"),
        PossibleValue::new("load").alias("complete"),
    ])
}

#[derive(Parser)]
#[command(
    name = "tauri-connector",
    about = "CLI for interacting with Tauri apps",
    version = env!("CARGO_PKG_VERSION"),
)]
pub struct Cli {
    /// Explicit connector host (overrides discovery)
    #[arg(long, global = true)]
    pub host: Option<String>,
    /// Explicit connector WebSocket port (overrides discovery; default
    /// TAURI_CONNECTOR_PORT, the exact port an app pinned with that variable)
    #[arg(long, global = true)]
    pub port: Option<u16>,
    /// Select a discovered app by identifier
    #[arg(long, global = true)]
    pub app_id: Option<String>,
    /// Lock the exact application process instance (also TAURI_CONNECTOR_APP_INSTANCE_ID)
    #[arg(long, global = true)]
    pub app_instance_id: Option<String>,
    /// When a nearby .connector.json names an app that is no longer running,
    /// still attach to an unrelated app found by port scan (also TAURI_CONNECTOR_ANY_APP=1)
    #[arg(long, global = true)]
    pub any_app: bool,
    /// Only connect to an app of this project: its project name, Cargo
    /// package, app name, app id or root directory (also TAURI_CONNECTOR_PROJECT)
    #[arg(long, global = true)]
    pub project: Option<String>,
    /// Explicit path to .connector.json
    #[arg(long, global = true)]
    pub pid_file: Option<PathBuf>,
    /// Target Tauri window label [default: main]
    #[arg(long, alias = "window", global = true)]
    pub window_id: Option<String>,
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug, Clone)]
pub enum WindowsAction {
    /// List windows (default)
    List,
    /// Natively unminimize, show and focus the window (global --window-id),
    /// so a hidden page renders frames again; needs no webview round trip
    Focus,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ResourcesAction {
    /// Show what a resource_busy error refers to: running commands (`active ...`)
    /// and quarantined scopes with their requestIds and reasons (default)
    List,
    /// Lift a quarantine after checking the app state
    Release {
        /// requestId (or quarantine id) from `resources` or a resource_busy error
        request_id: Option<String>,
        /// Release every quarantine
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
pub enum Commands {
    #[command(flatten)]
    Page(PageCommand),
    #[command(flatten)]
    App(AppCommand),
    #[command(flatten)]
    Local(LocalCommand),
}

// Commands that read or drive the page of one window.
#[derive(Subcommand)]
pub enum PageCommand {
    /// Print the page as a text tree; -i gives refs (@eN) instead of plain text
    Snapshot(SnapshotArgs),
    /// Click an element
    Click {
        /// @ref or CSS selector
        target: String,
    },
    /// Double-click an element
    Dblclick { target: String },
    /// Hover over element
    Hover { target: String },
    /// Drag element to target
    Drag {
        /// Source: @ref or CSS selector
        source: String,
        /// Target: @ref, CSS selector, or "x,y" coordinates
        target: String,
        /// Number of intermediate move events (default 10)
        #[arg(short, long, default_value_t = 10)]
        steps: u32,
        /// Total drag duration in ms (default 300)
        #[arg(short, long, default_value_t = 300)]
        duration: u32,
        /// Drag strategy: auto, pointer, html5dnd (default auto)
        #[arg(long, default_value = "auto", value_parser = ["auto", "pointer", "html5dnd"])]
        strategy: String,
    },
    /// Focus an element
    Focus { target: String },
    /// Clear and fill input
    Fill { target: String, text: Vec<String> },
    /// Type text character by character
    Type { target: String, text: Vec<String> },
    /// Check checkbox
    Check { target: String },
    /// Uncheck checkbox
    Uncheck { target: String },
    /// Select option(s) in a <select>
    Select { target: String, values: Vec<String> },
    /// Scroll page or element
    Scroll {
        /// Direction
        #[arg(default_value = "down", value_parser = ["up", "down", "left", "right"])]
        direction: String,
        /// Scroll amount in pixels
        #[arg(default_value_t = 300)]
        amount: i32,
        /// Target element selector
        #[arg(long)]
        selector: Option<String>,
    },
    /// Scroll element into view
    Scrollintoview { target: String },
    /// Press a key (Enter, Tab, Escape, etc.)
    Press { key: String },
    /// Get property from element or page
    Get {
        /// Property
        #[arg(value_parser = ["title", "url", "text", "html", "value", "attr", "box", "styles", "count"])]
        prop: String,
        /// @ref or CSS selector (not needed for title/url)
        target: Option<String>,
        /// Attribute name for `attr` (required) or CSS property for `styles`
        /// (optional; `--my-variable` works too)
        #[arg(allow_hyphen_values = true)]
        extra: Option<String>,
    },
    /// Wait for element or text
    Wait(WaitArgs),
    /// Find elements semantically and optionally act on the match
    Locator(LocatorArgs),
    /// Execute JavaScript
    Eval {
        /// JS expression
        script: Vec<String>,
        /// Page-side deadline in milliseconds (default 30000, max 600000)
        #[arg(long)]
        timeout: Option<u64>,
        /// Unminimize, show and focus the window first
        #[arg(long)]
        bring_to_front: bool,
    },
    /// Take a screenshot and save to file
    Screenshot(ScreenshotArgs),
    /// Print the page's text and last snapshot as JSON
    Dom {
        /// Most characters to print per field (0 = everything)
        #[arg(long, default_value_t = commands::DOM_MAX_CHARS)]
        max_chars: usize,
        /// Include the page's HTML source
        #[arg(long)]
        html: bool,
    },
    /// Find elements by CSS selector, XPath, text or regular expression
    Find {
        /// Selector, text or pattern to search for
        selector: String,
        /// Search strategy
        #[arg(short, long, default_value = "css", value_parser = ["css", "xpath", "text", "regex"])]
        strategy: String,
        /// Most matches to return [default: 20]
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Get element metadata from Alt+Shift+Click picker
    Pointed,
}

// Every other command that needs a running app.
#[derive(Subcommand)]
pub enum AppCommand {
    /// Start, query or cancel active element selection (needs the app's
    /// workflow token, if it has one).
    Picker {
        #[command(subcommand)]
        command: inspection::PickerCommand,
    },
    /// Start active element selection and wait up to 10 seconds without resubmission.
    SelectElement(inspection::PickerStart),
    /// Perform one action and collect verification context
    Act(ActArgs),
    /// Run a JSON batch of MCP tool actions sequentially, in parallel, or DAG-ordered
    Batch(BatchArgs),
    /// Execute and inspect app-owned workflows (requires host workflow token)
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommand,
    },
    /// Execute a Tauri IPC command via invoke()
    Ipc {
        #[command(subcommand)]
        action: IpcCommands,
    },
    /// Emit a custom Tauri event
    Emit {
        /// Event name
        event: String,
        /// JSON payload
        #[arg(short, long)]
        payload: Option<String>,
    },
    /// Listen for and retrieve Tauri events
    Events {
        #[command(subcommand)]
        action: EventCommands,
    },
    /// Console logs
    Logs(LogArgs),
    /// Show captured frontend runtime failures and navigation/network events
    Runtime(RuntimeArgs),
    /// Clear log files
    Clear {
        /// What to clear
        #[arg(value_parser = ["logs", "ipc", "events", "runtime", "all"])]
        target: String,
    },
    /// Capture high-level debug context
    Debug {
        #[command(subcommand)]
        action: DebugCommands,
    },
    /// Manage screenshot and diff artifacts
    Artifacts {
        #[command(subcommand)]
        action: ArtifactCommands,
    },
    /// List windows, or `windows focus` to bring one to the front
    Windows {
        #[command(subcommand)]
        action: Option<WindowsAction>,
    },
    /// Resize a window
    Resize {
        /// Width in pixels
        width: u32,
        /// Height in pixels
        height: u32,
    },
    /// Show running commands and the quarantines left by unknown outcomes, or
    /// release a quarantine
    Resources {
        #[command(subcommand)]
        action: Option<ResourcesAction>,
    },
    /// App backend state
    State,
    /// Query authenticated app instance and workspace identity.
    Identity,
    /// Show internal webview bridge status
    Bridge,
    /// Diagnose transport, bridge and page responsiveness without repair or replay.
    RuntimeHealth {
        #[arg(long,default_value="runtime",value_parser=["transport","bridge","runtime"])]
        depth: String,
        #[arg(long,default_value_t=2000,value_parser=clap::value_parser!(u64).range(100..=10000))]
        timeout_ms: u64,
    },
}

// Commands that work without a running app.
#[derive(Subcommand)]
pub enum LocalCommand {
    /// Show discovered connector instances
    Status {
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Manage snapshot sessions
    Snapshots {
        #[command(subcommand)]
        action: SnapshotActions,
    },
    /// Diagnose current project setup and report what is missing
    Doctor {
        /// Emit machine-readable JSON instead of the text checklist
        #[arg(long)]
        json: bool,
        /// Skip live WebSocket/MCP reachability probes
        #[arg(long)]
        no_runtime: bool,
    },
    /// Read bundled tauri-connector skill docs from this binary
    Skills {
        #[command(subcommand)]
        action: SkillCommands,
    },
    /// Manage Claude Code auto-detect hook
    Hook {
        #[command(subcommand)]
        action: HookCommands,
    },
    /// Show detailed help with examples
    Examples,
    /// Check for updates and self-update
    Update {
        /// Just check, don't install
        #[arg(long)]
        check: bool,
    },
}

// Keep the largest argument builders in separate functions. A single derived
// Commands::augment_subcommands exceeded the Windows 1 MiB stack in debug builds.
#[derive(clap::Args)]
pub struct SnapshotArgs {
    /// Give refs (@eN) to the elements you can act on, but leave out plain text
    /// such as paragraphs and messages
    #[arg(short, long)]
    pub interactive: bool,
    /// Compact: rows with a ref or a name; markers for folded, split or
    /// truncated rows stay
    #[arg(short, long)]
    pub compact: bool,
    /// Max depth (0 = unlimited)
    #[arg(short, long, default_value_t = 0)]
    pub depth: usize,
    /// Max elements (0 = unlimited)
    #[arg(long, default_value_t = 0)]
    pub max_elements: usize,
    /// Scope to CSS selector
    #[arg(short, long)]
    pub selector: Option<String>,
    /// Snapshot mode [default: ai with -i, else accessibility]
    #[arg(long, value_parser = ["ai", "accessibility", "structure"])]
    pub mode: Option<String>,
    /// Disable React component name enrichment
    #[arg(long)]
    pub no_react: bool,
    /// Disable portal stitching
    #[arg(long)]
    pub no_portals: bool,
    /// Max tokens for inline result (0 = unlimited, default 4000)
    #[arg(long, default_value_t = 4000)]
    pub max_tokens: usize,
    /// Print every row inline, no subtree files (same as --max-tokens 0)
    #[arg(long)]
    pub no_split: bool,
    /// How long the page may spend building the snapshot, in milliseconds
    /// [default: 1000]
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=10_000))]
    pub time_budget_ms: Option<u64>,
}

#[derive(clap::Args)]
pub struct WaitArgs {
    /// CSS selector to wait for
    pub selector: Option<String>,
    /// Wait for this text to appear
    #[arg(long)]
    pub text: Option<String>,
    /// Wait for the current URL to match a glob pattern
    #[arg(long)]
    pub url: Option<String>,
    /// Wait for a document load state
    #[arg(long, value_parser = load_states())]
    pub load_state: Option<String>,
    /// Wait until this JavaScript expression/function returns truthy
    // `--function` is the pre-0.12 spelling, kept as a hidden alias.
    #[arg(long = "fn", alias = "function")]
    pub function: Option<String>,
    /// Element state for selector waits. enabled and editable need plugin
    /// 0.16.0 or newer
    #[arg(long, value_parser = OneOf::new(["attached", "detached", "visible", "hidden", "enabled", "editable"]))]
    pub state: Option<String>,
    /// Timeout in milliseconds
    #[arg(long, default_value_t = 5000)]
    pub timeout: u64,
    /// Unminimize, show and focus the window first
    #[arg(long)]
    pub bring_to_front: bool,
}

#[derive(clap::Args)]
pub struct LocatorArgs {
    #[arg(long)]
    pub role: Option<String>,
    #[arg(long)]
    pub text: Option<String>,
    #[arg(long)]
    pub label: Option<String>,
    #[arg(long)]
    pub placeholder: Option<String>,
    #[arg(long)]
    pub alt: Option<String>,
    #[arg(long)]
    pub title: Option<String>,
    #[arg(long, alias = "testid")]
    pub test_id: Option<String>,
    /// Accessible name: alone it matches exposed elements by name; with other
    /// filters it narrows them (substring, case-insensitive unless --exact)
    #[arg(long)]
    pub name: Option<String>,
    /// Match text/name exactly instead of substring matching
    #[arg(long)]
    pub exact: bool,
    #[arg(long)]
    pub first: bool,
    #[arg(long)]
    pub last: bool,
    #[arg(long)]
    pub nth: Option<usize>,
    /// Optional action: click, double-click, hover, focus, fill, type, select,
    /// check, uncheck, scroll-into-view, text
    #[arg(long)]
    pub action: Option<String>,
    /// Value for fill, type and select
    #[arg(long)]
    pub value: Option<String>,
}

#[derive(clap::Args)]
pub struct ScreenshotArgs {
    #[command(flatten)]
    pub inspection: inspection::ScreenshotOptions,
    /// Output file (.png, .jpg, .jpeg or .webp; the extension decides the
    /// format) or directory. Default: the app's artifact directory
    pub output: Option<String>,
    /// CSS selector or @ref for an element-scoped screenshot
    #[arg(short, long)]
    pub selector: Option<String>,
    /// Image format [default: the output file's extension, else png]
    #[arg(short, long, ignore_case = true, value_parser = ["png", "jpeg", "jpg", "webp"])]
    pub format: Option<String>,
    /// JPEG quality, 1-100 [default: 80]
    #[arg(short, long, value_parser = clap::value_parser!(u8).range(1..=100))]
    pub quality: Option<u8>,
    /// Max width in pixels (resize if larger)
    #[arg(short, long, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_width: Option<u32>,
    /// Allow overwriting an existing output path
    #[arg(long)]
    pub overwrite: bool,
    /// Directory for auto-generated screenshot names
    #[arg(long)]
    pub output_dir: Option<PathBuf>,
    /// Short slug included in auto-generated names
    #[arg(long)]
    pub name_hint: Option<String>,
    /// Overlay numbered labels for @eN refs from the latest ai snapshot and those shown since
    #[arg(long)]
    pub annotate: bool,
}

#[derive(clap::Args)]
pub struct LogArgs {
    /// Number of lines
    #[arg(short = 'n', long, default_value_t = 20)]
    pub lines: usize,
    /// Only entries that contain this text (any case)
    #[arg(short, long)]
    pub filter: Option<String>,
    /// Comma-separated log levels
    #[arg(short, long, value_parser = ListOf(OneOf::new(LOG_LEVELS)))]
    pub level: Vec<Vec<String>>,
    /// Regex pattern to match (overrides --filter)
    #[arg(short, long)]
    pub pattern: Option<String>,
    #[command(flatten)]
    pub run: RunArgs,
}

/// Which part of a log to read.
#[derive(clap::Args)]
pub struct RunArgs {
    /// Only entries since a debug mark
    #[arg(long)]
    pub since_mark: Option<String>,
    /// Read the log of the app's previous run
    #[arg(long, conflicts_with = "since_mark")]
    pub previous: bool,
}

#[derive(clap::Args)]
pub struct RuntimeArgs {
    /// Number of entries
    #[arg(short = 'n', long, default_value_t = 100)]
    pub lines: usize,
    /// Comma-separated runtime kinds
    #[arg(short, long, value_parser = ListOf(OneOf::new(RUNTIME_KINDS)))]
    pub kind: Vec<Vec<String>>,
    /// Comma-separated levels
    #[arg(short, long, value_parser = ListOf(OneOf::new(LOG_LEVELS)))]
    pub level: Vec<Vec<String>>,
    /// Regex pattern to match
    #[arg(short, long)]
    pub pattern: Option<String>,
    /// Only entries since this timestamp (epoch ms)
    #[arg(long)]
    pub since: Option<u64>,
    #[command(flatten)]
    pub run: RunArgs,
}

#[derive(clap::Args)]
pub struct ActArgs {
    /// Action: click, fill, type, press, drag, hover
    pub action: String,
    /// Selector or @ref; for press without --key, the key
    pub target: Option<String>,
    /// Text for fill/type
    pub text: Vec<String>,
    /// Key for press, sent to the target if one is given
    #[arg(long)]
    pub key: Option<String>,
    /// Drag target selector/@ref
    #[arg(long)]
    pub target_selector: Option<String>,
    /// Wait for selector after the action
    #[arg(long)]
    pub wait_selector: Option<String>,
    /// Wait for text after the action
    #[arg(long)]
    pub wait_text: Option<String>,
    /// Wait timeout in milliseconds
    #[arg(long, default_value_t = 5000)]
    pub timeout: u64,
    /// Include DOM snapshot in verification
    #[arg(long)]
    pub dom: bool,
    /// Include screenshot artifact in verification
    #[arg(long)]
    pub screenshot: bool,
    /// Include console log diff
    #[arg(long)]
    pub logs: bool,
    /// Include IPC diff
    #[arg(long)]
    pub ipc: bool,
    /// Include runtime capture diff
    #[arg(long)]
    pub runtime: bool,
}

#[derive(clap::Args)]
pub struct BatchArgs {
    /// Inline JSON spec, a path to a JSON file, or '-' for stdin
    pub spec: String,
    /// Write the run report as pretty JSON to this file
    #[arg(long)]
    pub save: Option<PathBuf>,
    /// Override execution mode: sequential or parallel
    #[arg(long)]
    pub mode: Option<String>,
    /// Keep starting independent actions after a failure
    #[arg(long)]
    pub continue_on_error: bool,
    /// Cap on concurrently running actions
    #[arg(long)]
    pub max_parallel: Option<usize>,
}

#[derive(Subcommand)]
pub enum WorkflowCommand {
    /// Submit a v1 spec; a lost response must be recovered with the same runKey
    Run {
        /// Inline JSON, JSON file path, or '-' for stdin
        spec: String,
        /// Response wait budget; the app continues executing after this expires
        #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(0..=30000))]
        wait_ms: u64,
    },
    /// Inspect an existing run and incremental evidence
    Get {
        run_id: String,
        #[arg(long)]
        cursor: Option<u64>,
        #[arg(long, value_parser = names())]
        include: Vec<Vec<String>>,
        /// Read one retained evidence reference as bounded JSON text chunks
        #[arg(long)]
        evidence_id: Option<String>,
        /// UTF-8 byte offset from a previous evidencePage.nextOffset
        #[arg(long, requires = "evidence_id")]
        offset: Option<u64>,
    },
    /// Stop future dispatch; cancellation does not roll back effects
    Cancel { run_id: String },
    /// Continue a safe checkpoint or reconcile observations without replaying writes
    Resume {
        run_id: String,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long)]
        checkpoint_id: String,
        #[arg(long, value_parser = ["continue", "reconcile"])]
        intent: String,
    },
    /// Query supported operations, conditions, and recovery guarantees
    Capabilities,
}

#[derive(Subcommand)]
pub enum SkillCommands {
    /// List bundled skill documents
    List,
    /// Print a bundled skill document to stdout
    Get {
        /// Name or path, e.g. tauri-connector, mcp-tools, references/mcp-tools.md
        name: String,
    },
    /// Materialize a bundled skill document to a cache path and print that path
    Path {
        /// Name or path, e.g. tauri-connector, mcp-tools, references/mcp-tools.md
        name: String,
    },
}

#[derive(Subcommand)]
pub enum SnapshotActions {
    /// List recent snapshots
    List,
    /// Read a subtree file from a snapshot
    Read {
        /// Snapshot UUID
        uuid: String,
        /// Subtree filename (e.g. subtree-0.txt). Defaults to layout.txt
        file: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ArtifactCommands {
    /// List recent artifacts
    List {
        /// Artifact kind filter, e.g. screenshot
        #[arg(long)]
        kind: Option<String>,
        /// Max entries to return
        #[arg(short, long, default_value_t = 100)]
        limit: usize,
    },
    /// Show an artifact's metadata and the file it is in
    Show {
        /// Artifact ID or path
        artifact: String,
        /// Write a capture that is only in the app's memory to a file
        // `--base64` printed the image up to 0.17.12.
        #[arg(long, alias = "base64")]
        save: bool,
    },
    /// Remove old artifacts from the manifest and disk
    Prune {
        /// Number of newest artifacts to keep
        #[arg(long, default_value_t = 50)]
        keep: usize,
        /// Artifact kind filter, e.g. screenshot
        #[arg(long)]
        kind: Option<String>,
        /// Only rewrite the manifest; do not delete files
        #[arg(long)]
        manifest_only: bool,
    },
    /// Compare two artifacts or file paths; exits 1 when they differ too much
    Compare {
        /// Before artifact ID or path
        before: String,
        /// After artifact ID or path
        after: String,
        /// Maximum allowed difference ratio
        #[arg(long, default_value_t = 0.0)]
        threshold: f64,
    },
}

#[derive(Subcommand)]
pub enum DebugCommands {
    /// Create a timestamp mark for later diff filters
    Mark {
        /// Optional label
        label: Option<String>,
    },
    /// Capture a high-level debug snapshot
    Snapshot {
        /// Include DOM snapshot
        #[arg(long)]
        dom: bool,
        /// Include screenshot artifact
        #[arg(long)]
        screenshot: bool,
        /// Include console logs
        #[arg(long)]
        logs: bool,
        /// Include IPC captures
        #[arg(long)]
        ipc: bool,
        /// Include Tauri event captures
        #[arg(long)]
        events: bool,
        /// Include runtime captures
        #[arg(long)]
        runtime: bool,
        /// Only captures since this timestamp (epoch ms)
        #[arg(long)]
        since: Option<u64>,
        /// Only captures since a debug mark
        #[arg(long)]
        since_mark: Option<String>,
        /// Max tokens for DOM snapshot
        #[arg(long)]
        max_tokens: Option<u64>,
        /// Name hint for screenshot artifact
        #[arg(long)]
        screenshot_name_hint: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum HookCommands {
    /// Install auto-detect hook for Claude Code
    Install,
    /// Remove auto-detect hook
    Remove,
}

#[derive(Subcommand)]
pub enum IpcCommands {
    /// Manage authorized IPC v2 capture sessions.
    Capture {
        #[command(subcommand)]
        command: inspection::CaptureCommand,
    },
    /// Query authorized v2 events and pending invocations.
    Query(inspection::Query),
    /// Execute a Tauri IPC command
    Exec {
        /// Command name (e.g. "greet")
        command: String,
        /// JSON args (e.g. '{"name":"world"}')
        #[arg(short, long)]
        args: Option<String>,
        /// How long the command may run, in milliseconds [default: 15000]
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=600_000))]
        timeout: Option<u64>,
    },
    /// Start IPC monitoring
    Monitor,
    /// Stop IPC monitoring
    Unmonitor,
    /// Get captured IPC traffic
    Captured {
        /// Only entries that contain this text (any case), in any field
        #[arg(short, long)]
        filter: Option<String>,
        /// Regex pattern to match
        #[arg(short, long)]
        pattern: Option<String>,
        /// Only entries since this timestamp (epoch ms)
        #[arg(long)]
        since: Option<u64>,
        /// Max entries to return
        #[arg(short, long, default_value_t = 100)]
        limit: usize,
        #[command(flatten)]
        run: RunArgs,
    },
}

#[derive(Subcommand)]
pub enum EventCommands {
    /// Start listening for events of the whole app, or of --window-id only
    Listen {
        /// Comma-separated event names
        #[arg(required = true, value_parser = names())]
        events: Vec<Vec<String>>,
    },
    /// Get captured events
    Captured {
        /// Regex pattern to match
        #[arg(short, long)]
        pattern: Option<String>,
        /// Only entries since this timestamp (epoch ms)
        #[arg(long)]
        since: Option<u64>,
        /// Max entries to return
        #[arg(short, long, default_value_t = 100)]
        limit: usize,
        #[command(flatten)]
        run: RunArgs,
    },
    /// Stop listening, everywhere or for --window-id only
    Stop,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_strategy_rejects_unknown_values() {
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "drag",
            "#a",
            "#b",
            "--strategy",
            "pointer"
        ])
        .is_ok());
        let err =
            Cli::try_parse_from(["tauri-connector", "drag", "#a", "#b", "--strategy", "html5"])
                .err()
                .unwrap()
                .to_string();
        assert!(err.contains("html5dnd"), "{err}");
    }

    #[test]
    fn windows_focus_and_bring_to_front_flags_parse() {
        let cli = Cli::try_parse_from(["tauri-connector", "windows"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::App(AppCommand::Windows { action: None })
        ));
        let cli = Cli::try_parse_from(["tauri-connector", "windows", "focus"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::App(AppCommand::Windows {
                action: Some(WindowsAction::Focus)
            })
        ));
        let cli =
            Cli::try_parse_from(["tauri-connector", "eval", "--bring-to-front", "1+1"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Page(PageCommand::Eval {
                bring_to_front: true,
                ..
            })
        ));
        let cli =
            Cli::try_parse_from(["tauri-connector", "wait", "#app", "--bring-to-front"]).unwrap();
        let Commands::Page(PageCommand::Wait(args)) = cli.command else {
            panic!("not a wait command")
        };
        assert!(args.bring_to_front);
    }

    #[test]
    fn wait_offers_every_state_of_the_mcp_tool() {
        use clap::CommandFactory;
        let cli = Cli::command();
        let mut options = cli.find_subcommand("wait").unwrap().get_arguments();
        let state = options.find(|option| option.get_id() == "state").unwrap();
        let states = state.get_possible_values();
        let states: Vec<&str> = states.iter().map(|value| value.get_name()).collect();
        let tools = connector_mcp_server::tools::tool_definitions(false);
        let mut tools = tools["tools"].as_array().unwrap().iter();
        let tool = tools
            .find(|tool| tool["name"] == "webview_wait_for")
            .unwrap();
        let known = &tool["inputSchema"]["properties"]["state"]["enum"];
        assert_eq!(&serde_json::json!(states), known);
    }

    #[test]
    fn wait_accepts_the_old_function_spelling() {
        for flag in ["--fn", "--function"] {
            let cli = Cli::try_parse_from(["tauri-connector", "wait", flag, "window.ready"])
                .unwrap_or_else(|e| panic!("{flag}: {e}"));
            let Commands::Page(PageCommand::Wait(args)) = cli.command else {
                panic!("not a wait command")
            };
            assert_eq!(args.function.as_deref(), Some("window.ready"));
        }
        use clap::CommandFactory;
        let help = Cli::command()
            .find_subcommand("wait")
            .unwrap()
            .clone()
            .render_long_help()
            .to_string();
        assert!(!help.contains("--function"), "the alias stays hidden");
    }

    #[test]
    fn workflow_commands_parse_without_starting_a_client_executor() {
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "workflow",
            "get",
            "run-1",
            "--offset",
            "20"
        ])
        .is_err());
        assert!(matches!(
            Cli::try_parse_from([
                "tauri-connector",
                "workflow",
                "get",
                "run-1",
                "--evidence-id",
                "ev-1",
                "--offset",
                "20"
            ])
            .unwrap()
            .command,
            Commands::App(AppCommand::Workflow {
                command: WorkflowCommand::Get {
                    evidence_id: Some(_),
                    offset: Some(20),
                    ..
                }
            })
        ));
        assert!(matches!(
            Cli::try_parse_from([
                "tauri-connector",
                "workflow",
                "run",
                "spec.json",
                "--wait-ms",
                "0"
            ])
            .unwrap()
            .command,
            Commands::App(AppCommand::Workflow {
                command: WorkflowCommand::Run { wait_ms: 0, .. }
            })
        ));
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "workflow",
            "run",
            "spec.json",
            "--wait-ms",
            "30001"
        ])
        .is_err());
        assert!(Cli::try_parse_from(["tauri-connector", "workflow", "resume", "run-1"]).is_err());
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "workflow",
            "resume",
            "run-1",
            "--expected-revision",
            "7",
            "--checkpoint-id",
            "cp-1",
            "--intent",
            "reconcile"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "workflow",
            "get",
            "run-1",
            "--cursor",
            "2",
            "--include",
            "evidence"
        ])
        .is_ok());
    }

    #[test]
    fn picker_lifecycle_and_convenience_help_match_contract() {
        let start = Cli::try_parse_from([
            "tauri-connector",
            "picker",
            "start",
            "--window",
            "settings",
            "--request-key",
            "fixture",
            "--timeout-ms",
            "60000",
        ])
        .unwrap();
        assert_eq!(start.window_id.as_deref(), Some("settings"));
        assert!(matches!(
            start.command,
            Commands::App(AppCommand::Picker {
                command: inspection::PickerCommand::Start(_)
            })
        ));
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "picker",
            "get",
            "app:picker:id",
            "--wait-ms",
            "10000"
        ])
        .is_ok());
        assert!(
            Cli::try_parse_from(["tauri-connector", "picker", "cancel", "app:picker:id"]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "select-element",
            "--timeout-ms",
            "60000"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "select-element",
            "--no-screenshot",
            "--screenshot-source",
            "auto"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "picker",
            "start",
            "--timeout-ms",
            "4999"
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "tauri-connector",
            "picker",
            "get",
            "p",
            "--wait-ms",
            "10001"
        ])
        .is_err());
    }
    #[test]
    fn capture_and_health_help_match_contract() {
        for args in [
            vec!["identity"],
            vec![
                "runtime-health",
                "--depth",
                "transport",
                "--timeout-ms",
                "100",
            ],
            vec!["ipc", "capture", "start", "--result-policy", "preview"],
            vec!["ipc", "capture", "status", "app:capture:id"],
            vec!["ipc", "capture", "stop", "app:capture:id"],
            vec![
                "ipc",
                "query",
                "app:capture:id",
                "--phase",
                "failed",
                "--limit",
                "500",
            ],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("tauri-connector").chain(args)).is_ok());
        }
    }

    #[test]
    fn command_tree_parses_with_windows_stack_budget() {
        const CHILD_ENV: &str = "CONNECTOR_CLI_STACK_TEST_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            std::thread::Builder::new()
                .name("windows-cli-stack-budget".into())
                .stack_size(1024 * 1024)
                .spawn(|| {
                    for args in [
                        vec![
                            "ipc",
                            "query",
                            "app:capture:session",
                            "--cursor",
                            "namespace.app:capture:session.1",
                        ],
                        vec!["picker", "start", "--no-screenshot"],
                        vec!["snapshot", "--max-tokens", "1000"],
                        vec!["workflow", "capabilities"],
                    ] {
                        let parsed =
                            Cli::try_parse_from(std::iter::once("tauri-connector").chain(args))
                                .unwrap();
                        assert_eq!(parsed.window_id, None);
                    }
                })
                .unwrap()
                .join()
                .unwrap();
            return;
        }
        // Stack overflow aborts rather than unwinds. Isolate the constrained
        // thread so a regression is a reported test failure, not a lost suite.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "args::tests::command_tree_parses_with_windows_stack_budget",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "CLI parsing must fit the ordinary Windows 1 MiB stack: {}",
            String::from_utf8_lossy(&child.stderr)
        );
    }
}
