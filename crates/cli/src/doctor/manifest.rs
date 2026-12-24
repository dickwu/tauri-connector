//! Reads `Cargo.toml` as Cargo does, as far as it decides whether a build
//! compiles `tauri-plugin-connector` in.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use toml::{Table, Value};

use super::cfg::{Build, Cfg};
use super::project::{parse_toml, same, without_password};

pub(super) const CONNECTOR: &str = "tauri-plugin-connector";

/// A crate, with the crates of the same checkout that it reaches the
/// connector through.
#[derive(Default)]
pub(super) struct Crate {
    pub(super) dir: PathBuf,
    /// `lib.rs`, `main.rs` and the other files Cargo compiles directly.
    pub(super) roots: Vec<PathBuf>,
    pub(super) build_script: PathBuf,
    /// `name` under `[lib]`.
    lib: Option<String>,
    features: BTreeMap<String, Vec<String>>,
    /// The names of the optional dependencies.
    optional: BTreeSet<String>,
    pub(super) connector: Option<Dependency>,
    /// The connector in a table that does not count for the app here.
    elsewhere: Option<Dependency>,
    local: Vec<(Dependency, Crate)>,
    /// Why a connector that `Cargo.toml` mentions is not a dependency here.
    pub(super) problem: Option<String>,
    /// Why Cargo rejects `Cargo.toml`: a feature turns on the connector, which
    /// is not optional. Everything else here is as if it were.
    pub(super) rejected: Option<String>,
}

/// A crate as a build compiles it.
#[derive(Default)]
pub(super) struct Part {
    pub(super) features: BTreeSet<String>,
    /// The connector is on among its own dependencies.
    pub(super) connector: bool,
}

#[derive(Debug, Clone)]
pub(super) struct Dependency {
    /// Its name in the table and in features.
    pub(super) key: String,
    /// The version, path or repository, as `Cargo.toml` writes it.
    pub(super) source: String,
    pub(super) optional: bool,
    /// The `cfg(...)` or triple of a target-specific table.
    target: Option<String>,
    default_features: bool,
    features: Vec<String>,
    spec: Spec,
}

impl Dependency {
    /// Whether this machine's target is covered.
    fn applies_here(&self) -> bool {
        let Some(target) = &self.target else {
            return true;
        };
        let condition = target
            .strip_prefix("cfg(")
            .and_then(|target| target.strip_suffix(')'))
            .and_then(Cfg::parse);
        let build = Build {
            features: &BTreeSet::new(),
            release: false,
        };
        match condition {
            Some(cfg) => Cfg::all(&[cfg], &build) != Some(false),
            None => target.starts_with(std::env::consts::ARCH),
        }
    }

    fn is_on(&self, features: &BTreeSet<String>) -> bool {
        !self.optional || features.contains(&dep(&self.key))
    }

    /// What `Cargo.toml` in the folder `dir` has to say about the connector to
    /// get this one.
    fn seen_from(&self, dir: &Path) -> String {
        let is_shared = |workspace: &PathBuf| {
            self.key == CONNECTOR && workspace_dir(dir).is_some_and(|own| same(&own, workspace))
        };
        if self.spec.workspace.as_ref().is_some_and(is_shared) {
            return "workspace = true".to_string();
        }
        let names = ["version", "registry", "path", "git", "branch", "tag", "rev"];
        let mut parts = Vec::new();
        for name in names {
            let Some(value) = self.spec.text(name) else {
                continue;
            };
            let value = match (name, &self.spec.path) {
                ("path", Some(path)) if Path::new(&value).is_relative() => relative(dir, path),
                ("git", _) => match without_password(&value) {
                    shown if shown == value => value,
                    shown => shown.replacen("://", "://***@", 1),
                },
                _ => value,
            };
            parts.push(format!("{name} = {}", Value::from(value)));
        }
        if !self.default_features {
            parts.push("default-features = false".to_string());
        }
        parts.join(", ")
    }
}

impl Crate {
    pub(super) fn load(dir: &Path) -> Result<Self, String> {
        Self::read(dir, 8, &mut BTreeSet::new())
    }

    /// `without` collects crates that do not lead to the connector. `depth`
    /// ends a dependency cycle, which Cargo rejects.
    fn read(dir: &Path, depth: usize, without: &mut BTreeSet<PathBuf>) -> Result<Self, String> {
        let manifest = read_manifest(dir)?;
        let workspace = Workspace::of(dir, &manifest);
        let spec = |key: &str, value: &Value| Spec::of(key, value, dir, workspace.as_ref());
        let features = features(&manifest);
        let mut optional = BTreeSet::new();
        let mut connector = None;
        let mut elsewhere = None;
        let mut local = Vec::new();
        let mut problem = None;
        for name in ["build-dependencies", "dev-dependencies"] {
            let table = manifest.get(name).and_then(Value::as_table);
            let entries = table.into_iter().flatten();
            let mut entries = entries.map(|(key, value)| spec(key, value).dependency(key, None));
            if let Some(found) = entries.find(|entry| entry.spec.package == CONNECTOR) {
                problem = Some(format!("it is only listed under [{name}]"));
                elsewhere = Some(found).filter(|found| !found.spec.missing);
            }
        }
        for (target, table) in dependency_tables(&manifest) {
            for (key, value) in table {
                let dependency = spec(key, value).dependency(key, target);
                let spec = &dependency.spec;
                if dependency.optional {
                    optional.insert(key.clone());
                }
                if spec.package == CONNECTOR {
                    if spec.missing {
                        problem = Some(match &workspace {
                            Some(workspace) => format!(
                                "`{key}` is inherited, but [workspace.dependencies] in {} has no such entry",
                                workspace.dir.join("Cargo.toml").display()
                            ),
                            None => format!("`{key}` is inherited, but no workspace was found"),
                        });
                    } else if dependency.applies_here() {
                        connector.get_or_insert(dependency);
                    } else {
                        problem = Some(format!(
                            "[target.'{}'.dependencies] does not cover this machine",
                            target.unwrap_or_default()
                        ));
                        elsewhere = Some(dependency);
                    }
                } else if let Some(path) = &spec.path.as_ref().filter(|_| dependency.applies_here())
                {
                    let path = real(path);
                    if depth == 0 || without.contains(&path) {
                        continue;
                    }
                    match Self::read(&path, depth - 1, without) {
                        Ok(krate) if !krate.holders().is_empty() => {
                            local.push((dependency, krate));
                        }
                        _ => {
                            without.insert(path);
                        }
                    }
                }
            }
        }
        let mut rejected = None;
        if let Some(own) = connector
            .as_mut()
            .filter(|own| !optional.contains(&own.key))
        {
            let key = &own.key;
            let is_it = |item: &&String| {
                **item == dep(key) || (*item == key && !features.contains_key(key))
            };
            let mut lists = features.iter();
            rejected = lists.find_map(|(name, items)| {
                let item = items.iter().find(is_it)?;
                Some(format!(
                    "feature `{name}` includes `{item}`, but `{key}` is not an optional dependency"
                ))
            });
            if rejected.is_some() {
                own.optional = true;
                optional.insert(own.key.clone());
            }
        }
        let text = |table: &str, key: &str| manifest.get(table)?.get(key)?.as_str();
        Ok(Self {
            dir: dir.to_path_buf(),
            roots: source_roots(dir, &manifest),
            build_script: dir.join(text("package", "build").unwrap_or("build.rs")),
            lib: text("lib", "name").map(str::to_string),
            features,
            optional,
            problem: problem.filter(|_| connector.is_none()),
            rejected,
            connector,
            elsewhere,
            local,
        })
    }

    /// The crates that this one reaches the connector through, with their
    /// names in its code.
    pub(super) fn uses(&self) -> impl Iterator<Item = (String, &Crate)> {
        self.local.iter().map(|(dependency, krate)| {
            let is_renamed = dependency.spec.text("package").is_some();
            let lib = krate.lib.as_ref().filter(|_| !is_renamed);
            (lib.unwrap_or(&dependency.key).replace('-', "_"), krate)
        })
    }

    /// What the dependency on the connector has to say here to get the one
    /// that `Cargo.toml` lists elsewhere or another crate uses. Cargo accepts
    /// only one.
    pub(super) fn connector_in_use(&self) -> Option<String> {
        let mut holders = self.holders().into_iter();
        let of_helper = || holders.find_map(|krate| krate.connector.as_ref());
        let known = self.elsewhere.as_ref().or_else(of_helper)?;
        Some(known.seen_from(&self.dir)).filter(|entry| !entry.is_empty())
    }

    /// This crate and those it uses, as far as they have the connector among
    /// their own dependencies. Each once.
    pub(super) fn holders(&self) -> Vec<&Crate> {
        let own = self.connector.iter().map(|_| self);
        let inner = self.local.iter().flat_map(|(_, krate)| krate.holders());
        let mut found: Vec<&Crate> = own.chain(inner).collect();
        let mut seen = BTreeSet::new();
        found.retain(|krate| seen.insert(&krate.dir));
        found
    }

    /// `holders()` without this crate.
    pub(super) fn helpers(&self) -> impl Iterator<Item = &Crate> {
        let holders = self.holders().into_iter();
        holders.filter(|krate| krate.dir != self.dir)
    }

    /// The crates that a build of this one with `features` compiles, by their
    /// folders. `without` leaves out one feature and what only that turns on.
    pub(super) fn build(
        &self,
        features: &[String],
        without: Option<&str>,
    ) -> BTreeMap<&Path, Part> {
        let mut parts = BTreeMap::new();
        self.add_to(&mut parts, self.enabled(features, without));
        parts
    }

    fn add_to<'a>(&'a self, parts: &mut BTreeMap<&'a Path, Part>, on: BTreeSet<String>) {
        for (dependency, krate) in &self.local {
            if !dependency.is_on(&on) {
                continue;
            }
            let mut features = dependency.features.clone();
            if dependency.default_features {
                features.push("default".into());
            }
            features.extend(on.iter().filter_map(|item| {
                let (key, feature) = item.split_once('/')?;
                (key.trim_end_matches('?') == dependency.key).then(|| feature.to_string())
            }));
            krate.add_to(parts, krate.enabled(&features, None));
        }
        let part = parts.entry(&self.dir).or_default();
        part.connector |= self.connector.as_ref().is_some_and(|own| own.is_on(&on));
        part.features.extend(on);
    }

    /// Whether the connector is an optional dependency of this crate.
    pub(super) fn is_optional(&self) -> bool {
        self.connector.as_ref().is_some_and(|own| own.optional)
    }

    /// Whether this crate has the connector in a build with `features`.
    pub(super) fn has_connector(&self, features: &[String]) -> bool {
        let on = self.enabled(features, None);
        self.connector.as_ref().is_some_and(|own| own.is_on(&on))
    }

    /// `requested` features with everything they switch on: other features,
    /// `dep:key` for optional dependencies and `key/feature`.
    fn enabled(&self, requested: &[String], without: Option<&str>) -> BTreeSet<String> {
        let mut on = BTreeSet::new();
        let mut todo = requested.to_vec();
        while let Some(item) = todo.pop() {
            if Some(&*item) == without || !on.insert(item.clone()) || item.starts_with("dep:") {
                continue;
            }
            if let Some(items) = self.features.get(&item) {
                todo.extend(items.iter().cloned());
            } else if let Some((key, _)) = item.split_once('/') {
                // `key?/feature` leaves the dependency off.
                if self.optional.contains(key) {
                    todo.push(dep(key));
                    // It turns on the feature of that name, too.
                    if self.features.contains_key(key) || self.has_own_feature(key) {
                        todo.push(key.to_string());
                    }
                }
            } else if self.has_own_feature(&item) {
                todo.push(dep(&item));
            }
        }
        on
    }

    /// Cargo names a feature after each optional dependency, unless some
    /// feature refers to it as `dep:key`.
    fn has_own_feature(&self, key: &str) -> bool {
        let explicit = dep(key);
        !self
            .features
            .values()
            .flatten()
            .any(|item| *item == explicit)
    }

    /// How `default` turns on `feature`, the connector or one of `inner`, the
    /// features of helper crates: each entry with the list it is in.
    pub(super) fn default_entries(&self, feature: &str, inner: &[String]) -> Vec<(&str, &str)> {
        let on = self.enabled(&["default".into()], Some(feature));
        let counts = |item: &&String| {
            let is_direct = || {
                let on = self.enabled(std::slice::from_ref(*item), None);
                !self.features.contains_key(*item) && on.contains(&dep(self.key()))
            };
            *item == feature || inner.contains(item) || is_direct()
        };
        let lists = self.features.iter().filter(|(list, _)| on.contains(*list));
        lists
            .flat_map(|(list, items)| items.iter().filter(counts).map(|item| (&**item, &**list)))
            .collect()
    }

    /// The features and dependencies that a build without `feature` lacks,
    /// besides the connector and helper crates.
    pub(super) fn only_through(&self, feature: &str) -> BTreeSet<String> {
        let rest = self.enabled(&["default".into()], Some(feature));
        let lost = self.enabled(&[feature.into()], None).into_iter();
        let lost = lost.filter(|item| !rest.contains(item));
        let names = lost.map(|item| item.trim_start_matches("dep:").to_string());
        let helpers = self.local.iter().map(|(helper, _)| &*helper.key);
        let known: Vec<&str> = helpers.chain([self.key(), feature]).collect();
        names
            .filter(|name| !known.contains(&name.split(['/', '?']).next().unwrap_or(name)))
            .collect()
    }

    /// The connector's name in `Cargo.toml`.
    fn key(&self) -> &str {
        self.connector.as_ref().map_or(CONNECTOR, |own| &own.key)
    }

    /// The connector's name in code.
    pub(super) fn ident(&self) -> String {
        self.key().replace('-', "_")
    }

    /// The line under `[features]` that makes `feature` turn on the connector
    /// and `inner`, the features of helper crates. `None` if it does already.
    /// `asked` are features that something asks for by name.
    pub(super) fn feature_line(
        &self,
        feature: &str,
        inner: &[String],
        asked: &[String],
    ) -> Option<String> {
        let on = self.enabled(&[feature.into()], None);
        let key = self.key();
        // Cargo rejects the plain name once a feature has it with `dep:`.
        let mut others = self.features.values().flatten().chain(asked);
        let is_plain = !self.features.contains_key(key) && others.any(|item| item == key);
        let own = if is_plain { key.into() } else { dep(key) };
        let own = (!on.contains(&dep(key))).then_some(own);
        let inner = inner.iter().filter(|item| !on.contains(*item)).cloned();
        let missing: Vec<String> = own.into_iter().chain(inner).collect();
        if missing.is_empty() {
            return None;
        }
        let mut items = self.features.get(feature).cloned().unwrap_or_default();
        if self.implicit().any(|name| name == feature) {
            // Cargo fills this feature in only while `[features]` has none.
            items.push(dep(feature));
        }
        items.extend(missing);
        let line = Table::from_iter([(feature.to_string(), Value::from(items))]);
        Some(line.to_string().trim_end().to_string())
    }

    /// The features that Cargo names after optional dependencies.
    fn implicit(&self) -> impl Iterator<Item = &String> {
        let names = self.optional.iter();
        names.filter(|key| !self.features.contains_key(*key) && self.has_own_feature(key))
    }

    /// The feature under `[features]` that turns on the connector; of several,
    /// the one that switches on the least.
    pub(super) fn own_feature(&self) -> Option<String> {
        let mut names = self.feature_names().into_iter();
        names.find(|name| {
            self.features.contains_key(name)
                && !self.has_connector(&[])
                && self.has_connector(std::slice::from_ref(name))
        })
    }

    /// What to ask for if a build needs the feature `name`. One of an optional
    /// crate comes with the feature that turns the crate on, because the code
    /// that uses it waits for that.
    pub(super) fn with_its_crate(&self, name: &str) -> Vec<String> {
        let own = name.split_once('/').and_then(|(key, _)| {
            let mut names = self.feature_names().into_iter();
            names.find(|own| {
                let on = self.enabled(std::slice::from_ref(own), None);
                !own.contains('/') && on.contains(&dep(key))
            })
        });
        own.into_iter().chain([name.to_string()]).collect()
    }

    /// Features to ask for by name, besides `default`: those in `[features]`,
    /// those of optional dependencies, then `key/feature`. In each group,
    /// first those that switch on the least.
    pub(super) fn feature_names(&self) -> Vec<String> {
        let mut names: BTreeSet<String> = self.features.keys().cloned().collect();
        names.remove("default");
        names.extend(self.implicit().cloned());
        for (dependency, krate) in &self.local {
            // Cargo does not reach further than to a direct dependency.
            let inner = krate.feature_names().into_iter();
            let inner = inner.filter(|name| !name.contains('/'));
            names.extend(inner.map(|name| format!("{}/{name}", dependency.key)));
        }
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort_by_cached_key(|name| {
            let on = self.enabled(std::slice::from_ref(name), None);
            let is_own = self.features.contains_key(name);
            (name.contains('/'), !is_own, on.len())
        });
        names
    }
}

fn dep(key: &str) -> String {
    format!("dep:{key}")
}

fn read_manifest(dir: &Path) -> Result<Table, String> {
    let text = fs::read_to_string(dir.join("Cargo.toml")).map_err(|e| e.to_string())?;
    parse_toml(&text)
}

/// `[dependencies]` and every `[target.<target>.dependencies]`.
fn dependency_tables(manifest: &Table) -> Vec<(Option<&str>, &Table)> {
    let own = manifest.get("dependencies").and_then(Value::as_table);
    let targets = manifest.get("target").and_then(Value::as_table);
    own.map(|table| (None, table))
        .into_iter()
        .chain(targets.into_iter().flatten().filter_map(|(target, value)| {
            let table = value.get("dependencies")?.as_table()?;
            Some((Some(target.as_str()), table))
        }))
        .collect()
}

fn features(manifest: &Table) -> BTreeMap<String, Vec<String>> {
    manifest
        .get("features")
        .and_then(Value::as_table)
        .into_iter()
        .flatten()
        .map(|(name, items)| (name.clone(), strings(Some(items))))
        .collect()
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_string))
        .collect()
}

fn source_roots(dir: &Path, manifest: &Table) -> Vec<PathBuf> {
    let path_of = |target: &Value| Some(dir.join(target.get("path")?.as_str()?));
    let mut roots = vec![dir.join("src/lib.rs"), dir.join("src/main.rs")];
    roots.extend(manifest.get("lib").and_then(path_of));
    roots.extend(
        manifest
            .get("bin")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(path_of),
    );
    for entry in fs::read_dir(dir.join("src/bin"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        roots.push(if path.is_dir() {
            path.join("main.rs")
        } else {
            path
        });
    }
    roots.retain(|root| root.is_file());
    roots
}

/// The folder of the Cargo workspace that the crate in `dir` is part of.
pub(super) fn workspace_dir(dir: &Path) -> Option<PathBuf> {
    let manifest = read_manifest(dir).ok()?;
    Some(Workspace::of(dir, &manifest)?.dir)
}

/// The workspace a crate inherits `x.workspace = true` from.
struct Workspace {
    dir: PathBuf,
    dependencies: Table,
}

impl Workspace {
    fn of(dir: &Path, manifest: &Table) -> Option<Self> {
        let named = manifest
            .get("package")
            .and_then(|package| package.get("workspace"))
            .and_then(Value::as_str)
            .map(|path| dir.join(path));
        let dirs = match &named {
            Some(root) => vec![root.as_path()],
            None => dir.ancestors().collect(),
        };
        let found = dirs.into_iter().find_map(|root| {
            let table = if root == dir {
                manifest.clone()
            } else {
                read_manifest(root).ok()?
            };
            let workspace = table.get("workspace")?;
            let lists = |name: &str| {
                let paths = strings(workspace.get(name));
                paths.iter().any(|path| dir.starts_with(root.join(path)))
            };
            let is_part = lists("members") || !lists("exclude");
            Some(is_part.then(|| {
                Self {
                    dir: root.to_path_buf(),
                    dependencies: workspace
                        .get("dependencies")
                        .and_then(Value::as_table)
                        .cloned()
                        .unwrap_or_default(),
                }
            }))
        });
        found.flatten()
    }
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or(path.to_path_buf())
}

/// `path` as `Cargo.toml` in the folder `dir` names it. A link in it stays:
/// for Cargo, the folder behind it would be another source.
fn relative(dir: &Path, path: &Path) -> String {
    let parts = |path: &Path| {
        let mut parts = Vec::new();
        for part in path.components() {
            match part {
                Component::ParentDir => drop(parts.pop()),
                part => parts.push(part.as_os_str().to_string_lossy().into_owned()),
            }
        }
        parts
    };
    let (from, to) = (parts(&real(dir)), parts(path));
    let both = from.iter().zip(&to);
    let shared = both.take_while(|(a, b)| a == b).count();
    if shared == 0 {
        // On another drive.
        return path.display().to_string();
    }
    let up = from[shared..].iter().map(|_| "..");
    let down = to[shared..].iter().map(String::as_str);
    up.chain(down).collect::<Vec<_>>().join("/")
}

/// One dependency entry, merged with the workspace entry it inherits.
#[derive(Debug, Clone)]
struct Spec {
    package: String,
    path: Option<PathBuf>,
    /// Inherited, but the workspace has no such entry.
    missing: bool,
    own: Table,
    /// The folder of the workspace that has the entry.
    workspace: Option<PathBuf>,
    inherited: Table,
}

impl Spec {
    fn of(key: &str, value: &Value, dir: &Path, workspace: Option<&Workspace>) -> Self {
        let table = |value: &Value| match value {
            Value::Table(table) => table.clone(),
            version => Table::from_iter([("version".to_string(), version.clone())]),
        };
        let own = table(value);
        let inherits = own.get("workspace").and_then(Value::as_bool) == Some(true);
        let entry = workspace.filter(|_| inherits).and_then(|workspace| {
            let entry = workspace.dependencies.get(key)?;
            Some((table(entry), workspace.dir.as_path()))
        });
        let mut spec = Self {
            package: String::new(),
            path: None,
            missing: inherits && entry.is_none(),
            own,
            workspace: entry.as_ref().map(|(_, dir)| dir.to_path_buf()),
            inherited: entry.map(|(table, _)| table).unwrap_or_default(),
        };
        let base = real(spec.workspace.as_deref().unwrap_or(dir));
        spec.path = spec.text("path").map(|path| base.join(path));
        spec.package = spec.text("package").unwrap_or_else(|| key.to_string());
        spec
    }

    fn get(&self, name: &str) -> Option<&Value> {
        self.own.get(name).or_else(|| self.inherited.get(name))
    }

    fn text(&self, name: &str) -> Option<String> {
        self.get(name)?.as_str().map(str::to_string)
    }

    fn dependency(self, key: &str, target: Option<&str>) -> Dependency {
        let source = match (self.text("path"), self.text("git"), self.text("version")) {
            (Some(path), ..) => format!("{{ path = \"{path}\" }}"),
            (_, Some(url), _) => format!("{{ git = \"{}\" }}", without_password(&url)),
            (.., version) => format!("\"{}\"", version.as_deref().unwrap_or("*")),
        };
        let flag = |name: &str| self.get(name).and_then(Value::as_bool);
        Dependency {
            key: key.to_string(),
            source,
            optional: flag("optional") == Some(true),
            target: target.map(str::to_string),
            default_features: flag("default-features") != Some(false),
            features: [&self.own, &self.inherited]
                .into_iter()
                .flat_map(|table| strings(table.get("features")))
                .collect(),
            spec: self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::project::tests::Fixture;
    use super::*;

    fn load(name: &str, files: &[(&str, &str)]) -> Crate {
        let fixture = Fixture::new(name, files);
        Crate::load(&fixture.0.join("src-tauri")).unwrap()
    }

    /// Whether `cargo build --features <features>` compiles the connector in.
    fn builds(krate: &Crate, features: &[&str]) -> bool {
        let mut features: Vec<String> = features.iter().map(|name| name.to_string()).collect();
        features.push("default".into());
        let own = krate.has_connector(&features);
        let parts = krate.build(&features, None);
        assert_eq!(parts[&*krate.dir].connector, own);
        parts.values().any(|part| part.connector)
    }

    #[test]
    fn every_way_to_write_the_dependency_is_read() {
        let mut found = Vec::new();
        for (index, manifest) in [
            "[dependencies] # all of them\ntauri-plugin-connector = \"0.17\" # dev only",
            "[dependencies.tauri-plugin-connector]\nversion = \"0.17\"\nfeatures = [\n  \"xcap\", # one per line\n]",
            "[dependencies]\ntauri-plugin-connector.version = \"0.17\"",
            "[dependencies]\ntauri-plugin-connector = { path = \"../../plugin\" }",
            "[dependencies]\nconnector = { package = \"tauri-plugin-connector\", git = \"https://user:token@example.com/c\" }",
            "[target.'cfg(not(any(target_os = \"android\", target_os = \"ios\")))'.dependencies]\ntauri-plugin-connector = \"0.17\"",
            "[target.\"cfg(any(windows, unix))\".dependencies.tauri-plugin-connector]\nversion = \"0.17\"",
        ]
        .into_iter()
        .enumerate()
        {
            let krate = load(&format!("dep-{index}"), &[("src-tauri/Cargo.toml", manifest)]);
            assert!(builds(&krate, &[]), "{manifest}");
            let ident = krate.ident();
            found.push(format!("{ident} {}", krate.connector.unwrap().source));
        }
        assert_eq!(
            found,
            [
                "tauri_plugin_connector \"0.17\"",
                "tauri_plugin_connector \"0.17\"",
                "tauri_plugin_connector \"0.17\"",
                "tauri_plugin_connector { path = \"../../plugin\" }",
                "connector { git = \"https://example.com/c\" }",
                "tauri_plugin_connector \"0.17\"",
                "tauri_plugin_connector \"0.17\"",
            ]
        );
    }

    #[test]
    fn a_connector_that_no_build_gets_is_explained() {
        let elsewhere = if cfg!(windows) { "unix" } else { "windows" };
        for (index, (manifest, problem)) in [
            ("[dependencies]\nserde = \"1\"", None),
            ("[dependencies]\n# tauri-plugin-connector = \"0.17\"", None),
            (
                "[package.metadata]\ntauri-plugin-connector = \"0.17\"",
                None,
            ),
            (
                "[dev-dependencies]\ntauri-plugin-connector = \"0.17\"",
                Some("it is only listed under [dev-dependencies]"),
            ),
            (
                &format!(
                    "[target.'cfg({elsewhere})'.dependencies]\ntauri-plugin-connector = \"0.17\""
                ),
                Some("does not cover this machine"),
            ),
            (
                "[workspace]\n[dependencies]\ntauri-plugin-connector.workspace = true",
                Some("[workspace.dependencies]"),
            ),
            (
                "[dependencies]\ntauri-plugin-connector.workspace = true",
                Some("no workspace was found"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let krate = load(
                &format!("none-{index}"),
                &[("src-tauri/Cargo.toml", manifest)],
            );
            assert!(
                !builds(&krate, &[]) && krate.holders().is_empty(),
                "{manifest}"
            );
            match (&krate.problem, problem) {
                (Some(found), Some(problem)) => assert!(found.contains(problem), "{found}"),
                (found, None) => assert_eq!(*found, None, "{manifest}"),
                (None, _) => panic!("not explained: {manifest}"),
            }
        }
        let fixture = Fixture::new("bad-manifest", &[("src-tauri/Cargo.toml", "[dependencies")]);
        assert!(Crate::load(&fixture.0.join("src-tauri")).is_err());
        assert!(Crate::load(&fixture.0).is_err());
    }

    #[test]
    fn workspace_dependencies_are_inherited() {
        let krate = load(
            "workspace",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"src-tauri\"]\n[workspace.dependencies]\n\
                     connector = { package = \"tauri-plugin-connector\", version = \"0.17\" }",
                ),
                (
                    "src-tauri/Cargo.toml",
                    "[dependencies]\nconnector = { workspace = true, optional = true }\n\
                     [features]\ndev = [\"dep:connector\"]",
                ),
            ],
        );
        assert_eq!(krate.connector.as_ref().unwrap().source, "\"0.17\"");
        assert!(!builds(&krate, &[]));
        assert!(builds(&krate, &["dev"]));
        assert!(!builds(&krate, &["connector"]), "`dep:` hides that feature");
        assert_eq!(krate.feature_names(), ["dev"]);
    }

    #[test]
    fn features_switch_an_optional_dependency_on() {
        let krate = load(
            "features",
            &[(
                "src-tauri/Cargo.toml",
                r#"
[dependencies]
tauri-plugin-connector = { version = "0.17", optional = true }
[features] # generated
default = ["ui"]
ui = []
everything = [
  "ui",
  "devtools", # the connector too
]
devtools = ["tauri-plugin-connector"]
capture = ["tauri-plugin-connector/xcap"]
maybe = ["tauri-plugin-connector?/xcap"]
[features.nested]
x = 1
"#,
            )],
        );
        for (feature, on) in [
            ("ui", false),
            ("everything", true),
            ("devtools", true),
            ("tauri-plugin-connector", true),
            ("capture", true),
            ("maybe", false),
            ("unknown", false),
        ] {
            assert_eq!(builds(&krate, &[feature]), on, "{feature}");
        }
        assert!(!builds(&krate, &[]));
        // The user's own names first, and of those the smallest.
        let names = krate.feature_names();
        let position = |name: &str| names.iter().position(|n| n == name).unwrap();
        assert!(position("devtools") < position("everything"), "{names:?}");
        assert_eq!(names.last().unwrap(), "tauri-plugin-connector");
    }

    /// As Cargo does, checked with real builds.
    #[test]
    fn a_feature_of_an_optional_crate_turns_on_the_one_with_its_name() {
        let (name, inner) = ("tauri-plugin-connector", "tauri-plugin-connector/xcap");
        for (index, (optional, features, asked, on)) in [
            (true, "", inner, true),
            (true, "dev = [\"tauri-plugin-connector/xcap\"]", "dev", true),
            (
                true,
                "tauri-plugin-connector = [\"dep:tauri-plugin-connector\"]",
                inner,
                true,
            ),
            // Then there is no such feature.
            (true, "dev = [\"dep:tauri-plugin-connector\"]", inner, false),
            (false, "tauri-plugin-connector = []", inner, false),
            (true, "", "tauri-plugin-connector?/xcap", false),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = format!(
                "[dependencies]\n{name} = {{ version = \"0.17\", optional = {optional} }}\n[features]\n{features}"
            );
            let files = [("src-tauri/Cargo.toml", &*manifest)];
            let krate = load(&format!("inner-{index}"), &files);
            let parts = krate.build(&[asked.into()], None);
            let found = parts[&*krate.dir].features.contains(name);
            assert_eq!(found, on, "{asked}: {features}");
        }
    }

    #[test]
    fn what_default_turns_on_is_found_in_the_list_that_has_it() {
        let connector = "[dependencies]\n\
             tauri-plugin-connector = { version = \"0.17\", optional = true }\n[features]\n";
        for (index, (features, feature, entries, others)) in [
            (
                "default = [\"ui\", \"dev\"]\nui = []\ndev = [\"dep:tauri-plugin-connector\"]",
                "dev",
                &[("dev", "default")][..],
                &[][..],
            ),
            (
                "default = [\"desktop\"]\ndesktop = [\"updater\", \"dev\"]\nupdater = []\n\
                 dev = [\"dep:tauri-plugin-connector\"]",
                "dev",
                &[("dev", "desktop")],
                &[],
            ),
            // Two ways to it, and a cycle.
            (
                "default = [\"a\", \"tauri-plugin-connector/xcap\"]\na = [\"b\", \"dev\"]\n\
                 b = [\"a\"]\ndev = [\"tauri-plugin-connector\"]",
                "dev",
                &[("dev", "a"), ("tauri-plugin-connector/xcap", "default")],
                &[],
            ),
            // Nothing but the connector's feature turns these on.
            (
                "default = [\"desktop\"]\ndesktop = [\"updater\", \"dep:tauri-plugin-connector\"]\n\
                 updater = [\"dep:tauri-plugin-updater\"]",
                "desktop",
                &[("desktop", "default")],
                &["tauri-plugin-updater", "updater"],
            ),
            // A feature that is still to be written.
            (
                "default = [\"dep:tauri-plugin-connector\"]",
                "dev-connector",
                &[("dep:tauri-plugin-connector", "default")],
                &[],
            ),
            ("dev = [\"dep:tauri-plugin-connector\"]", "dev", &[], &[]),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = format!("{connector}{features}");
            let files = [("src-tauri/Cargo.toml", &*manifest)];
            let krate = load(&format!("default-{index}"), &files);
            assert_eq!(krate.default_entries(feature, &[]), entries, "{features}");
            let lost: Vec<String> = krate.only_through(feature).into_iter().collect();
            assert_eq!(lost, others, "{features}");
        }
    }

    /// As Cargo sees it, checked with its own error messages.
    #[test]
    fn a_feature_for_a_connector_that_is_not_optional_is_rejected() {
        let elsewhere = if cfg!(windows) { "unix" } else { "windows" };
        let plain = "tauri-plugin-connector = \"0.17\"";
        let optional = "tauri-plugin-connector = { version = \"0.17\", optional = true }";
        let both = format!("{plain}\n[target.'cfg({elsewhere})'.dependencies]\n{optional}");
        let problem = |item: &str| {
            format!("feature `dev` includes `{item}`, but `tauri-plugin-connector` is not an optional dependency")
        };
        let (name, dep) = ("tauri-plugin-connector", "dep:tauri-plugin-connector");
        for (index, (dependencies, item, more, rejected)) in [
            (plain, dep, "", Some(problem(dep))),
            (plain, name, "", Some(problem(name))),
            // The name of a feature.
            (plain, name, "tauri-plugin-connector = []", None),
            (plain, "tauri-plugin-connector/xcap", "", None),
            (optional, dep, "", None),
            (optional, name, "", None),
            // Optional in any table is enough.
            (&both, dep, "", None),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest =
                format!("[dependencies]\n{dependencies}\n[features]\ndev = [\"{item}\"]\n{more}");
            let files = [("src-tauri/Cargo.toml", &*manifest)];
            let krate = load(&format!("rejected-{index}"), &files);
            assert_eq!(krate.rejected, rejected, "{manifest}");
            // The rest is about the manifest as it will be.
            let is_plain = dependencies != optional && rejected.is_none();
            assert_eq!(krate.has_connector(&[]), is_plain, "{manifest}");
            assert!(krate.has_connector(&["dev".into()]), "{manifest}");
        }
    }

    #[test]
    fn a_feature_line_keeps_what_the_feature_has() {
        let line = |name: &str, connector: &str, features: &str, feature: &str| {
            let manifest = format!("[dependencies]\n{connector}\n[features]\n{features}");
            let files = [("src-tauri/Cargo.toml", &*manifest)];
            let krate = load(&format!("line-{name}"), &files);
            let line = krate.feature_line(feature, &[], &[]);
            // With the line, the feature turns the connector on.
            if let Some(line) = &line {
                let mut table: Table = manifest.parse().unwrap();
                let line: Table = line.parse().unwrap();
                table["features"].as_table_mut().unwrap().extend(line);
                let krate = load(name, &[("src-tauri/Cargo.toml", &table.to_string())]);
                assert!(krate.feature_line(feature, &[], &[]).is_none(), "{table}");
            }
            line
        };
        let optional = "tauri-plugin-connector = { version = \"0.17\", optional = true }";
        for (name, features, expected) in [
            (
                "new",
                "ui = []",
                Some(r#"dev = ["dep:tauri-plugin-connector"]"#),
            ),
            (
                "empty",
                "dev = []",
                Some(r#"dev = ["dep:tauri-plugin-connector"]"#),
            ),
            (
                "more",
                "dev = [\n  \"ui\", # colors\n]\nui = []",
                Some(r#"dev = ["ui", "dep:tauri-plugin-connector"]"#),
            ),
            ("done", "dev = [\"dep:tauri-plugin-connector\"]", None),
            (
                "indirect",
                "dev = [\"all\"]\nall = [\"tauri-plugin-connector\"]",
                None,
            ),
            // `dep:` here would take the plain name from the other feature.
            (
                "plain",
                "all = [\"tauri-plugin-connector\"]",
                Some(r#"dev = ["tauri-plugin-connector"]"#),
            ),
        ] {
            let found = line(name, optional, features, "dev");
            assert_eq!(found.as_deref(), expected, "{features}");
        }
        // The feature that Cargo names after a dependency, until it is written.
        let helper = format!("{optional}\nui = {{ path = \"../ui\", optional = true }}");
        assert_eq!(
            line("implicit", &helper, "", "ui").as_deref(),
            Some(r#"ui = ["dep:ui", "dep:tauri-plugin-connector"]"#)
        );
        let renamed = "inspector = { package = \"tauri-plugin-connector\", optional = true }";
        assert_eq!(
            line("renamed", renamed, "", "dev").as_deref(),
            Some(r#"dev = ["dep:inspector"]"#)
        );
        // The dependency is still missing.
        assert_eq!(
            line("missing", "", "", "dev.x").as_deref(),
            Some(r#""dev.x" = ["dep:tauri-plugin-connector"]"#)
        );
        // `build.features` has the plain name, which `dep:` would take away.
        for (name, features, expected) in [
            ("asked", "", r#"dev = ["tauri-plugin-connector"]"#),
            // There, it is another feature.
            (
                "asked-own",
                "tauri-plugin-connector = []",
                r#"dev = ["dep:tauri-plugin-connector"]"#,
            ),
        ] {
            let manifest = format!("[dependencies]\n{optional}\n[features]\n{features}");
            let krate = load(name, &[("src-tauri/Cargo.toml", &manifest)]);
            let found = krate.feature_line("dev", &[], &[CONNECTOR.into()]);
            assert_eq!(found.as_deref(), Some(expected));
        }
    }

    /// Two sources of a crate with `links` do not resolve. Checked with Cargo.
    #[test]
    fn the_app_gets_the_connector_that_another_crate_has() {
        let in_use = |root: &str, connector: &str, app: &str| {
            let helper = format!("[dependencies]\n{connector}");
            let files = [
                ("src-tauri/Cargo.toml", app),
                ("crates/devtools/Cargo.toml", &*helper),
                ("Cargo.toml", root),
            ];
            let fixture = Fixture::new("source", &files);
            #[cfg(unix)]
            std::os::unix::fs::symlink("crates", fixture.0.join("linked")).unwrap();
            let krate = Crate::load(&fixture.0.join("src-tauri")).unwrap();
            krate.connector_in_use()
        };
        let app = "[dependencies]\ndevtools = { path = \"../crates/devtools\" }";
        let absolute = Value::from(std::env::temp_dir().display().to_string());
        let absolute = format!("path = {absolute}");
        let git = "git = \"https://example.com/c\"";
        for (entry, expected) in [
            ("version = \"=0.17.11\"", "version = \"=0.17.11\""),
            (
                "path = \"../../vendor/connector\", default-features = false",
                "path = \"../vendor/connector\", default-features = false",
            ),
            (&*absolute, &*absolute),
            // The folder behind a link would be another source.
            ("path = \"../../linked\"", "path = \"../linked\""),
            (
                &*format!("branch = \"next\", {git}"),
                &*format!("{git}, branch = \"next\""),
            ),
            (
                &*format!("{git}, tag = \"v1\""),
                &*format!("{git}, tag = \"v1\""),
            ),
            (
                &*format!("{git}, rev = \"abc\""),
                &*format!("{git}, rev = \"abc\""),
            ),
            (
                "git = \"https://user:token@example.com/c\"",
                "git = \"https://***@example.com/c\"",
            ),
        ] {
            let found = in_use("", &format!("tauri-plugin-connector = {{ {entry} }}"), app);
            assert_eq!(found.as_deref(), Some(expected));
        }

        let vendored = "path = \"../vendor/connector\"";
        let inherited = "tauri-plugin-connector.workspace = true";
        let shared = "[workspace.dependencies]\n\
                      tauri-plugin-connector = { path = \"vendor/connector\" }";
        let member = "[workspace]\nmembers = [\"src-tauri\", \"crates/devtools\"]";
        let root = format!("{member}\n{shared}");
        let found = in_use(&root, inherited, app);
        assert_eq!(found.as_deref(), Some("workspace = true"));
        // Not for an app outside the workspace.
        let root = format!("[workspace]\nexclude = [\"src-tauri\"]\n{shared}");
        assert_eq!(in_use(&root, inherited, app).as_deref(), Some(vendored));
        let own = format!("[workspace]\n{app}");
        assert_eq!(in_use(&root, inherited, &own).as_deref(), Some(vendored));
        // Nor if the app's code would need another name.
        let root = "[workspace.dependencies]\ntools = { package = \"tauri-plugin-connector\", path = \"vendor/connector\" }";
        let found = in_use(root, "tools.workspace = true", app);
        assert_eq!(found.as_deref(), Some(vendored));

        // The app's own entry, where it does not help.
        let own = format!("[dev-dependencies]\ntauri-plugin-connector = {{ {vendored} }}");
        assert_eq!(in_use("", "", &own).as_deref(), Some(vendored));
        assert_eq!(in_use("", "", app), None);
    }

    #[test]
    fn the_connector_is_found_through_crates_of_the_same_checkout() {
        let krate = load(
            "local",
            &[
                (
                    "src-tauri/Cargo.toml",
                    "[dependencies]\ncore = { path = \"../core\" }\n\
                     devtools = { path = \"../devtools\", optional = true }\n\
                     [features]\ndev = [\"devtools\", \"devtools/remote\"]",
                ),
                (
                    "core/Cargo.toml",
                    "[dependencies]\ndevtools = { path = \"../devtools\" }\ncore = { path = \".\" }",
                ),
                (
                    "devtools/Cargo.toml",
                    "[dependencies]\nserde = \"1\"\ntauri-plugin-connector = { version = \"0.17\", optional = true }\n\
                     [features]\nremote = [\"dep:tauri-plugin-connector\"]",
                ),
            ],
        );
        assert!(krate.connector.is_none());
        let [devtools] = krate.holders()[..] else {
            panic!("the crate is reached twice, but there is one");
        };
        assert!(devtools.dir.ends_with("devtools"));
        assert!(!builds(&krate, &[]));
        assert!(!builds(&krate, &["devtools"]), "on, but without `remote`");
        assert!(builds(&krate, &["dev"]));
        assert!(builds(&krate, &["devtools/remote"]));
        assert_eq!(
            krate.feature_names(),
            ["dev", "devtools", "devtools/remote"],
            "`core/devtools/remote` is not a name in Cargo"
        );
        // The app's code for the optional crate waits for one of its own.
        assert_eq!(
            krate.with_its_crate("devtools/remote"),
            ["dev", "devtools/remote"]
        );
        assert_eq!(krate.with_its_crate("dev"), ["dev"]);
        // A feature has its name only in the crate that it belongs to.
        let parts = krate.build(&["devtools/remote".into()], None);
        assert!(parts[&*devtools.dir].features.contains("remote"));
        assert!(!parts[&*krate.dir].features.contains("remote"));
        // The app needs the dependency itself, and turns on both.
        assert_eq!(
            krate
                .feature_line("dev", &["devtools/remote".into()], &[])
                .as_deref(),
            Some(r#"dev = ["devtools", "devtools/remote", "dep:tauri-plugin-connector"]"#)
        );
        assert_eq!(
            krate
                .feature_line("new", &["devtools/remote".into()], &[])
                .as_deref(),
            Some(r#"new = ["dep:tauri-plugin-connector", "devtools/remote"]"#)
        );
    }
}
