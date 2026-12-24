//! Where a crate's Rust code registers the connector, and under which `cfg`
//! conditions. A light scan that follows `mod` declarations; it does not
//! expand macros.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use super::cfg::Cfg;
use super::manifest::Crate;

/// More files than any app crate has; keeps a stray tree from stalling doctor.
const MAX_FILES: usize = 2000;

/// More calls than there are between most apps and the connector. In a large
/// workspace, the ways that lead to it can be too many to follow.
const MAX_CALLERS: usize = 1000;

/// Code of a crate.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Place {
    /// The folder of the crate.
    pub(super) krate: PathBuf,
    pub(super) file: PathBuf,
    /// All of them have to hold for the code to run.
    pub(super) gates: Vec<Cfg>,
    /// The function that it is in.
    function: Option<String>,
    /// The code that uses this crate. `None` for the app, which needs none to
    /// run.
    pub(super) callers: Option<Vec<Mention>>,
}

impl Place {
    /// This code with only the conditions that the compiler checks.
    pub(super) fn as_compiled(&self) -> Self {
        let mut place = self.clone();
        place
            .gates
            .retain(|gate| !matches!(gate, Cfg::AtRunTime(_)));
        place.callers = None;
        place
    }

    /// All code that this runs through.
    pub(super) fn all_callers(&self) -> Vec<&Mention> {
        let callers = self.callers.iter().flatten();
        callers
            .flat_map(|caller| [vec![caller], caller.place.all_callers()].concat())
            .collect()
    }
}

/// Code that names a crate of the same checkout.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Mention {
    /// The folder of that crate.
    pub(super) of: PathBuf,
    /// What stands there: `devtools::attach`.
    pub(super) code: String,
    kind: Naming,
    /// The names in it, without that of the crate.
    names: Vec<String>,
    pub(super) place: Place,
}

/// The surest way to name a function comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Naming {
    /// `devtools::attach`, or `attach` after `use devtools::attach`.
    Path,
    /// `attach(...)` or `.attach(...)` in a file that names the crate.
    Name,
    /// `use devtools::...` with a name that the file does not use, or `*`.
    Import,
    /// `use devtools::...` with names that are mentions of their own.
    UsedImport,
}

impl Mention {
    /// The code that needs the import can have more conditions.
    pub(super) fn is_import(&self) -> bool {
        self.kind == Naming::Import
    }
}

/// A crate that the code of another can name.
struct Helper {
    /// Its name there.
    ident: String,
    dir: PathBuf,
    /// Those of its functions that matter here.
    functions: BTreeSet<String>,
}

/// What doctor needs to know about the source files.
#[derive(Debug, Default)]
pub(super) struct Sources {
    /// Code that registers the connector plugin.
    pub(super) calls: Vec<Place>,
    /// `use` declarations of the plugin. The code that uses the new name can
    /// have more conditions.
    pub(super) imports: Vec<Place>,
    /// Code that uses the crates between the app and the plugin.
    pub(super) mentions: Vec<Mention>,
    /// Code calls `add_capability`, or `generate_context!` with capabilities.
    pub(super) adds_capability: bool,
    pub(super) literals: Vec<Literal>,
}

/// A string literal.
#[derive(Debug)]
pub(super) struct Literal {
    pub(super) text: String,
    pub(super) place: Place,
    /// In the brackets of a call that adds a capability.
    pub(super) is_added: bool,
}

impl Sources {
    /// Scan the app and the crates that it reaches the connector through.
    pub(super) fn of(app: &Crate) -> Self {
        let mut sources = Self::default();
        sources.read_crate(app, &mut BTreeSet::new());
        let added = sources.literals.iter_mut().filter(|found| found.is_added);
        let code = sources.calls.iter_mut().chain(&mut sources.imports);
        let mut left = MAX_CALLERS;
        for place in code.chain(added.map(|literal| &mut literal.place)) {
            if place.krate != app.dir {
                place.callers = Some(callers(&sources.mentions, place, &app.dir, 8, &mut left));
            }
        }
        sources
    }

    /// Scan a crate after those that it uses, whose functions it can name.
    fn read_crate(&mut self, krate: &Crate, seen: &mut BTreeSet<PathBuf>) {
        if !seen.insert(krate.dir.clone()) {
            return;
        }
        let mut helpers = Vec::new();
        for (ident, helper) in krate.uses() {
            self.read_crate(helper, seen);
            helpers.push(Helper {
                ident,
                dir: helper.dir.clone(),
                functions: self.functions(&helper.dir),
            });
        }
        let before = (self.calls.len(), self.imports.len(), self.literals.len());
        self.read(&krate.dir, &krate.roots, &krate.ident(), &helpers);
        // The app's code comes first.
        self.calls.rotate_left(before.0);
        self.imports.rotate_left(before.1);
        self.literals.rotate_left(before.2);
    }

    /// The functions of a crate that lead to the connector or to a capability.
    fn functions(&self, krate: &Path) -> BTreeSet<String> {
        let added = self.literals.iter().filter(|found| found.is_added);
        let places = self.calls.iter().chain(&self.imports);
        let places = places.chain(added.map(|literal| &literal.place));
        places
            .chain(self.mentions.iter().map(|mention| &mention.place))
            .filter(|place| place.krate == krate)
            .filter_map(|place| place.function.clone())
            .collect()
    }

    /// Scan the modules of the crate in `krate` that are reachable from its
    /// `roots` (`lib.rs`, `main.rs`, ...), then the other files beside them.
    /// `ident` is the connector crate's name in its code.
    fn read(&mut self, krate: &Path, roots: &[PathBuf], ident: &str, helpers: &[Helper]) {
        let before = (self.calls.len(), self.imports.len(), self.mentions.len());
        let mut seen = BTreeSet::new();
        let mut queue: VecDeque<_> = roots
            .iter()
            .map(|root| (root.clone(), Vec::new(), true))
            .collect();
        while let Some((path, gates, is_root)) = queue.pop_front() {
            if seen.len() >= MAX_FILES || !seen.insert(path.clone()) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let scan = scan(&text, ident, helpers);
            let dir = path.parent().unwrap_or(Path::new(""));
            let own_dir = if is_root || path.ends_with("mod.rs") {
                dir.to_path_buf()
            } else {
                path.with_extension("")
            };
            for module in &scan.modules {
                let file = match &module.path {
                    Some(path) => dir.join(path),
                    None => {
                        let file = own_dir.join(format!("{}.rs", module.name));
                        let folder = own_dir.join(&module.name).join("mod.rs");
                        if file.is_file() {
                            file
                        } else {
                            folder
                        }
                    }
                };
                queue.push_back((file, [gates.clone(), module.gates.clone()].concat(), false));
            }
            self.add(krate, &path, scan, &gates);
        }
        if (before.0, before.1) == (self.calls.len(), self.imports.len()) {
            let uses_helper = before.2 < self.mentions.len();
            // Not reached through a plain `mod`: declared by a macro, say.
            for path in roots.iter().filter_map(|root| root.parent()) {
                for path in rust_files(path) {
                    if seen.insert(path.clone()) {
                        if let Ok(text) = fs::read_to_string(&path) {
                            let mut scan = scan(&text, ident, helpers);
                            if uses_helper {
                                // The file can as well be unused.
                                scan.mentions.clear();
                            }
                            self.add(krate, &path, scan, &[]);
                        }
                    }
                }
            }
        }
    }

    /// Where the plugin is registered, as far as doctor can see. Calls say
    /// more than imports.
    pub(super) fn registrations(&self) -> &[Place] {
        if self.calls.is_empty() {
            &self.imports
        } else {
            &self.calls
        }
    }

    /// `gates` are those of the file at `path`.
    fn add(&mut self, krate: &Path, path: &Path, mut scan: Scan, gates: &[Cfg]) {
        let literals = scan.literals.iter_mut().map(|found| &mut found.place);
        let mentions = scan.mentions.iter_mut().map(|found| &mut found.place);
        let places = scan.calls.iter_mut().chain(&mut scan.imports);
        for place in places.chain(literals).chain(mentions) {
            place.krate = krate.into();
            place.file = path.into();
            place.gates = merged(gates, &place.gates);
        }
        self.adds_capability |= scan.adds_capability;
        self.calls.append(&mut scan.calls);
        self.imports.append(&mut scan.imports);
        self.mentions.append(&mut scan.mentions);
        self.literals.append(&mut scan.literals);
    }
}

fn merged(outer: &[Cfg], inner: &[Cfg]) -> Vec<Cfg> {
    let own = inner.iter().filter(|gate| !outer.contains(gate));
    outer.iter().chain(own).cloned().collect()
}

/// The code that runs `place`, which is not in the `app`: what names its
/// function, else all that uses its crate, because the function can be an
/// inner one. Empty, so that doctor cannot tell, if there are more than `left`
/// or if `depth` ends a dependency cycle, which Cargo rejects.
fn callers(
    mentions: &[Mention],
    place: &Place,
    app: &Path,
    depth: usize,
    left: &mut usize,
) -> Vec<Mention> {
    let Some(depth) = depth.checked_sub(1) else {
        return Vec::new();
    };
    let rank = |mention: &Mention| match &place.function {
        Some(name) if mention.names.contains(name) => mention.kind,
        _ => Naming::Import,
    };
    let counts =
        |mention: &&Mention| mention.of == place.krate && mention.kind != Naming::UsedImport;
    let uses = mentions.iter().filter(counts);
    let best = uses.clone().map(rank).min();
    let mut callers: Vec<Mention> = Vec::new();
    for mention in uses.filter(|mention| Some(rank(mention)) == best) {
        let mut caller = mention.clone();
        if best == Some(Naming::Import) || caller.place.krate == app {
            caller.place.function = None;
        }
        // Only the conditions matter, and there can be many calls.
        let is_same = |known: &Mention| {
            let (a, b) = (&known.place, &caller.place);
            known.is_import() == caller.is_import()
                && (&a.krate, &a.gates, &a.function) == (&b.krate, &b.gates, &b.function)
        };
        if callers.iter().any(is_same) {
            continue;
        }
        match left.checked_sub(1) {
            Some(fewer) => *left = fewer,
            None => return Vec::new(),
        }
        if caller.place.krate != app {
            let further = self::callers(mentions, &caller.place, app, depth, left);
            caller.place.callers = Some(further);
        }
        callers.push(caller);
    }
    callers
}

/// The `.rs` files below `dir`.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
        if files.len() > MAX_FILES {
            break;
        }
    }
    files.sort();
    files
}

/// What one file says. Its places do not name the crate and the file.
#[derive(Debug, Default)]
struct Scan {
    modules: Vec<Module>,
    calls: Vec<Place>,
    imports: Vec<Place>,
    mentions: Vec<Mention>,
    adds_capability: bool,
    literals: Vec<Literal>,
}

/// `mod name;`, which names another file.
#[derive(Debug)]
struct Module {
    name: String,
    /// `#[path = "..."]`.
    path: Option<String>,
    gates: Vec<Cfg>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Word,
    /// A string literal; `text` is what is between the quotes.
    Literal,
    Mark,
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    kind: Kind,
    text: &'a str,
    /// Where `text` starts in the file.
    at: usize,
}

/// The string literals in Rust code.
pub(super) fn literals(code: &str) -> Vec<String> {
    tokens(code)
        .iter()
        .filter(|token| token.kind == Kind::Literal)
        .map(|token| token.text.to_string())
        .collect()
}

/// Split Rust code into words, string literals and single marks, without
/// comments, character literals and lifetimes.
fn tokens(code: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut at = 0;
    let push = |tokens: &mut Vec<_>, kind, start: usize, end: usize| {
        tokens.push(Token {
            kind,
            text: &code[start..end],
            at: start,
        });
    };
    while let Some(c) = code[at..].chars().next() {
        let rest = &code[at..];
        if rest.starts_with("//") {
            at += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            at += block_comment(rest);
        } else if let Some((open, hashes)) = raw_string(rest) {
            let start = at + open;
            let close = format!("\"{}", "#".repeat(hashes));
            let length = code[start..].find(&close).unwrap_or(code.len() - start);
            push(&mut tokens, Kind::Literal, start, start + length);
            at = (start + length + close.len()).min(code.len());
        } else if c == '"' || rest.starts_with("b\"") || rest.starts_with("c\"") {
            let start = at + rest.find('"').unwrap_or(0) + 1;
            let length = quoted(&code[start..], '"');
            push(&mut tokens, Kind::Literal, start, start + length);
            at = (start + length + 1).min(code.len());
        } else if c == '\'' || rest.starts_with("b'") {
            let start = at + rest.find('\'').unwrap_or(0) + 1;
            let mut chars = code[start..].chars();
            let first = chars.next();
            at = if first == Some('\\') || chars.next() == Some('\'') {
                (start + quoted(&code[start..], '\'') + 1).min(code.len())
            } else {
                start + word_length(&code[start..])
            };
        } else if is_word(c) {
            let end = at + word_length(rest);
            push(&mut tokens, Kind::Word, at, end);
            at = end;
        } else {
            if !c.is_whitespace() {
                push(&mut tokens, Kind::Mark, at, at + c.len_utf8());
            }
            at += c.len_utf8();
        }
    }
    tokens
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_length(text: &str) -> usize {
    text.find(|c| !is_word(c)).unwrap_or(text.len())
}

/// Length of the block comment `text` starts with; they nest.
fn block_comment(text: &str) -> usize {
    let mut depth = 0;
    let mut at = 0;
    while at < text.len() {
        let rest = &text[at..];
        if rest.starts_with("/*") {
            depth += 1;
            at += 2;
        } else if rest.starts_with("*/") {
            depth -= 1;
            at += 2;
            if depth == 0 {
                return at;
            }
        } else {
            at += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    text.len()
}

/// The start of `r"`, `br#"`, `cr##"`, ... with its number of `#`.
fn raw_string(text: &str) -> Option<(usize, usize)> {
    let prefix = ["r", "br", "cr"]
        .into_iter()
        .find(|prefix| text.starts_with(prefix))?;
    let rest = &text[prefix.len()..];
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    rest[hashes..]
        .starts_with('"')
        .then_some((prefix.len() + hashes + 1, hashes))
}

/// Length of a literal's content up to its closing `quote`.
fn quoted(text: &str, quote: char) -> usize {
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return index;
        }
    }
    text.len()
}

/// A condition in force, and where it ends.
struct Gate<'a> {
    cfg: Cfg,
    /// Bracket depth of the code it applies to.
    depth: usize,
    /// `#![cfg(...)]`: applies to the whole enclosing block or file.
    inner: bool,
    /// First token of the item, statement or list element behind it.
    first: Option<&'a str>,
}

impl Gate<'_> {
    fn ends_at(&self, mark: &str) -> bool {
        // What a comma can be part of without ending the element: generics.
        const ITEMS: &[&str] = &[
            "async", "const", "enum", "extern", "fn", "impl", "let", "mod", "pub", "static",
            "struct", "trait", "type", "unsafe", "use",
        ];
        !self.inner
            && match (mark, self.first) {
                (";", _) => true,
                // `let x = if ... { } else { };` goes on after a block.
                ("}", first) => first != Some("let"),
                (",", Some(first)) => !ITEMS.contains(&first),
                _ => false,
            }
    }
}

fn scan(code: &str, ident: &str, helpers: &[Helper]) -> Scan {
    let tokens = tokens(code);
    let text = |index: usize| tokens.get(index).map_or("", |token| token.text);
    let mark = |index: usize, mark: &str| {
        tokens
            .get(index)
            .is_some_and(|token| token.kind == Kind::Mark && token.text == mark)
    };
    let mut scan = Scan::default();
    let mut gates: Vec<Gate> = Vec::new();
    // Names with the bracket depth of their `fn`.
    let mut functions: Vec<(&str, usize)> = Vec::new();
    let mut next_function = None;
    let mut names = Names::of(helpers, &tokens);
    let mut depth = 0usize;
    let mut path = None;
    let mut in_use = false;
    // Where the brackets of a call that adds a capability end.
    let mut call_end = 0;
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        if mark(index, "#") {
            let inner = mark(index + 1, "!");
            let open = index + 1 + usize::from(inner);
            if mark(open, "[") {
                let close = closing(&tokens, open);
                if text(open + 1) == "cfg" && mark(open + 2, "(") {
                    gates.extend(condition(code, &tokens, open + 2).map(|cfg| Gate {
                        cfg,
                        depth,
                        inner,
                        first: None,
                    }));
                } else if text(open + 1) == "path" && mark(open + 2, "=") {
                    path = Some(text(open + 3).to_string());
                }
                index = close + 1;
                continue;
            }
        }
        for gate in gates.iter_mut().filter(|gate| gate.first.is_none()) {
            gate.first = Some(token.text);
        }
        let current = || Place {
            gates: gates.iter().map(|gate| gate.cfg.clone()).collect(),
            function: functions.last().map(|(name, _)| name.to_string()),
            ..Place::default()
        };
        if token.kind == Kind::Word {
            names.read(index, in_use, current);
        }
        match (token.kind, token.text) {
            (Kind::Literal, text) => scan.literals.push(Literal {
                text: text.to_string(),
                place: current(),
                is_added: index < call_end,
            }),
            (Kind::Mark, open @ ("(" | "[" | "{")) => {
                if open == "{" {
                    functions.extend(next_function.take_if(|(_, at)| *at == depth));
                }
                depth += 1;
            }
            (Kind::Mark, closing @ (")" | "]" | "}")) => {
                depth = depth.saturating_sub(1);
                functions.retain(|(_, at)| *at < depth);
                gates.retain(|gate| {
                    gate.depth <= depth && !(gate.depth == depth && gate.ends_at(closing))
                });
            }
            (Kind::Mark, separator @ (";" | ",")) => {
                gates.retain(|gate| gate.depth != depth || !gate.ends_at(separator));
                if separator == ";" {
                    in_use = false;
                    path = None;
                    // Without a body.
                    next_function.take_if(|(_, at)| *at == depth);
                }
            }
            (Kind::Word, "use") => in_use = true,
            (Kind::Word, "fn") => next_function = Some((text(index + 1), depth)),
            (Kind::Word, "mod") if mark(index + 2, ";") => scan.modules.push(Module {
                name: text(index + 1).to_string(),
                path: path.take(),
                gates: current().gates,
            }),
            // `if cfg!(...) {` or `if tauri::is_dev() {`: the block is
            // compiled but does not run.
            (Kind::Word, name @ ("cfg" | "is_dev")) => {
                let is_macro = name == "cfg";
                let open = index + 1 + usize::from(is_macro);
                if mark(open, "(") && (!is_macro || mark(index + 1, "!")) {
                    let cfg = match is_macro {
                        true => condition(code, &tokens, open),
                        // What `tauri dev` sets for the build script, too.
                        false => Some(Cfg::Is("dev".into(), None)),
                    };
                    let is_path = |at: usize| mark(at, ":") || text(at) == "tauri";
                    let start = (0..index).rev().find(|at| !is_path(*at));
                    let negated = start.is_some_and(|at| mark(at, "!"));
                    let before = start.and_then(|at| at.checked_sub(usize::from(negated)));
                    if before.is_some_and(|before| text(before) == "if" || mark(before, "&")) {
                        gates.extend(cfg.map(|cfg| Gate {
                            cfg: Cfg::AtRunTime(Box::new(if negated {
                                Cfg::Not(Box::new(cfg))
                            } else {
                                cfg
                            })),
                            depth,
                            inner: false,
                            first: Some("if"),
                        }));
                    }
                    index = closing(&tokens, open) + 1;
                    continue;
                }
            }
            (Kind::Word, "add_capability") => {
                scan.adds_capability = true;
                if mark(index + 1, "(") {
                    call_end = closing(&tokens, index + 1);
                }
            }
            (Kind::Word, "capabilities") if mark(index + 1, "=") && mark(index + 2, "[") => {
                scan.adds_capability = true;
                call_end = closing(&tokens, index + 2);
            }
            (Kind::Word, word) if word == ident => {
                let renamed = text(index + 1) == "as";
                let member = mark(index + 1, ":") && mark(index + 2, ":");
                let registers = matches!(text(index + 3), "init" | "ConnectorBuilder" | "{" | "*");
                if renamed || (member && registers) {
                    let found = match in_use {
                        true => &mut scan.imports,
                        false => &mut scan.calls,
                    };
                    found.push(current());
                }
            }
            // Imported by name.
            (Kind::Word, "ConnectorBuilder")
                if !in_use && mark(index + 1, ":") && !(index > 0 && mark(index - 1, ":")) =>
            {
                scan.calls.push(current());
            }
            _ => {}
        }
        index += 1;
    }
    scan.mentions = names.mentions();
    scan
}

/// Finds what a file uses of other crates.
struct Names<'a> {
    tokens: &'a [Token<'a>],
    known: Vec<Name<'a>>,
    mentions: Vec<Mention>,
}

/// What stands for a crate, or for something in it after a `use`.
struct Name<'a> {
    text: &'a str,
    of: &'a Helper,
    /// Its path in the crate.
    path: Vec<&'a str>,
    /// Which of the mentions is that `use`.
    import: Option<usize>,
    is_used: bool,
}

impl<'a> Names<'a> {
    fn of(helpers: &'a [Helper], tokens: &'a [Token<'a>]) -> Self {
        // A module with the same name hides the crate.
        let is_module = |helper: &Helper| {
            let mut pairs = tokens.windows(2);
            pairs.any(|pair| pair[0].text == "mod" && pair[1].text == helper.ident)
        };
        let crates = helpers.iter().filter(|other| !is_module(other));
        let known = crates.map(|of| Name {
            text: &of.ident,
            of,
            path: Vec::new(),
            import: None,
            is_used: false,
        });
        Self {
            tokens,
            known: known.collect(),
            mentions: Vec::new(),
        }
    }

    /// Note what the word at `index` names. `place` is the code there.
    fn read(&mut self, index: usize, in_use: bool, place: impl Fn() -> Place) {
        let tokens = self.tokens;
        let text = |index: usize| tokens.get(index).map_or("", |token| token.text);
        let before = |back: usize| index.checked_sub(back).map_or("", text);
        let is_path = |index: usize| text(index) == ":" && text(index + 1) == ":";
        let in_path = before(1) == ":" && before(2) == ":";
        if in_use {
            if before(1) == "use" || in_path && before(3) == "use" {
                self.import(index, place());
            }
            return;
        }
        let word = text(index);
        if in_path && before(3).starts_with(is_word) || before(1) == "fn" || word == "_" {
            return;
        }
        // `::<Wry>` is no name.
        let is_name = |at: &usize| is_path(*at) && text(at + 2).starts_with(is_word);
        let further = (index + 1..).step_by(3).take_while(is_name);
        let further: Vec<&str> = further.map(|at| text(at + 2)).collect();
        let is_here = |name: &&mut Name| {
            // A variable can be called like the crate.
            let is_name = name.import.is_some() || is_path(index + 1);
            name.text == word && is_name && before(1) != "."
        };
        let mut found = Vec::new();
        for name in self.known.iter_mut().filter(is_here) {
            name.is_used = true;
            let names = [&*name.path, &further].concat();
            found.push((name.of, Naming::Path, names, name.import));
        }
        if found.is_empty() && !in_path && text(index + 1) == "(" {
            // `attach(...)` after `use devtools::*`, or `.attach(...)`.
            for name in self.known.iter().filter(|name| name.import.is_none()) {
                if !name.of.functions.contains(word) {
                    continue;
                }
                let here = self.mentions.iter().enumerate();
                let here = here.filter(|(_, mention)| mention.of == name.of.dir);
                let imports = here.clone().filter(|(_, mention)| mention.is_import());
                let mut imports: Vec<_> = imports.map(|(at, _)| Some(at)).collect();
                if imports.is_empty() && here.count() > 0 {
                    imports.push(None);
                }
                let calls = imports.into_iter();
                found.extend(calls.map(|import| (name.of, Naming::Name, vec![word], import)));
            }
        }
        for (helper, kind, names, import) in found {
            let mut place = place();
            let mut code = [&[word], &*further].concat().join("::");
            if let Some(import) = import.map(|import| &self.mentions[import]) {
                let gates = &import.place.gates;
                if !gates.is_empty() {
                    code = format!("{code}` and the `{}", import.code);
                }
                place.gates = merged(gates, &place.gates);
            }
            self.mentions.push(Mention {
                of: helper.dir.clone(),
                code,
                kind,
                names: names.iter().map(|name| name.to_string()).collect(),
                place,
            });
        }
    }

    /// Note what a `use` brings in, if the word at `index` is a crate.
    fn import(&mut self, index: usize, place: Place) {
        let mut words = self.tokens[index..].iter().map(|token| token.text);
        let ident = self.tokens[index].text;
        let mut crates = self.known.iter().filter(|name| name.import.is_none());
        let Some(of) = crates.find(|name| name.text == ident).map(|name| name.of) else {
            return;
        };
        let mut path: Vec<&str> = Vec::new();
        // The length of `path` at each open brace.
        let mut outer = Vec::new();
        let mut name = None;
        while let Some(text) = words.next() {
            match text {
                ":" => {}
                "as" => name = words.next(),
                "self" => name = path.last().copied(),
                "{" => {
                    outer.push(path.len());
                    name = None;
                }
                "," | "}" | ";" => {
                    if let Some(text) = name.take() {
                        self.known.push(Name {
                            text,
                            of,
                            path: path.get(1..).unwrap_or_default().to_vec(),
                            import: Some(self.mentions.len()),
                            is_used: false,
                        });
                    }
                    if text == ";" {
                        break;
                    }
                    if text == "}" {
                        outer.pop();
                    }
                    path.truncate(outer.last().copied().unwrap_or_default());
                }
                text => {
                    path.push(text);
                    name = Some(text);
                }
            }
        }
        self.mentions.push(Mention {
            of: of.dir.clone(),
            code: format!("use {ident}"),
            kind: Naming::Import,
            names: Vec::new(),
            place,
        });
    }

    fn mentions(mut self) -> Vec<Mention> {
        for (index, mention) in self.mentions.iter_mut().enumerate() {
            let mut names = self.known.iter().filter(|name| name.import == Some(index));
            if mention.is_import() && names.all(|name| name.is_used) {
                mention.kind = Naming::UsedImport;
            }
        }
        self.mentions
    }
}

/// The condition in the brackets at `open`. A file that is being typed can end
/// before they do.
fn condition(code: &str, tokens: &[Token], open: usize) -> Option<Cfg> {
    let end = closing(tokens, open);
    Cfg::parse(code.get(tokens[open].at + 1..tokens[end].at)?)
}

/// Index of the bracket that closes the one at `open`, else of the last token.
fn closing(tokens: &[Token], open: usize) -> usize {
    let mut depth = 0;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.kind == Kind::Mark {
            match token.text {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    depth -= 1;
                    if depth == 0 {
                        return index;
                    }
                }
                _ => {}
            }
        }
    }
    tokens.len() - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENT: &str = "tauri_plugin_connector";

    /// A helper crate with these functions.
    fn devtools(functions: &[&str]) -> Helper {
        Helper {
            ident: "devtools".into(),
            dir: "devtools".into(),
            functions: functions.iter().map(|name| name.to_string()).collect(),
        }
    }

    /// The conditions on each call that registers the connector.
    fn gates(code: &str) -> Vec<String> {
        let calls = scan(code, IDENT, &[]).calls;
        calls.iter().map(|call| join(&call.gates)).collect()
    }

    fn join(gates: &[Cfg]) -> String {
        let gates: Vec<String> = gates.iter().map(Cfg::to_string).collect();
        gates.join(" + ")
    }

    #[test]
    fn conditions_cover_the_item_or_statement_behind_them() {
        let code = r##"
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
/* tauri_plugin_connector::init() /* nested */ */
const NOTE: &str = "tauri_plugin_connector::init()"; // tauri_plugin_connector::init()
const RAW: &str = r#"a "quoted" tauri_plugin_connector::init()"#;
fn lifetimes<'a>(c: &'a str) -> char { if c == "x" { '"' } else { '\'' } }

pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(feature = "statement")]
    let builder = builder.plugin(tauri_plugin_connector::init());
    #[cfg(debug_assertions)]
    { builder = builder.plugin(tauri_plugin_connector::init()); }
    builder.plugin(tauri_plugin_connector::init());
    #[cfg(feature = "let")]
    let builder = if big { builder } else { builder.plugin(tauri_plugin_connector::init()) };
    let plugins = vec![
        #[cfg(feature = "element")]
        tauri_plugin_connector::init(),
        tauri_plugin_connector::init(),
    ];
    if cfg!(feature = "runtime") {
        builder.plugin(tauri_plugin_connector::init());
    } else {
        builder.plugin(tauri_plugin_connector::init());
    }
}

#[cfg(all(debug_assertions, feature = "function"))]
#[allow(dead_code)]
fn attach<A, B>(builder: Builder<A, B>) -> Builder<A, B> {
    other(); builder.setup(|app| { Ok(()) }).plugin(tauri_plugin_connector::ConnectorBuilder::new().build())
}

mod inner {
    #![cfg(feature = "inner")]
    fn a() {}
    fn b() { tauri_plugin_connector::init(); }
}
fn after() { tauri_plugin_connector::init(); }
"##;
        assert_eq!(
            gates(code),
            [
                r#"feature = "statement""#,
                "debug_assertions",
                "",
                r#"feature = "let""#,
                r#"feature = "element""#,
                "",
                r#"feature = "runtime""#,
                "",
                r#"all(debug_assertions, feature = "function")"#,
                r#"feature = "inner""#,
                "",
            ]
        );
    }

    #[test]
    fn a_file_that_is_being_typed_can_be_scanned() {
        let code = r##"
#![cfg(all(unix, feature = "é"))]
#[cfg(feature = "dev")]
#[path = "dev/tools.rs"]
mod dev;
fn run(b: B) {
    if cfg!(debug_assertions) && !tauri::is_dev() { b.plugin(tauri_plugin_connector::init()) }
    let c = ['"', '\'', b'x']; /* /* */ */
    app.add_capability(include_str!(concat!("a", r#"b"#)));
}
"##;
        let helpers = [devtools(&["attach"])];
        for (end, _) in code.char_indices() {
            scan(&code[..end], IDENT, &helpers);
        }
        for end in [
            "#[cfg(", "#[cfg( ", "#[cfg", "cfg!(", "cfg!", "is_dev(", "#![", "#", "use ", "fn",
            "mod",
        ] {
            scan(end, IDENT, &helpers);
        }
    }

    #[test]
    fn code_that_runs_only_under_tauri_dev_is_not_for_releases() {
        let code = r#"
fn run(b: B) {
    if tauri::is_dev() { b.plugin(tauri_plugin_connector::init()) }
    if is_dev() { b.plugin(tauri_plugin_connector::init()) }
    if big && tauri::is_dev() { b.plugin(tauri_plugin_connector::init()) }
    if !tauri::is_dev() { b.plugin(tauri_plugin_connector::init()) }
    let dev = tauri::is_dev();
    b.plugin(tauri_plugin_connector::init());
}
"#;
        assert_eq!(gates(code), ["dev", "dev", "dev", "not(dev)", ""]);
    }

    fn crate_with(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tc-source-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (path, text) in files {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        dir
    }

    /// `file: conditions` of every registration in a crate.
    fn registrations(name: &str, files: &[(&str, &str)]) -> Vec<String> {
        let dir = crate_with(name, files);
        let roots = [dir.join("src/lib.rs"), dir.join("src/main.rs")];
        let mut sources = Sources::default();
        sources.read(&dir, &roots, IDENT, &[]);
        let import = match sources.calls.is_empty() {
            true => "import ",
            false => "",
        };
        let found = sources
            .registrations()
            .iter()
            .map(|place| {
                assert_eq!(place.krate, dir);
                let file = place.file.strip_prefix(&dir).unwrap();
                format!("{}: {import}{}", file.display(), join(&place.gates)).replace('\\', "/")
            })
            .collect();
        let _ = fs::remove_dir_all(dir);
        found
    }

    #[test]
    fn literals_that_are_added_as_a_capability_are_marked() {
        let code = r#"
const FILE: &str = "const";
fn run(app: App) {
    #[cfg(feature = "dev")]
    app.add_capability(include_str!(concat!("a", "b")));
    #[cfg(feature = "other")]
    say("other");
    if cfg!(debug_assertions) { app.add_capability(FILE); }
    app.run(generate_context!(capabilities = ["file"], note = "more"));
}
"#;
        let literals = scan(code, IDENT, &[]).literals;
        let found: Vec<_> = literals
            .iter()
            .map(|found| (&*found.text, join(&found.place.gates), found.is_added))
            .collect();
        let feature = |name: &str| format!("feature = \"{name}\"");
        assert_eq!(
            found,
            [
                ("const", String::new(), false),
                ("a", feature("dev"), true),
                ("b", feature("dev"), true),
                ("other", feature("other"), false),
                ("file", String::new(), true),
                ("more", String::new(), false),
            ]
        );
    }

    #[test]
    fn code_that_uses_another_crate_is_found() {
        let found = |code: &str| -> Vec<String> {
            let mentions = scan(code, IDENT, &[devtools(&["attach"])]).mentions;
            let text = |found: &Mention| format!("{}: {}", found.code, join(&found.place.gates));
            mentions.iter().map(text).collect()
        };
        let code = r#"
#[cfg(debug_assertions)]
use devtools::{attach, log};
use other::devtools::Attach;
// devtools::attach()
fn run(b: B) {
    devtools::log("devtools::attach()");
    #[cfg(feature = "path")]
    let b = devtools::tools::attach::<Wry>(b);
    if cfg!(feature = "start") { ::devtools::attach(b); }
    #[cfg(feature = "name")]
    let b = attach(b);
    b.attach();
    other::attach(b);
    other::devtools::attach(b);
}
fn attach() {}
"#;
        assert_eq!(
            found(code),
            [
                "use devtools: debug_assertions",
                "devtools::log: ",
                "devtools::tools::attach: feature = \"path\"",
                "devtools::attach: feature = \"start\"",
                "attach` and the `use devtools: debug_assertions + feature = \"name\"",
                "attach` and the `use devtools: debug_assertions",
            ]
        );
        assert_eq!(
            found("use devtools::*; fn run() { attach() }"),
            ["use devtools: ", "attach: "]
        );
        // Neither names the crate.
        assert_eq!(found("fn run() { attach() }"), [""; 0]);
        assert_eq!(
            found("mod devtools; fn run() { devtools::attach() }"),
            [""; 0]
        );
    }

    #[test]
    fn the_names_that_a_use_brings_in_are_followed() {
        let found = |code: &str| -> Vec<String> {
            let mentions = scan(code, IDENT, &[devtools(&["attach"])]).mentions;
            let text = |found: &Mention| {
                format!(
                    "{:?}: {} = {}",
                    found.kind,
                    found.code,
                    found.names.join("::")
                )
            };
            mentions.iter().map(text).collect()
        };
        let code = r#"
use devtools::{self as dt, ui::{self, Settings}, attach as start};
fn run(b: B, settings: Settings) {
    let b = dt::attach(b);
    b.setup(start).start();
    ui::show::<Wry>(b);
    other::start(b);
}
"#;
        let names = [
            "Path: Settings = ui::Settings",
            "Path: dt::attach = attach",
            "Path: start = attach",
            "Path: ui::show = ui::show",
        ];
        let expected = [&["UsedImport: use devtools = "], &names[..]].concat();
        assert_eq!(found(code), expected);
        // Other code can use the rest.
        let expected = [&["Import: use devtools = "], &names[..]].concat();
        assert_eq!(found(&code.replace("{self as", "{log, self as")), expected);
        assert_eq!(
            found("use devtools::Attach as _; fn run(b: B) { let _ = b.attach(); }"),
            ["Import: use devtools = ", "Name: attach = attach"]
        );
        assert_eq!(
            found("use devtools::devtools; fn run(b: B) { devtools(b) }"),
            ["UsedImport: use devtools = ", "Path: devtools = devtools"]
        );
    }

    #[test]
    fn modules_inherit_the_conditions_of_their_declaration() {
        assert_eq!(
            registrations(
                "modules",
                &[
                    ("src/main.rs", "fn main() { app_lib::run() }"),
                    (
                        "src/lib.rs",
                        r#"mod setup;
#[cfg(test)] mod tests { fn t() { tauri_plugin_connector::init(); } }"#,
                    ),
                    (
                        "src/setup/mod.rs",
                        r#"#[cfg(feature = "dev-connector")] pub(crate) mod dev;"#
                    ),
                    ("src/setup/dev.rs", "mod plugin; use plugin::add;"),
                    (
                        "src/setup/dev/plugin.rs",
                        "use tauri_plugin_connector::ConnectorBuilder;
fn add() { ConnectorBuilder::new().build() }",
                    ),
                    (
                        "src/unused.rs",
                        "fn old() { tauri_plugin_connector::init() }"
                    ),
                ],
            ),
            [
                "src/lib.rs: test",
                r#"src/setup/dev/plugin.rs: feature = "dev-connector""#
            ]
        );
    }

    #[test]
    fn other_ways_to_reach_the_plugin_are_found() {
        assert_eq!(
            registrations(
                "path-attribute",
                &[
                    (
                        "src/lib.rs",
                        r#"#[cfg(debug_assertions)] #[path = "dev/tools.rs"] mod dev;"#
                    ),
                    (
                        "src/dev/tools.rs",
                        "use tauri_plugin_connector as connector;"
                    ),
                ],
            ),
            ["src/dev/tools.rs: import debug_assertions"]
        );
        // Declared by a macro doctor does not expand.
        assert_eq!(
            registrations(
                "macro",
                &[
                    ("src/lib.rs", "modules!(connector);"),
                    ("src/connector.rs", "tauri_plugin_connector::init()"),
                ],
            ),
            ["src/connector.rs: "]
        );
        assert!(registrations(
            "none",
            &[("src/lib.rs", "// tauri_plugin_connector::init()")]
        )
        .is_empty());
    }
}
