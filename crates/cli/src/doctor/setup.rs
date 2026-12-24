//! The Plugin Setup section: does a development build contain the connector,
//! and may the page report to it?

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::slice;

use serde_json::Value;

use super::capabilities::{broken_grant, grants, Grant, Loader, PERMISSION};
use super::cfg::{Build, Cfg};
use super::launch::{build_features, tauri_dev, Launch};
use super::manifest::{Crate, Part, CONNECTOR};
use super::project::Project;
use super::source::{Mention, Place, Sources};
use super::{indent_snippet, Check, Section, CURRENT_VERSION};

/// The Cargo feature of the setup guide.
const DEV_FEATURE: &str = "dev-connector";

/// Which Tauri-side registration pattern the project uses for the connector
/// plugin. Decides which advice fits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SetupPattern {
    /// Recommended layout: an optional dependency that a Cargo feature turns
    /// on, and code that is only compiled with it. A plain `tauri build`
    /// leaves the connector out.
    FeatureGated,
    /// A plain dependency, registered in debug builds only. Release builds
    /// still compile it.
    Legacy,
    /// Parts of both patterns, a gate that nothing opens, or code that release
    /// builds may have, too: doctor cannot tell.
    Mixed,
    /// The plugin is not registered.
    None,
}

impl SetupPattern {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            SetupPattern::FeatureGated => "feature-gated",
            SetupPattern::Legacy => "legacy",
            SetupPattern::Mixed => "mixed",
            SetupPattern::None => "none",
        }
    }
}

pub(super) struct Setup<'a> {
    project: &'a Project,
    /// Empty if there is an `error`.
    krate: Crate,
    /// Why `Cargo.toml` cannot be read.
    error: Option<String>,
    sources: Sources,
    grants: Vec<Grant>,
    pub(super) pattern: SetupPattern,
    /// A build without features leaves the app's connector out.
    optional: bool,
    /// The features that `tauri dev` and `tauri build` turn on by themselves.
    plain: Vec<String>,
    /// They are enough for the app to have the connector, as things are or
    /// once the missing dependency is added as advised.
    in_plain: bool,
    /// Release builds register the connector, but only because of `default`.
    /// The advice is then to start the app with `feature` instead.
    by_default: bool,
    /// Cargo features a development build needs to register the connector and
    /// to know its permissions. `None`: no features achieve that.
    needed: Option<Vec<String>>,
    /// Those that are enough for the registration, which can be in a crate
    /// that the app uses. Tauri only knows the permissions of the app's own
    /// dependencies.
    code: Option<Vec<String>>,
    /// The app's feature for the connector: one that is there, else the one
    /// that the code waits for, else that of the setup guide. `None`: every
    /// build has the dependency, so that is what `debug_assertions` is for.
    feature: Option<String>,
    pub(super) launch: Launch,
}

impl<'a> Setup<'a> {
    pub(super) fn of(project: &'a Project) -> Self {
        let (krate, error) = match Crate::load(&project.app) {
            Ok(krate) => (krate, None),
            Err(error) => (Crate::default(), Some(error)),
        };
        let sources = Sources::of(&krate);

        let config = project.config.as_ref().unwrap_or(&Value::Null);
        let in_config = build_features(config);
        let plain = with_default(&in_config);
        let names = krate.feature_names();
        // The app's conditions, on the registration or on the calls of the
        // crate with it.
        let registrations = sources.registrations().iter();
        let callers = registrations.clone().flat_map(Place::all_callers);
        let own = registrations.chain(callers.map(|caller| &caller.place));
        let own = own.filter(|place| place.krate == krate.dir);
        let gates: Vec<&[Cfg]> = own.map(|place| &*place.gates).collect();
        let least = |works: &dyn Fn(&[String]) -> bool| least(&krate, &names, &gates, works);
        let works = |on: &[String]| develops(&krate, &sources, &with_default(on));
        let works_here = |on: &[String]| works(&[&in_config, on].concat());
        let asked = least(&works_here);
        let keep = asked.clone().unwrap_or_default();
        let asked = asked.or_else(|| {
            // Any others can only be needed together: ask what a script does.
            let script = Launch::find(project, &names, &[], works_here);
            script.is_script.then_some(script.features)
        });
        let needed = asked.map(|asked| fewest([&*in_config, &asked].concat(), &keep, works));
        let code = least(&|on| registers(&krate, &sources, on, compiled));

        let optional = krate.connector.is_some() && !krate.has_connector(&[]);
        let is_off = optional && !krate.has_connector(&plain);
        let by_default = released(&krate, &sources, true).is_some()
            && released(&krate, &sources, false).is_none();
        let feature = {
            // Of several, the one that the dependency waits for.
            let own = |features: Option<Vec<String>>| {
                let mut own = features.unwrap_or_default();
                own.retain(|name| !name.contains('/'));
                let has = |name: &String| krate.has_connector(slice::from_ref(name));
                let first = own.iter().position(has).unwrap_or(0);
                (!own.is_empty()).then(|| own.swap_remove(first))
            };
            let registers = |krate: &Crate| {
                let mut registrations = sources.registrations().iter();
                registrations.any(|found| found.krate == krate.dir)
            };
            let is_new = krate.connector.is_none() && !registers(&krate);
            // Its code needs the connector, which nothing turns on there.
            let is_idle =
                |helper: &Crate| code.is_none() && helper.is_optional() && registers(helper);
            own(least(&|on| develops(&krate, &sources, on)))
                .or_else(|| own(needed.clone().or(code.clone())))
                // The code gets its condition, not the app a second feature.
                .or_else(|| krate.own_feature())
                .or_else(|| match needed {
                    Some(_) => None,
                    None => waits_for(gates.iter().copied().flatten(), &names),
                })
                .or_else(|| own(least(&|on| krate.has_connector(on))))
                .or_else(|| {
                    let waits = is_off || is_new || by_default || krate.helpers().any(is_idle);
                    waits.then(|| DEV_FEATURE.into())
                })
        };
        let in_plain = match (&krate.connector, &feature) {
            (None, Some(feature)) => {
                let parts = krate.build(&plain, None);
                parts[&*krate.dir].features.contains(feature)
            }
            _ => !is_off,
        };

        // To start the app with, once the advice is followed.
        let wanted = needed.clone().unwrap_or(feature.iter().cloned().collect());
        let known = [&names[..], &wanted].concat();
        let launch = Launch::find(project, &known, &wanted, |features| match needed {
            Some(_) => {
                let features = [features, &plain].concat();
                develops(&krate, &sources, &features)
            }
            None => wanted.iter().all(|feature| features.contains(feature)),
        });
        let started = krate.build(&[&plain[..], &launch.features].concat(), None);
        // For features of other crates, doctor does not try to tell.
        let is_on = |place: &Place| {
            place.krate != krate.dir || compiled(&started, place, false) != Some(false)
        };
        let grants = grants(project, &sources, &krate.build_script, is_on);

        let mut setup = Self {
            project,
            krate,
            error,
            sources,
            grants,
            pattern: SetupPattern::None,
            optional,
            plain,
            in_plain,
            by_default,
            needed,
            code,
            feature,
            launch,
        };
        setup.pattern = setup.classify();
        setup
    }

    fn classify(&self) -> SetupPattern {
        if self.sources.registrations().is_empty() {
            SetupPattern::None
        } else if self.optional
            && self.needed.is_some()
            && self.krate.rejected.is_none()
            && self.stray_code().next().is_none()
        {
            SetupPattern::FeatureGated
        } else if !self.optional
            && self.needed.as_ref().is_some_and(Vec::is_empty)
            && released(&self.krate, &self.sources, true).is_none()
            && self
                .registered()
                .is_some_and(|found| self.is_debug_only(found))
        {
            SetupPattern::Legacy
        } else {
            SetupPattern::Mixed
        }
    }

    /// Whether `tauri dev` or `tauri build` runs this code when no features
    /// are asked for, and `without` this one.
    fn in_plain_builds(&self, place: &Place, without: Option<&str>) -> Option<bool> {
        let parts = self.krate.build(&self.plain, without);
        match [false, true].map(|release| runs(&parts, place, release)) {
            [Some(false), Some(false)] => Some(false),
            [Some(true), _] | [_, Some(true)] => Some(true),
            _ => None,
        }
    }

    /// Whether a build certainly has this code, but not the connector.
    fn is_stray(&self, place: &Place) -> bool {
        !self.in_plain && self.in_plain_builds(place, None) == Some(true)
    }

    /// Code of the app that such a build cannot compile.
    fn stray_code(&self) -> impl Iterator<Item = &Place> {
        let code = self.sources.calls.iter().chain(&self.sources.imports);
        let own = code.filter(|place| place.krate == self.krate.dir);
        own.filter(|place| self.is_stray(&place.as_compiled()))
    }

    pub(super) fn section(&self) -> Section {
        let mut checks = vec![self.dependency()];
        // Without the manifest, the rest would report problems that may not
        // be there.
        if self.error.is_none() {
            let helpers = self.krate.helpers();
            checks.extend(helpers.filter_map(|helper| self.rejected(helper)));
            checks.extend(self.feature());
            checks.push(self.registration());
            checks.push(self.permission());
            checks.extend(self.capability_loading());
            checks.extend(self.dev_command());
        }
        checks.push(snapdom(self.project));
        if self.pattern == SetupPattern::Legacy {
            // Non-blocking nudge.
            checks.push(Check::info(
                format!("Using legacy debug_assertions gate — consider migrating to --features {DEV_FEATURE}"),
                "release builds then no longer compile the plugin: `tauri-connector skills get setup` prints the steps",
            ));
        }
        Section {
            name: "Plugin Setup",
            checks,
        }
    }

    fn manifest_in(&self, dir: &Path) -> String {
        self.project.rel(&dir.join("Cargo.toml"))
    }

    /// Cargo builds nothing with such a manifest, whatever else is right.
    fn rejected(&self, krate: &Crate) -> Option<Check> {
        let problem = krate.rejected.clone()?;
        let label = format!("Cargo rejects {}", self.manifest_in(&krate.dir));
        Some(Check::fail(label, self.make_optional(krate)?).with_detail(problem))
    }

    fn make_optional(&self, krate: &Crate) -> Option<String> {
        let key = &krate.connector.as_ref()?.key;
        let manifest = self.manifest_in(&krate.dir);
        Some(format!("add `optional = true` to `{key}` in {manifest}"))
    }

    /// `Cargo.toml` must depend on `tauri-plugin-connector`.
    fn dependency(&self) -> Check {
        let manifest = self.manifest_in(&self.project.app);
        if let Some(error) = &self.error {
            return Check::fail(
                format!("Plugin setup not checked: {manifest} cannot be read"),
                format!("fix {manifest}, then run doctor again"),
            )
            .with_detail(error.trim_end());
        }
        if let Some(check) = self.rejected(&self.krate) {
            return check;
        }
        if let Some(connector) = &self.krate.connector {
            let gated = if self.optional {
                " (optional, feature-gated)"
            } else {
                ""
            };
            return Check::ok(format!(
                "Cargo dependency: {CONNECTOR} = {}{gated}",
                connector.source
            ))
            .with_detail(manifest);
        }
        let in_use = self.krate.connector_in_use();
        let snippet = match (&self.feature, in_use) {
            (Some(feature), in_use) => cargo_snippet(in_use, self.feature_line(feature)),
            (None, Some(entry)) => format!("[dependencies]\n{CONNECTOR} = {{ {entry} }}"),
            (None, None) => format!("[dependencies]\n{CONNECTOR} = \"{CURRENT_VERSION}\""),
        };
        let fix = format!(
            "write these lines into the tables of {manifest}, in place of any with the same name:\n{}",
            indent_snippet(&snippet)
        );
        if let Some(helper) = self.krate.holders().first() {
            return Check::fail(
                format!("`{CONNECTOR}` is not a dependency of the app itself"),
                fix,
            )
            .with_detail(format!(
                "{} has it, but Tauri only knows the permissions of the app's own dependencies. The lines name the same source as there: Cargo accepts only one",
                self.manifest_in(&helper.dir)
            ));
        }
        let check = Check::fail(format!("Cargo dependency `{CONNECTOR}` is missing"), fix);
        match &self.krate.problem {
            Some(problem) => check.with_detail(problem.clone()),
            None => check,
        }
    }

    /// An optional dependency or gated code needs a feature that turns it on.
    fn feature(&self) -> Option<Check> {
        let found = self.sources.registrations().first();
        let in_helper = found.is_some_and(|found| found.krate != self.krate.dir);
        match &self.needed {
            Some(needed) if self.optional => {
                let names = match needed.as_slice() {
                    [] => "default".to_string(),
                    names => names.join(" + "),
                };
                Some(
                    Check::ok(format!("[features] {names} activates {CONNECTOR}"))
                        .with_detail(self.manifest_in(&self.krate.dir)),
                )
            }
            Some(needed) if needed.is_empty() || in_helper => None,
            Some(_) => {
                let steps = list(&self.steps(self.feature.as_deref()?));
                Some(Check::info(
                    "The dependency is not optional",
                    format!("release builds compile the connector without using it. To leave it out:\n{steps}"),
                ))
            }
            // The missing dependency comes with its feature.
            None if self.krate.connector.is_none() && !(in_helper && self.code.is_none()) => None,
            None => {
                let check = match &self.feature {
                    Some(feature) => Check::fail(
                        format!(
                            "No Cargo feature turns on both `{CONNECTOR}` and its registration"
                        ),
                        format!(
                            "let one feature turn on both the dependency and the code:\n{}",
                            list(&self.steps(feature))
                        ),
                    ),
                    None => {
                        let fix = match self.code {
                            Some(_) => {
                                let parts = self.krate.build(&self.plain, None);
                                list(&self.call_steps(&parts, None))
                            }
                            None => indent_snippet(&register_snippet(None, &self.krate.ident())),
                        };
                        Check::fail(
                            "No development build registers the plugin",
                            format!("register it under another condition:\n{fix}"),
                        )
                    }
                };
                Some(match found.and_then(|found| self.conditions(found)) {
                    Some(conditions) => check.with_detail(conditions),
                    None => check,
                })
            }
        }
    }

    /// Under which conditions this registration runs, and where they are.
    fn conditions(&self, found: &Place) -> Option<String> {
        let text = |what: &str, place: &Place| {
            let file = self.project.rel(&place.file);
            format!("{file} {what} under {}", gates(place))
        };
        let own = (!found.gates.is_empty()).then(|| text("registers the plugin", found));
        let callers = found.all_callers().into_iter();
        let mut callers = callers.filter(|caller| !caller.place.gates.is_empty());
        let call = callers.next().map(|caller| {
            let what = format!("has `{}`", caller.code);
            text(&what, &caller.place)
        });
        let parts: Vec<String> = own.into_iter().chain(call).collect();
        (!parts.is_empty()).then(|| parts.join(", and "))
    }

    /// The line for `feature` in the app's `Cargo.toml`, unless it already
    /// turns on the dependency and what the registration needs.
    fn feature_line(&self, feature: &str) -> Option<String> {
        let asked = [&self.plain[..], &self.launch.features].concat();
        self.krate
            .feature_line(feature, &self.helper_features(), &asked)
    }

    /// What the registration needs of other crates' features.
    fn helper_features(&self) -> Vec<String> {
        let mut features = self.code.clone().unwrap_or_default();
        features.retain(|name| name.contains('/'));
        features
    }

    /// What is left to do for `feature` to turn on both the dependency and
    /// the code, and for other builds to do without either.
    fn steps(&self, feature: &str) -> Vec<String> {
        let mut steps = Vec::new();
        let mut add = |krate: &Crate, line: Option<String>| {
            steps.extend(self.make_optional(krate).filter(|_| !krate.is_optional()));
            steps.extend(line.map(|line| {
                format!(
                    "write this line under `[features]` in {}, in place of one with the same name:\n{}",
                    self.manifest_in(&krate.dir),
                    indent_snippet(&line)
                )
            }));
        };
        if self.krate.connector.is_some() {
            add(&self.krate, self.feature_line(feature));
        }
        if let Some((helper, _, feature)) = self.idle_helper() {
            add(helper, helper.feature_line(&feature, &[], &[]));
        }
        steps.extend(self.registration_steps(feature));
        if self.in_plain {
            // These builds lose the connector now.
            steps.extend(self.capability_steps(feature));
        }
        steps
    }

    /// The crate that the app uses with the registration, if no build has that
    /// code, and the feature that should turn it on there.
    fn idle_helper(&self) -> Option<(&Crate, &Place, String)> {
        let found = self.sources.registrations().first()?;
        let mut helpers = self.krate.helpers();
        let helper = helpers.find(|helper| self.code.is_none() && helper.dir == found.krate)?;
        let feature = helper
            .own_feature()
            .or_else(|| waits_for(found.gates.iter(), &helper.feature_names()))
            .unwrap_or_else(|| DEV_FEATURE.into());
        Some((helper, found, feature))
    }

    /// Whether builds without `feature` may still have this code.
    fn outlives(&self, place: &Place, feature: &str) -> bool {
        self.in_plain_builds(place, Some(feature)) != Some(false)
    }

    /// What is left to do in the code for `feature` to turn it on, and for
    /// builds without it to compile.
    fn registration_steps(&self, feature: &str) -> Vec<String> {
        let asked = [&[feature.to_string()], &*self.helper_features()].concat();
        let with = self.krate.build(&[&*self.plain, &asked].concat(), None);
        let without = self.krate.build(&self.plain, Some(feature));
        // As long as nothing works, the code can wait for something else.
        let lacks =
            |place: &Place| self.needed.is_none() && compiled(&with, place, false) == Some(false);
        let outlives = |place: &Place| self.outlives(&place.as_compiled(), feature);
        let mut steps = self.gate_steps(&self.krate, feature, &lacks, &outlives);
        if let Some((helper, _, feature)) = self.idle_helper() {
            let parts = helper.build(&with_default(slice::from_ref(&feature)), None);
            let lacks = |place: &Place| compiled(&parts, place, false) == Some(false);
            steps.extend(self.gate_steps(helper, &feature, &lacks, &|_| false));
        }
        for helper in self.krate.helpers() {
            // Other builds compile it without the connector.
            let part = |parts: &Parts| parts.get(&*helper.dir).map(|part| part.connector);
            if part(&without) == Some(false) && part(&with) == Some(true) {
                let on = &with[&*helper.dir].features;
                let mut names = helper.feature_names().into_iter();
                let turns_on = |name: &String| helper.has_connector(slice::from_ref(name));
                if let Some(own) = names.find(|name| on.contains(name) && turns_on(name)) {
                    steps.extend(self.gate_steps(helper, &own, &|_| false, &outlives));
                }
            }
        }
        if self.needed.is_none() {
            steps.extend(self.call_steps(&with, Some(feature)));
        }
        // Other builds do not have the crate at all, or register the connector
        // because of another feature.
        let is_lost = |of: &Path| with.contains_key(of) && !without.contains_key(of);
        let is_left = |found: &&Place| {
            has_connector(&without, found) && runs(&without, found, true) == Some(true)
        };
        let is_own = |mention: &&Mention| mention.place.krate == self.krate.dir;
        let mentions = self.sources.mentions.iter();
        let mentions = mentions.filter(|mention| is_lost(&mention.of));
        let left = self.sources.registrations().iter().filter(is_left);
        let left = left.flat_map(Place::all_callers).filter(is_own);
        for mention in mentions.chain(left).filter(|call| outlives(&call.place)) {
            let step = match is_own(&mention) {
                true => self.gate_mention(mention, Some(feature)),
                false => self.by_hand(&mention.code, &mention.place, feature),
            };
            if !steps.iter().any(|known| known.starts_with(&step)) {
                steps.push(step);
            }
        }
        steps
    }

    /// How to have the code of `krate` for the connector exactly in builds
    /// with `feature`, which is one of that crate.
    fn gate_steps(
        &self,
        krate: &Crate,
        feature: &str,
        lacks: &dyn Fn(&Place) -> bool,
        outlives: &dyn Fn(&Place) -> bool,
    ) -> Vec<String> {
        let is_here = |place: &&Place| place.krate == krate.dir;
        let mut registrations = self.sources.registrations().iter().filter(is_here);
        let is_wrong = registrations.any(|found| lacks(found) || outlives(found));
        let snippet = indent_snippet(&register_snippet(Some(feature), &krate.ident()));
        let register = format!("put the registration behind the feature:\n{snippet}");
        let imports = self.sources.imports.iter().filter(is_here);
        let imports = imports.filter_map(|import| {
            let gate = self.gate("use", import, Some(feature));
            if lacks(import) {
                Some(format!("{gate}, in place of its condition"))
            } else {
                outlives(import).then_some(gate)
            }
        });
        let register = is_wrong.then_some(register).into_iter();
        register.chain(imports).collect()
    }

    /// How to have the calls that lead to the registration in a development
    /// build with these `parts`.
    fn call_steps(&self, parts: &Parts, feature: Option<&str>) -> Vec<String> {
        let mut steps = Vec::new();
        for found in self.sources.registrations() {
            for call in found.all_callers() {
                let is_off = compiled(parts, &call.place, false) == Some(false);
                if !is_off || !parts.contains_key(&*call.of) {
                    continue;
                }
                let step = match feature.filter(|_| call.place.krate != self.krate.dir) {
                    Some(feature) => self.by_hand(&call.code, &call.place, feature),
                    None => {
                        let gate = self.gate_mention(call, feature);
                        format!("{gate}, in place of its condition")
                    }
                };
                if !steps.contains(&step) {
                    steps.push(step);
                }
            }
        }
        steps
    }

    fn capability_steps(&self, feature: &str) -> Vec<String> {
        let calls = self.grants.iter().flat_map(|grant| &grant.calls);
        let left = calls.filter(|call| self.outlives(call, feature));
        let gates = left.flat_map(|call| self.capability_gates(call, Some(feature)));
        let moves = self.grants.iter().find(|grant| grant.in_every_build);
        let moves = moves.map(|grant| self.move_permission(grant, feature));
        gates.chain(moves).collect()
    }

    /// How to add a capability only in builds with the connector. In another
    /// crate, that is up to the app's calls.
    fn capability_gates(&self, call: &Place, feature: Option<&str>) -> Vec<String> {
        const ADD: &str = "add_capability";
        let is_own = |place: &Place| place.krate == self.krate.dir;
        let Some(name) = feature.filter(|_| !is_own(call)) else {
            return vec![self.gate(ADD, call, feature)];
        };
        let callers = call.all_callers().into_iter();
        let left =
            callers.filter(|caller| is_own(&caller.place) && self.outlives(&caller.place, name));
        let gates: Vec<String> = left
            .map(|caller| self.gate_mention(caller, feature))
            .collect();
        match gates.is_empty() {
            true => vec![self.by_hand(ADD, call, name)],
            false => gates,
        }
    }

    /// What to do about the code of a crate that has features of its own.
    fn by_hand(&self, code: &str, place: &Place, feature: &str) -> String {
        let file = self.project.rel(&place.file);
        format!("let only the app's feature `{feature}` turn on the `{code}` in {file}")
    }

    /// How to have this code only in builds with `feature`, which is one of
    /// its crate, or without a feature in debug builds.
    fn gate(&self, code: &str, place: &Place, feature: Option<&str>) -> String {
        let file = self.project.rel(&place.file);
        let condition = condition(feature);
        format!("put `#[cfg({condition})]` above the `{code}` in {file}")
    }

    /// `gate()` for the use of another crate.
    fn gate_mention(&self, mention: &Mention, feature: Option<&str>) -> String {
        let gate = self.gate(&mention.code, &mention.place, feature);
        match mention.is_import() {
            true => format!("{gate} and above the code that needs it"),
            false => gate,
        }
    }

    /// The registration that a development build has, else the first one.
    fn registered(&self) -> Option<&Place> {
        let needed = self.needed.as_deref().unwrap_or_default();
        let parts = self.krate.build(&with_default(needed), None);
        let on = |found: &&Place| {
            has_connector(&parts, found) && runs(&parts, found, false) != Some(false)
        };
        let registrations = self.sources.registrations();
        registrations.iter().find(on).or(registrations.first())
    }

    /// Whether plain `tauri build` certainly does without this registration.
    fn is_debug_only(&self, found: &Place) -> bool {
        let parts = self.krate.build(&with_default(&[]), None);
        !has_connector(&parts, found) || runs(&parts, found, true) == Some(false)
    }

    /// The plugin must be registered in the code of a development build, and
    /// better not in a release build.
    fn registration(&self) -> Check {
        let label = |found: &Place| {
            let file = self.project.rel(&found.file);
            format!("Plugin registered in {file} ({})", gates(found))
        };
        let Some(found) = self.registered() else {
            let lib = self.project.app.join("src").join("lib.rs");
            let snippet = register_snippet(self.feature.as_deref(), &self.krate.ident());
            return Check::fail(
                "Plugin not registered",
                format!(
                    "register the plugin where the app builds `tauri::Builder`, usually in {}:\n{}",
                    self.project.rel(&lib),
                    indent_snippet(&snippet)
                ),
            );
        };
        if let Some(stray) = self.stray_code().next() {
            let mut registrations = self.sources.registrations().iter();
            let stray = registrations.find(|found| *found == stray);
            let feature = self.feature.as_deref().unwrap_or(DEV_FEATURE);
            return Check::warn(
                label(stray.unwrap_or(found)),
                format!(
                    "the dependency is optional, so builds without its feature do not compile this code:\n{}",
                    list(&self.registration_steps(feature))
                ),
            );
        }
        if let Some(found) = released(&self.krate, &self.sources, false) {
            // Without features, so the dependency is not optional there.
            let mut holders = self.krate.holders().into_iter();
            let holder = holders.find(|holder| holder.dir == found.krate);
            let ident = holder.unwrap_or(&self.krate).ident();
            return Check::warn(
                label(found),
                format!(
                    "release builds start the connector too. Put the registration behind a condition:\n{}",
                    indent_snippet(&register_snippet(None, &ident))
                ),
            );
        }
        if let Some(found) = released(&self.krate, &self.sources, true) {
            return Check::warn(label(found), self.out_of_default());
        }
        let check = Check::ok(label(found));
        match self.is_debug_only(found) {
            true => check,
            // An import alone, say, or a condition that the build script sets.
            false => {
                check.with_detail("doctor cannot tell whether release builds register the plugin")
            }
        }
    }

    /// How to keep the connector out of release builds that have it because of
    /// `default`.
    fn out_of_default(&self) -> String {
        let feature = self.feature.as_deref().unwrap_or(DEV_FEATURE);
        let manifest = self.manifest_in(&self.krate.dir);
        let others = self.krate.only_through(feature).into_iter();
        let others: Vec<String> = others.map(|name| format!("`{name}`")).collect();
        let entries = self.krate.default_entries(feature, &self.helper_features());
        let entries = entries.into_iter().map(|(entry, list)| {
            let step = format!("take `{entry}` out of `{list}` in {manifest}");
            match entry == feature && !others.is_empty() {
                true => format!("{step}, which also leaves out {}", others.join(", ")),
                false => step,
            }
        });
        let command = tauri_dev(self.project, &[feature.to_string()]);
        let start = format!("start the app with the feature:\n  $ {command}");
        let steps: Vec<String> = entries.chain(self.steps(feature)).chain([start]).collect();
        format!(
            "`default` turns the connector on, so release builds contain it. Leave it to a feature:\n{}",
            list(&steps)
        )
    }

    /// A capability must grant `connector:default`, but not to builds that do
    /// not have the connector.
    fn permission(&self) -> Check {
        let rel = |grant: &Grant| self.project.rel(&grant.file);
        let Some(grant) = self.grants.first() else {
            if let Some((file, error)) = broken_grant(&self.project.app) {
                return Check::fail(
                    format!("Capability file {} cannot be read", self.project.rel(&file)),
                    "correct the file; Tauri cannot read it either",
                )
                .with_detail(error);
            }
            let fix = match &self.feature {
                Some(feature) => format!("create {}", self.dev_capability(feature)),
                None => format!(
                    "add \"{PERMISSION}\" to the `permissions` of a capability in {}",
                    self.capabilities()
                ),
            };
            return Check::fail(format!("Permission `{PERMISSION}` missing"), fix)
                .with_detail("scripts and screenshots work without it, but the page cannot send console logs, IPC calls, events and picked elements to the plugin, so those stay empty");
        };
        let misplaced = self.grants.iter().find(|grant| grant.in_every_build);
        if let Some(grant) = misplaced.filter(|_| !self.in_plain) {
            let feature = self.feature.as_deref().unwrap_or(DEV_FEATURE);
            return Check::warn(
                format!(
                    "Permission \"{PERMISSION}\" in {} (expected under capabilities-dev/)",
                    rel(grant)
                ),
                self.move_permission(grant, feature),
            )
            .with_detail(format!(
                "every build loads it, so `tauri build` without the connector stops with: Permission {PERMISSION} not found"
            ));
        }
        let place = match grant.loader {
            Some(Loader::Generated) if grant.file.ends_with("build.rs") => "written by",
            _ => "in",
        };
        Check::ok(format!(
            "Permission \"{PERMISSION}\" {place} {}",
            rel(grant)
        ))
    }

    /// How to keep the permission of a capability that every build loads from
    /// those without the connector.
    fn move_permission(&self, grant: &Grant, feature: &str) -> String {
        let file = self.project.rel(&grant.file);
        let mut grants = self.grants.iter();
        match grants.find(|grant| grant.loader == Some(Loader::Code)) {
            Some(other) => format!(
                "remove the connector's permissions from {file}; {} already grants them at runtime",
                self.project.rel(&other.file)
            ),
            None => format!(
                "move the connector's permissions from {file} to {}",
                self.dev_capability(feature)
            ),
        }
    }

    /// The folder that every build reads.
    fn capabilities(&self) -> String {
        self.project.rel(&self.project.app.join("capabilities"))
    }

    /// Where the setup guide puts the capability, with its text and the code
    /// that loads it.
    fn dev_capability(&self, feature: &str) -> String {
        let dir = self.project.app.join("capabilities-dev");
        format!(
            "{}:\n{}\nand load that file in `setup(|app| {{ ... }})`:\n{}",
            self.project.rel(&dir.join(format!("{feature}.json"))),
            indent_snippet(&capability_snippet(feature)),
            indent_snippet(&add_capability_snippet(feature, None))
        )
    }

    /// The condition for code that `launch` has to compile: its script can
    /// turn on another feature than `feature`.
    fn started_feature(&self) -> Option<&String> {
        let started = [&self.plain[..], &self.launch.features].concat();
        let parts = self.krate.build(&started, None);
        let on = &parts[&*self.krate.dir].features;
        let own = self.feature.iter();
        let own = own.filter(|name| self.by_default || on.contains(*name));
        let others = self
            .launch
            .features
            .iter()
            .filter(|name| !self.in_plain && self.krate.has_connector(slice::from_ref(*name)));
        own.chain(others).next()
    }

    /// Something must load a capability file outside `capabilities/`, and only
    /// in builds with the connector.
    fn capability_loading(&self) -> Option<Check> {
        let grant = self.grants.first()?;
        let file = self.project.rel(&grant.file);
        let mut calls = self.grants.iter().flat_map(|grant| &grant.calls);
        let stray = calls.find(|call| self.is_stray(call));
        if let Some(call) = stray.filter(|_| grant.loader.is_some()) {
            let code = self.project.rel(&call.file);
            let check = Check::warn(
                format!("Capability added in {code} ({})", gates(call)),
                self.capability_gates(call, self.feature.as_deref())
                    .join("\n"),
            );
            return Some(check.with_detail(format!(
                "a build without the connector does not know {PERMISSION}, so the app stops there when it starts"
            )));
        }
        match &grant.loader {
            Some(Loader::Folder | Loader::Config) => None,
            Some(Loader::Generated) => Some(Check::ok("Capability written by build.rs")),
            Some(Loader::Pattern) => Some(Check::ok(format!(
                "Capability loaded by build.rs capabilities_path_pattern ({file})"
            ))),
            Some(Loader::Code) => Some(Check::ok(format!(
                "Capability loaded by the app's code ({file})"
            ))),
            None => {
                let label = format!("Capability in {file} is not loaded");
                if let Some(call) = grant.calls.first() {
                    let feature = self.started_feature().map(String::as_str);
                    let gate = self.gate("add_capability", call, feature);
                    let check = Check::warn(label, format!("{gate}, in place of its condition"));
                    return Some(check.with_detail(format!(
                        "{} adds it under {}, which is off in `{}`",
                        self.project.rel(&call.file),
                        gates(call),
                        self.launch.command
                    )));
                }
                let include = grant.file.strip_prefix(&self.project.app);
                let include = include.unwrap_or(&grant.file).display().to_string();
                let include = Some(include.replace('\\', "/"));
                let fix = match &self.feature {
                    Some(feature) => format!(
                        "load it in `setup(|app| {{ ... }})`:\n{}",
                        indent_snippet(&add_capability_snippet(feature, include))
                    ),
                    None => format!(
                        "move it to {}, which every build reads",
                        self.capabilities()
                    ),
                };
                Some(Check::warn(label, fix).with_detail(
                    "neither app.add_capability(...) nor capabilities_path_pattern in build.rs names it",
                ))
            }
        }
    }

    /// Something should start the app with the feature on.
    fn dev_command(&self) -> Option<Check> {
        let needed = self.needed.as_ref().filter(|needed| !needed.is_empty())?;
        let feature = needed.join(", ");
        let command = &self.launch.command;
        if develops(&self.krate, &self.sources, &self.plain) {
            let file = self.project.config_file.file_name().unwrap_or_default();
            return Some(
                Check::ok(format!(
                    "{} build.features enables connector feature ({feature})",
                    file.display()
                ))
                .with_detail("`tauri build` with this config contains the connector too"),
            );
        }
        if self.launch.is_script {
            return Some(
                Check::ok(format!(
                    "package.json dev script enables connector feature ({feature})"
                ))
                .with_detail(command.clone()),
            );
        }
        let script = indent_snippet(&script_snippet(needed));
        if self.launch.lacks_feature {
            return Some(Check::warn(
                "No dev script enables the connector's Cargo feature",
                format!("start the app with the feature:\n  $ {command}\nor with a script in package.json:\n{script}"),
            ));
        }
        Some(Check::info(
            "Start the app with the connector's Cargo feature",
            format!("$ {command}"),
        ))
    }
}

/// `@zumer/snapdom` renders screenshots where native capture cannot.
fn snapdom(project: &Project) -> Check {
    const NAME: &str = "@zumer/snapdom";
    for package in &project.packages {
        let file = project.rel(&package.dir.join("package.json"));
        match &package.json {
            Err(error) => {
                return Check::warn(
                    format!("{file} is not valid JSON"),
                    "fix the syntax error; no package manager can read the file",
                )
                .with_detail(error.clone())
            }
            Ok(json) if package_has_dep(json, NAME) => {
                return Check::ok(format!("Frontend dependency: {NAME}")).with_detail(file)
            }
            Ok(_) => {}
        }
    }
    Check::info(
        format!("Frontend dependency `{NAME}` is missing (optional)"),
        "native capture works without it; only screenshots with source \"dom_rendering\" and systems without native capture need it",
    )
}

fn package_has_dep(value: &Value, name: &str) -> bool {
    const KEYS: &[&str] = &[
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ];
    KEYS.iter().any(|key| {
        value
            .get(*key)
            .and_then(|v| v.as_object())
            .map(|obj| obj.contains_key(name))
            .unwrap_or(false)
    })
}

/// The crates in a build, by their folders.
type Parts<'a> = BTreeMap<&'a Path, Part>;

/// Whether a development build with `features` registers the connector, and the
/// app knows its permissions. Before any code registers it, only the latter.
fn develops(krate: &Crate, sources: &Sources, features: &[String]) -> bool {
    krate.has_connector(features)
        && (sources.registrations().is_empty() || registers(krate, sources, features, runs))
}

/// Whether a development build with `features` has a registration of the
/// connector, in the app or in a crate that it uses. `has` is `runs`, or
/// `compiled` to leave out how the crate is called.
fn registers(
    krate: &Crate,
    sources: &Sources,
    features: &[String],
    has: fn(&Parts, &Place, bool) -> Option<bool>,
) -> bool {
    let parts = krate.build(features, None);
    let mut registrations = sources.registrations().iter();
    registrations
        .any(|found| has_connector(&parts, found) && has(&parts, found, false) != Some(false))
}

/// Code that certainly registers the connector in plain `tauri build`, with the
/// default features on or off. An import alone does not tell.
fn released<'a>(krate: &Crate, sources: &'a Sources, default: bool) -> Option<&'a Place> {
    let features = if default {
        with_default(&[])
    } else {
        Vec::new()
    };
    let parts = krate.build(&features, None);
    let mut calls = sources.calls.iter();
    calls.find(|call| has_connector(&parts, call) && runs(&parts, call, true) == Some(true))
}

/// Whether the crate with this code has the connector in a build.
fn has_connector(parts: &Parts, place: &Place) -> bool {
    parts.get(&*place.krate).is_some_and(|part| part.connector)
}

/// Whether a build has this code. `None` if doctor cannot tell.
fn compiled(parts: &Parts, place: &Place, release: bool) -> Option<bool> {
    let Some(part) = parts.get(&*place.krate) else {
        return Some(false);
    };
    let features = &part.features;
    Cfg::all(&place.gates, &Build { features, release })
}

/// Whether a build has this code and what calls it, if it is not in the app.
fn runs(parts: &Parts, place: &Place, release: bool) -> Option<bool> {
    let own = compiled(parts, place, release);
    let Some(callers) = &place.callers else {
        return own;
    };
    let called = callers.iter().map(|caller| {
        let called = runs(parts, &caller.place, release);
        called.filter(|called| !(*called && caller.is_import()))
    });
    // Doctor does not know which of several calls it is.
    let mut called: Vec<Option<bool>> = called.collect();
    called.dedup();
    match (own, &*called) {
        (Some(false), _) | (_, [Some(false)]) => Some(false),
        (Some(true), [Some(true)]) => Some(true),
        _ => None,
    }
}

/// The features that satisfy `works`: none, one of `names` (the best first)
/// with what turns on its crate, or all that one registration waits for. If
/// any others are needed together, the feature of the code forgets the
/// dependency.
fn least(
    krate: &Crate,
    names: &[String],
    gates: &[&[Cfg]],
    works: &dyn Fn(&[String]) -> bool,
) -> Option<Vec<String>> {
    let none = std::iter::once(Vec::new());
    let one = names.iter().map(|name| krate.with_its_crate(name));
    let gates = gates.iter().map(|gates| {
        let features: BTreeSet<&str> = gates.iter().flat_map(Cfg::features).collect();
        features.into_iter().map(str::to_string).collect()
    });
    let exist = |features: &Vec<String>| features.iter().all(|name| names.contains(name));
    none.chain(one)
        .chain(gates.filter(exist))
        .find(|features| works(features))
}

/// `features` without those that `works` can do without, except for `keep`.
fn fewest(
    mut features: Vec<String>,
    keep: &[String],
    works: impl Fn(&[String]) -> bool,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    features.retain(|name| seen.insert(name.clone()));
    for name in seen.iter().filter(|name| !keep.contains(name)) {
        let mut rest = features.clone();
        rest.retain(|other| other != name);
        if works(&rest) {
            features = rest;
        }
    }
    features
}

/// The feature that code waits for: one that `Cargo.toml` lacks, else the
/// first.
fn waits_for<'a>(gates: impl Iterator<Item = &'a Cfg>, names: &[String]) -> Option<String> {
    let mut features = gates.flat_map(Cfg::features).map(str::to_string).peekable();
    let first = features.peek().cloned();
    features.find(|name| !names.contains(name)).or(first)
}

fn with_default(features: &[String]) -> Vec<String> {
    let mut features = features.to_vec();
    features.push("default".into());
    features
}

fn gates(place: &Place) -> String {
    const NONE: &str = "no cfg gate detected";
    const CALLED: &str = "called under ";
    let own = place.gates.iter().map(|gate| match gate {
        Cfg::AtRunTime(_) => format!("cfg!({gate})"),
        _ => format!("cfg({gate})"),
    });
    let mut all: Vec<String> = own.collect();
    let callers = place.callers.iter().flatten();
    let calls: BTreeSet<String> = callers.map(|caller| gates(&caller.place)).collect();
    if !calls.is_empty() && !calls.contains(NONE) {
        let calls = calls.iter().map(|call| call.trim_start_matches(CALLED));
        all.push(format!(
            "{CALLED}{}",
            calls.collect::<Vec<_>>().join(" or ")
        ));
    }
    if all.is_empty() {
        return NONE.to_string();
    }
    all.join(", ")
}

/// Steps with their snippets below them.
fn list(steps: &[String]) -> String {
    let steps = steps.iter();
    let steps = steps.map(|step| format!("- {}", step.replace('\n', "\n  ")));
    steps.collect::<Vec<_>>().join("\n")
}

// The snippets are those of skill/SETUP.md.

/// `in_use` is what an entry for the same connector says that is there already.
/// `feature` is the line of the feature that turns the dependency on, unless it
/// is there, too.
fn cargo_snippet(in_use: Option<String>, feature: Option<String>) -> String {
    let source = in_use.unwrap_or_else(|| format!("version = \"{CURRENT_VERSION}\""));
    let feature = feature.map(|line| format!("\n\n[features]\n{line}"));
    format!(
        r#"[dependencies]
{CONNECTOR} = {{ {source}, optional = true }}{}"#,
        feature.unwrap_or_default()
    )
}

/// Without a feature, a debug build has the connector.
fn condition(feature: Option<&str>) -> String {
    match feature {
        Some(feature) => format!("feature = \"{feature}\""),
        None => "debug_assertions".to_string(),
    }
}

/// `ident` is the crate's name in the code.
fn register_snippet(feature: Option<&str>, ident: &str) -> String {
    format!(
        r#"#[cfg({})]
let builder = builder.plugin({ident}::init());"#,
        condition(feature)
    )
}

/// `path` is relative to the app crate; the default is the guide's file.
fn add_capability_snippet(feature: &str, path: Option<String>) -> String {
    let path = path.unwrap_or_else(|| format!("capabilities-dev/{feature}.json"));
    format!(
        r#"#[cfg(feature = "{feature}")]
{{
    use tauri::Manager;
    app.add_capability(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/{path}"
    )))?;
}}"#
    )
}

fn capability_snippet(feature: &str) -> String {
    format!(
        r#"{{
  "$schema": "../gen/schemas/desktop-schema.json",
  "identifier": "{feature}",
  "description": "Development only: lets the page report to {CONNECTOR}",
  "windows": ["*"],
  "permissions": ["{PERMISSION}"]
}}"#
    )
}

fn script_snippet(features: &[String]) -> String {
    format!(
        r#""scripts": {{
  "tauri:dev": "tauri dev --features {}"
}}"#,
        features.join(",")
    )
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::super::mcp_config::mcp_json_snippet;
    use super::super::project::tests::{Files, Fixture};
    use super::super::Status;
    use super::*;

    struct Report {
        pattern: SetupPattern,
        command: String,
        checks: Vec<Check>,
    }

    impl Report {
        fn of(fixture: &Fixture, cwd: &str) -> Self {
            let project = fixture.locate(cwd).expect("the fixture has an app");
            let setup = Setup::of(&project);
            Self {
                pattern: setup.pattern,
                command: setup.launch.command.replace('\\', "/"),
                checks: setup.section().checks,
            }
        }

        fn labels(&self, wanted: impl Fn(Status) -> bool) -> Vec<String> {
            let checks = self.checks.iter().filter(|check| wanted(check.status));
            checks.map(|check| check.label.replace('\\', "/")).collect()
        }

        fn problems(&self) -> Vec<String> {
            self.labels(|status| matches!(status, Status::Warn | Status::Fail))
        }

        /// The repair for the check whose label contains `label`.
        fn fix(&self, label: &str) -> String {
            let mut checks = self.checks.iter();
            let label = label.replace('\\', "/");
            let check = checks.find(|check| check.label.replace('\\', "/").contains(&label));
            let fix = check.and_then(|check| check.fix.clone());
            fix.unwrap_or_else(|| panic!("no fix for {label:?}: {:?}", self.problems()))
        }

        /// The lines to paste for it.
        fn snippet(&self, label: &str) -> String {
            let fix = self.fix(label);
            let lines = fix.lines().filter_map(|line| line.strip_prefix("  "));
            lines.collect::<Vec<_>>().join("\n")
        }

        /// A project `name` that may be right, and doctor says no more.
        fn cannot_tell(&self, name: &str) {
            assert_eq!(self.problems(), [""; 0], "{name}");
            assert_eq!(self.pattern, SetupPattern::Mixed, "{name}");
            let mut checks = self.checks.iter();
            let check = checks.find(|check| check.label.starts_with("Plugin registered in"));
            let detail = check.and_then(|check| check.detail.as_deref());
            let sentence = "doctor cannot tell whether release builds register the plugin";
            assert_eq!(detail, Some(sentence), "{name}");
            let labels = self.labels(|_| true).join("\n");
            assert!(!labels.contains("legacy"), "{name}: {labels}");
        }
    }

    fn words(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    const CONF: &str = r#"{ "identifier": "com.example.app" }"#;
    const GRANT: &str = r#"{ "identifier": "dev", "permissions": ["connector:default"] }"#;
    const OPTIONAL: &str = r#"
[dependencies]
tauri-plugin-connector = { version = "0.17", optional = true }

[features]
dev-connector = ["dep:tauri-plugin-connector"]
"#;
    const PLAIN: &str = r#"
[dependencies]
tauri-plugin-connector = "0.17"
"#;
    const GATED: &str = r#"
fn run() {
    let builder = tauri::Builder::default();
    #[cfg(feature = "dev-connector")]
    let builder = builder.plugin(tauri_plugin_connector::init());
    builder.setup(|app| {
        #[cfg(feature = "dev-connector")]
        app.add_capability(include_str!("../capabilities-dev/dev-connector.json"))?;
        Ok(())
    })
}
"#;
    const DEBUG_ONLY: &str = r#"
fn run() {
    let mut builder = tauri::Builder::default();
    #[cfg(debug_assertions)]
    {
        builder = builder.plugin(tauri_plugin_connector::init());
    }
}
"#;
    const DEV_CAPABILITY: (&str, &str) = ("src-tauri/capabilities-dev/dev-connector.json", GRANT);

    /// A project with its app in `src-tauri`.
    fn app(name: &str, manifest: &str, code: &str, more: Files) -> Fixture {
        let mut files = vec![
            ("src-tauri/tauri.conf.json", CONF),
            ("src-tauri/Cargo.toml", manifest),
            ("src-tauri/src/lib.rs", code),
        ];
        files.extend(more);
        Fixture::new(name, &files)
    }

    /// The code blocks of the setup guide, by language.
    fn guide(language: &str) -> Vec<&'static str> {
        // Git can check the file out with other line ends.
        static GUIDE: LazyLock<String> =
            LazyLock::new(|| include_str!("../../skill/SETUP.md").replace("\r\n", "\n"));
        let blocks = GUIDE.split("\n```").skip(1).step_by(2);
        blocks
            .filter_map(|block| block.split_once('\n'))
            .filter(|(name, _)| *name == language)
            .map(|(_, code)| code)
            .collect()
    }

    #[test]
    fn a_project_set_up_by_the_guide_passes() {
        let json = guide("json");
        let block = |text: &str| {
            let mut blocks = json.iter().filter(|block| block.contains(text));
            *blocks
                .next()
                .unwrap_or_else(|| panic!("no block has {text}"))
        };
        let (capability, scripts) = (block("permissions"), block("scripts"));
        let fixture = app(
            "setup-guide",
            guide("toml")[0],
            guide("rust")[0],
            &[
                ("src-tauri/capabilities-dev/dev-connector.json", capability),
                ("package.json", scripts),
                ("bun.lock", ""),
            ],
        );
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        assert_eq!(report.pattern, SetupPattern::FeatureGated);
        assert_eq!(report.command, "bun run tauri:dev");
    }

    #[test]
    fn the_suggested_snippets_are_those_of_the_guide() {
        let json = guide("json").join("\n");
        let new = Report::of(&app("setup-snippets", "", "", &[]), "");
        for (snippet, guide) in [
            (new.snippet("Cargo dependency"), guide("toml")[0]),
            (new.snippet("Plugin not registered"), guide("rust")[0]),
            (add_capability_snippet(DEV_FEATURE, None), guide("rust")[0]),
            (capability_snippet(DEV_FEATURE), &json),
            (script_snippet(&[DEV_FEATURE.into()]), &json),
            (mcp_json_snippet(9556), &json),
        ] {
            assert!(words(guide).contains(&words(&snippet)), "{snippet}");
        }
    }

    #[test]
    fn common_layouts_that_work_have_no_warnings() {
        let dev_script = r#"{ "scripts": { "dev:app": "tauri dev --features dev-connector" } }"#;
        let forwards = r#"{ "scripts": {
            "tauri:dev": "tauri dev",
            "app": "npm run tauri:dev -- --features dev-connector"
        } }"#;
        let everything = r#"{ "scripts": { "app": "tauri dev --all-features" } }"#;
        let cases: &[(&str, &str, &str, Files, SetupPattern, &str)] = &[
            (
                "a script for a script",
                OPTIONAL,
                GATED,
                &[DEV_CAPABILITY, ("package.json", forwards)],
                SetupPattern::FeatureGated,
                "npm run app",
            ),
            (
                "every feature",
                OPTIONAL,
                GATED,
                &[DEV_CAPABILITY, ("package.json", everything)],
                SetupPattern::FeatureGated,
                "npm run app",
            ),
            (
                "a condition on two features",
                r#"
[dependencies]
tauri-plugin-connector = { version = "0.17", optional = true }
[features]
devtools = []
inspect = ["dep:tauri-plugin-connector"]
"#,
                r#"
#[cfg(all(feature = "devtools", feature = "inspect"))]
fn attach(b: B, app: &App) -> B {
    app.add_capability(include_str!("../capabilities-dev/dev-connector.json"));
    b.plugin(tauri_plugin_connector::init())
}
"#,
                &[DEV_CAPABILITY],
                SetupPattern::FeatureGated,
                "cargo tauri dev --features devtools,inspect",
            ),
            (
                "a condition at run time",
                PLAIN,
                "fn run(b: B) { if tauri::is_dev() { b.plugin(tauri_plugin_connector::init()); } }",
                &[("src-tauri/capabilities/default.json", GRANT)],
                SetupPattern::Legacy,
                "cargo tauri dev",
            ),
            (
                "without a frontend package",
                OPTIONAL,
                GATED,
                &[DEV_CAPABILITY],
                SetupPattern::FeatureGated,
                "cargo tauri dev --features dev-connector",
            ),
            (
                "for debug builds",
                PLAIN,
                DEBUG_ONLY,
                &[("src-tauri/capabilities/default.json", GRANT)],
                SetupPattern::Legacy,
                "cargo tauri dev",
            ),
            (
                "tables of their own, comments and a target",
                r#"
[target.'cfg(not(any(target_os = "android", target_os = "ios")))'.dependencies.tauri-plugin-connector]
version = "0.17" # tauri-plugin-connector = "0.9"
optional = true

[features] # generated
default = [
    "tray", # not the connector
]
tray = []
dev-connector = [
    # "tray",
    "dep:tauri-plugin-connector",
]
"#,
                GATED,
                &[DEV_CAPABILITY, ("package.json", dev_script)],
                SetupPattern::FeatureGated,
                "npm run dev:app",
            ),
            (
                "another name for the dependency and the feature",
                r#"
[dependencies]
inspector = { package = "tauri-plugin-connector", version = "0.17", optional = true }
[features]
tools = ["inspector"]
"#,
                r#"
#[cfg(feature = "tools")]
fn attach(b: B, app: &App) -> B {
    app.add_capability(include_str!("../capabilities-dev/dev-connector.json"));
    b.plugin(inspector::ConnectorBuilder::new().build())
}
"#,
                &[DEV_CAPABILITY],
                SetupPattern::FeatureGated,
                "cargo tauri dev --features tools",
            ),
            (
                "the feature that Cargo names after the dependency",
                r#"
[dependencies]
tauri-plugin-connector = { version = "0.17", optional = true }
[features]
dev-connector = ["tauri-plugin-connector/xcap"]
"#,
                r#"
#[cfg(feature = "tauri-plugin-connector")]
fn attach(b: B, app: &App) -> B {
    app.add_capability(include_str!("../capabilities-dev/dev-connector.json"));
    b.plugin(tauri_plugin_connector::init())
}
"#,
                &[DEV_CAPABILITY, ("package.json", dev_script)],
                SetupPattern::FeatureGated,
                "npm run dev:app",
            ),
            (
                "a module of its own",
                OPTIONAL,
                r#"
#[cfg(feature = "dev-connector")]
mod dev;
"#,
                &[
                    DEV_CAPABILITY,
                    (
                        "src-tauri/src/dev/mod.rs",
                        r#"
pub fn plugin() -> P { tauri_plugin_connector::init() }
pub fn allow(app: &App) { app.add_capability(include_str!("../../capabilities-dev/dev-connector.json")); }
"#,
                    ),
                ],
                SetupPattern::FeatureGated,
                "cargo tauri dev --features dev-connector",
            ),
            (
                "a build script that chooses the capabilities",
                OPTIONAL,
                r#"
#[cfg(all(debug_assertions, feature = "dev-connector"))]
fn attach(b: B) -> B { b.plugin(tauri_plugin_connector::init()) }
"#,
                &[
                    DEV_CAPABILITY,
                    (
                        "src-tauri/build.rs",
                        r#"
fn main() {
    let folder = if cfg!(feature = "dev-connector") { "./capabilities*/**/*" } else { "./capabilities/**/*" };
    try_build(Attributes::new().capabilities_path_pattern(folder)).unwrap();
}
"#,
                    ),
                ],
                SetupPattern::FeatureGated,
                "cargo tauri dev --features dev-connector",
            ),
            (
                "a build script that writes the capability",
                OPTIONAL,
                r#"
#[cfg(feature = "dev-connector")]
fn attach(b: B) -> B { b.plugin(tauri_plugin_connector::init()) }
"#,
                &[(
                    "src-tauri/build.rs",
                    r##"
fn main() {
    if cfg!(feature = "dev-connector") {
        write("capabilities/dev.json", r#"{ "identifier": "dev", "permissions": ["connector:default"] }"#);
    }
}
"##,
                )],
                SetupPattern::FeatureGated,
                "cargo tauri dev --features dev-connector",
            ),
        ];
        for (index, (layout, manifest, code, more, pattern, command)) in cases.iter().enumerate() {
            let fixture = app(&format!("setup-works-{index}"), manifest, code, more);
            for cwd in ["", "src-tauri"] {
                let report = Report::of(&fixture, cwd);
                assert_eq!(report.problems(), [""; 0], "{layout}, in {cwd:?}");
                assert_eq!(report.pattern, *pattern, "{layout}");
            }
            assert_eq!(Report::of(&fixture, "").command, *command, "{layout}");
        }
    }

    #[test]
    fn a_workspace_passes_from_every_folder() {
        let fixture = Fixture::new(
            "setup-workspace",
            &[
                (
                    "Cargo.toml",
                    r#"
[workspace]
members = ["apps/*/src-tauri", "crates/*"]
[workspace.dependencies]
tauri-plugin-connector = { version = "0.17", features = ["xcap"] }
devtools = { path = "crates/devtools" }
"#,
                ),
                ("pnpm-lock.yaml", ""),
                ("package.json", r#"{ "scripts": { "dev": "vite" } }"#),
                // The app has the dependency itself.
                ("apps/main/src-tauri/tauri.conf.json", CONF),
                (
                    "apps/main/src-tauri/Cargo.toml",
                    r#"
[dependencies]
tauri-plugin-connector = { workspace = true, optional = true }
[features]
dev-connector = ["dep:tauri-plugin-connector"]
"#,
                ),
                ("apps/main/src-tauri/src/lib.rs", GATED),
                (
                    "apps/main/src-tauri/capabilities-dev/dev-connector.json",
                    GRANT,
                ),
                (
                    "apps/main/package.json",
                    r#"{ "scripts": { "start": "tauri dev -f dev-connector" } }"#,
                ),
                // Here another crate registers the plugin.
                ("apps/side/src-tauri/tauri.conf.json", CONF),
                (
                    "apps/side/src-tauri/Cargo.toml",
                    r#"
[dependencies]
devtools = { workspace = true, optional = true }
tauri-plugin-connector = { workspace = true, optional = true }
[features]
inspect = ["dep:devtools", "dep:tauri-plugin-connector"]
"#,
                ),
                (
                    "apps/side/src-tauri/src/lib.rs",
                    "#[cfg(feature = \"inspect\")]\nfn run(app: App) { devtools::attach(app) }",
                ),
                (
                    "crates/devtools/Cargo.toml",
                    "[dependencies]\ntauri-plugin-connector.workspace = true",
                ),
                (
                    "crates/devtools/src/lib.rs",
                    r##"
pub fn attach(app: App) {
    app.plugin(tauri_plugin_connector::init());
    app.add_capability(r#"{ "identifier": "dev", "permissions": ["connector:default"] }"#);
}
"##,
                ),
            ],
        );
        for (cwd, command) in [
            ("", "cd apps/main && pnpm run start"),
            ("apps/main", "pnpm run start"),
            ("apps/side", "cargo tauri dev --features inspect"),
        ] {
            let report = Report::of(&fixture, cwd);
            assert_eq!(report.problems(), [""; 0], "{cwd:?}");
            assert_eq!(report.pattern, SetupPattern::FeatureGated, "{cwd:?}");
            assert_eq!(report.command, command, "{cwd:?}");
        }
    }

    /// An app that calls `devtools`, a crate beside it with its own
    /// `Cargo.toml` and the function `attach`.
    fn app_with_helper(name: &str, manifest: &str, helper: &str, attach: &str) -> Fixture {
        let code = "fn run(app: App) { devtools::attach(app) }";
        let more = [
            ("devtools/Cargo.toml", helper),
            ("devtools/src/lib.rs", attach),
        ];
        app(name, manifest, code, &more)
    }

    const ATTACH: &str = r##"
pub fn attach(app: App) {
    app.plugin(tauri_plugin_connector::init());
    app.add_capability(r#"{ "identifier": "dev", "permissions": ["connector:default"] }"#);
}
"##;
    const NOT_IN_THE_APP: &str = "`tauri-plugin-connector` is not a dependency of the app itself";
    const NO_FEATURE: &str =
        "No Cargo feature turns on both `tauri-plugin-connector` and its registration";
    const IN_EVERY_BUILD: &str = "Plugin registered in devtools/src/lib.rs (no cfg gate detected)";

    /// Tauri only knows the permissions of the app's own dependencies, so a
    /// crate that registers the plugin is not enough.
    #[test]
    fn an_app_whose_helper_crate_registers_the_plugin_needs_the_dependency_too() {
        let helper = "devtools = { path = \"../devtools\" }";
        let optional_helper = "devtools = { path = \"../devtools\", optional = true }\n\
             [features]\ninspect = [\"dep:devtools\"]";
        let plain = "[dependencies]\ntauri-plugin-connector = \"0.17\"";
        let optional =
            "[dependencies]\ntauri-plugin-connector = { version = \"0.17\", optional = true }";
        let gated = |feature: &str| format!("#[cfg(feature = \"{feature}\")]{ATTACH}");
        for (index, (manifest, krate, code, line, command)) in [
            // The whole crate is optional.
            (
                optional_helper.to_string(),
                plain.to_string(),
                ATTACH.to_string(),
                r#"inspect = ["dep:devtools", "dep:tauri-plugin-connector"]"#,
                "inspect",
            ),
            // The app's code for the crate waits for `inspect`, not for a
            // feature that turns on `devtools/connector`.
            (
                optional_helper.to_string(),
                format!("{optional}\n[features]\nconnector = [\"dep:tauri-plugin-connector\"]"),
                gated("connector"),
                r#"inspect = ["dep:devtools", "dep:tauri-plugin-connector", "devtools/connector"]"#,
                "inspect",
            ),
            // The app has a feature for the one of the crate.
            (
                format!("{helper}\n[features]\ninspect = [\"devtools/connector\"]"),
                format!("{optional}\n[features]\nconnector = [\"dep:tauri-plugin-connector\"]"),
                gated("connector"),
                r#"inspect = ["devtools/connector", "dep:tauri-plugin-connector"]"#,
                "inspect",
            ),
            // `tauri dev --features devtools/inspect` was enough so far.
            (
                helper.to_string(),
                format!("{plain}\n[features]\ninspect = []"),
                gated("inspect"),
                r#"dev-connector = ["dep:tauri-plugin-connector", "devtools/inspect"]"#,
                "dev-connector",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = format!("[dependencies]\n{manifest}");
            let fixture = app_with_helper(&format!("helper-{index}"), &manifest, &krate, &code);
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [NOT_IN_THE_APP], "{manifest}");
            let detail = report.checks[0].detail.as_deref().unwrap();
            assert!(
                detail.ends_with("as there: Cargo accepts only one"),
                "{detail}"
            );
            let lines = report.snippet(NOT_IN_THE_APP);
            assert!(lines.ends_with(line), "{lines}");
            fixture.write("src-tauri/Cargo.toml", &corrected(&manifest, &lines));
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [""; 0], "{manifest}");
            assert_eq!(report.pattern, SetupPattern::FeatureGated, "{manifest}");
            let start = format!("cargo tauri dev --features {command}");
            assert_eq!(report.command, start, "{manifest}");
        }

        // An app with everything it needs is started with both.
        let manifest = format!("{plain}\n{optional_helper}");
        let krate = format!("{plain}\n[features]\nremote = []");
        let fixture = app_with_helper("helper-both", &manifest, &krate, &gated("remote"));
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        let start = "cargo tauri dev --features inspect,devtools/remote";
        assert_eq!(report.command, start);

        // The crate has no feature for its code, or one with another name.
        let line = "connector = [\"dep:tauri-plugin-connector\"]";
        let right = format!("{optional}\n[features]\n{line}");
        let write_line = format!(
            "- write this line under `[features]` in devtools/Cargo.toml, in place of one with the same name:\n    {line}"
        );
        let make_optional =
            "- add `optional = true` to `tauri-plugin-connector` in devtools/Cargo.toml";
        let register =
            "- put the registration behind the feature:\n    #[cfg(feature = \"connector\")]\n    \
             let builder = builder.plugin(tauri_plugin_connector::init());";
        for (index, (krate, feature, steps)) in [
            (optional, "connector", write_line.clone()),
            (plain, "connector", format!("{make_optional}\n{write_line}")),
            (&*right, "Connector", register.to_string()),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("helper-line-{index}");
            let manifest = format!("[dependencies]\n{helper}");
            let fixture = app_with_helper(&name, &manifest, krate, &gated(feature));
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [NOT_IN_THE_APP, NO_FEATURE], "{steps}");
            let fix = report.fix(NO_FEATURE).replace('\\', "/");
            assert_eq!(fix.split_once('\n').unwrap().1, steps);
            let manifest = corrected(&manifest, &report.snippet(NOT_IN_THE_APP));
            fixture.write("src-tauri/Cargo.toml", &manifest);
            fixture.write("devtools/Cargo.toml", &right);
            fixture.write("devtools/src/lib.rs", &gated("connector"));
            // Now the app can turn it on.
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [NO_FEATURE], "{steps}");
            let line = format!("[features]\n{}", report.snippet(NO_FEATURE));
            fixture.write("src-tauri/Cargo.toml", &corrected(&manifest, &line));
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [""; 0], "{steps}");
            assert_eq!(report.command, "cargo tauri dev --features dev-connector");
        }
    }

    /// No build works before that is corrected, so nothing is fine.
    #[test]
    fn a_helper_crate_that_cargo_rejects_is_a_problem() {
        let manifest = |optional: bool, more: &str| {
            format!("[dependencies]\ntauri-plugin-connector = {{ version = \"0.17\", optional = {optional} }}\n{more}")
        };
        let app = "devtools = { path = \"../devtools\" }\n[features]\n\
                   dev-connector = [\"dep:tauri-plugin-connector\", \"devtools/connector\"]";
        let helper = "[features]\nconnector = [\"dep:tauri-plugin-connector\"]";
        let attach = format!("#[cfg(feature = \"connector\")]{ATTACH}");
        let fixture = app_with_helper(
            "helper-rejected",
            &manifest(true, app),
            &manifest(false, helper),
            &attach,
        );
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), ["Cargo rejects devtools/Cargo.toml"]);
        assert_eq!(
            report.fix("Cargo rejects").replace('\\', "/"),
            "add `optional = true` to `tauri-plugin-connector` in devtools/Cargo.toml"
        );
        fixture.write("devtools/Cargo.toml", &manifest(true, helper));
        assert_eq!(Report::of(&fixture, "").problems(), [""; 0]);
    }

    #[test]
    fn a_helper_crate_that_every_build_has_is_kept_out_of_release_builds() {
        let both = "[dependencies]\ndevtools = { path = \"../devtools\" }\ntauri-plugin-connector = \"0.17\"";
        let helper = "[dependencies]\ninspector = { package = \"tauri-plugin-connector\", version = \"0.17\" }";
        let attach = |gate: &str| {
            format!(
                "pub fn attach(b: B) -> B {{\n{gate}\nlet b = b.plugin(inspector::init());\nb }}"
            )
        };
        let fixture = app_with_helper("helper-plain", both, helper, &attach(""));
        fixture.write("src-tauri/capabilities/default.json", GRANT);
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [IN_EVERY_BUILD]);
        // Under the name that the crate has there.
        let snippet = report.snippet("Plugin registered");
        let (gate, code) = snippet.split_once('\n').unwrap();
        assert_eq!(gate, "#[cfg(debug_assertions)]");
        assert_eq!(code, "let builder = builder.plugin(inspector::init());");
        fixture.write("devtools/src/lib.rs", &attach(gate));
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        assert_eq!(report.pattern, SetupPattern::Legacy);

        // Without the dependency in the app, the permission stops every build.
        let only = "[dependencies]\ndevtools = { path = \"../devtools\" }";
        fixture.write("src-tauri/Cargo.toml", only);
        let place = "src-tauri/capabilities/default.json (expected under capabilities-dev/)";
        assert_eq!(
            Report::of(&fixture, "").problems(),
            [
                NOT_IN_THE_APP.to_string(),
                format!("Permission \"connector:default\" in {place}")
            ]
        );
    }

    const REGISTER: &str = "pub fn attach(b: B) -> B { b.plugin(tauri_plugin_connector::init()) }";

    /// The app's condition on the call of another crate is one of the
    /// registration in there.
    #[test]
    fn a_helper_crate_registers_the_plugin_where_the_app_calls_it() {
        let direct = "devtools = { path = \"../devtools\" }";
        let third = "tools = { path = \"../tools\" }";
        let call = "fn run(b: B) { GATE\nlet b = devtools::attach(b); }";
        let named = format!("[lib]\nname = \"dev_tools\"{PLAIN}");
        let inner = format!("{}{INNER}", REGISTER.replace("attach", "register"));
        let method = format!("pub struct Tools;\nimpl Tools {{ {REGISTER} }}");
        let nothing = ("notes.txt", "");
        for (index, (dependency, code, file)) in [
            (direct, call, nothing),
            (
                direct,
                "GATE\nmod tools;",
                (
                    "src-tauri/src/tools.rs",
                    "fn with(b: B) { devtools::attach(b) }",
                ),
            ),
            (
                direct,
                "GATE\nuse devtools::attach;\nfn run(b: B) { GATE\nlet b = attach(b); }",
                nothing,
            ),
            (
                direct,
                "use devtools::Attach;\nfn run(b: B) { GATE\nlet b = b.attach(); }",
                nothing,
            ),
            // Another function of the crate says nothing about this one.
            (
                direct,
                "fn run() { devtools::log() }\nGATE\nfn with(b: B) { devtools::attach(b) }",
                nothing,
            ),
            // All that a `use` brings in counts, but not the `use` itself.
            (
                direct,
                "use devtools::attach;\nfn run(b: B) { GATE\nlet b = attach(b); }",
                ("devtools/src/lib.rs", &inner),
            ),
            (
                direct,
                "use devtools::Settings;\nGATE\nfn run(b: B, s: Settings) { devtools::attach(b) }",
                ("devtools/src/lib.rs", &inner),
            ),
            (
                direct,
                "use devtools::Tools;\nfn run(b: B) { GATE\nlet b = Tools::attach(b); }",
                ("devtools/src/lib.rs", &method),
            ),
            (
                direct,
                "use devtools as dt;\nfn run(b: B) { GATE\nlet b = dt::attach(b); }",
                nothing,
            ),
            (
                direct,
                "use devtools::attach as start;\nfn run(b: B) { GATE\nlet b = start(b); }",
                nothing,
            ),
            // The crate has the whole app.
            (
                direct,
                "use devtools::run;\nfn main() { run() }",
                (
                    "devtools/src/lib.rs",
                    "pub fn run() { attach(Builder::new()).run() }\n\
                     fn attach(b: B) -> B { GATE\nlet b = b.plugin(tauri_plugin_connector::init()); b }",
                ),
            ),
            // The names that the crate has in the app's code.
            (
                direct,
                "fn run(b: B) { GATE\nlet b = dev_tools::attach(b); }",
                ("devtools/Cargo.toml", &named),
            ),
            (
                "tools = { package = \"devtools\", path = \"../devtools\" }",
                "fn run(b: B) { GATE\nlet b = tools::attach(b); }",
                ("devtools/Cargo.toml", &named),
            ),
            // A crate between the two, and the condition in either.
            (
                third,
                "fn run(b: B) { GATE\nlet b = tools::start(b); }",
                (
                    "tools/src/lib.rs",
                    "pub fn start(b: B) { devtools::attach(b) }",
                ),
            ),
            (
                third,
                "fn run(b: B) { tools::start(b) }",
                (
                    "tools/src/lib.rs",
                    "pub fn start(b: B) { GATE\nlet b = devtools::attach(b); }",
                ),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("helper-call-{index}");
            let fixture = app_with_helper(&name, &format!("{PLAIN}{dependency}"), PLAIN, REGISTER);
            fixture.write("src-tauri/capabilities/default.json", GRANT);
            fixture.write("tools/Cargo.toml", &format!("[dependencies]\n{direct}"));
            for (gate, expected, pattern) in [
                ("#[cfg(debug_assertions)]", None, SetupPattern::Legacy),
                ("", Some(IN_EVERY_BUILD), SetupPattern::Mixed),
            ] {
                fixture.write("src-tauri/src/lib.rs", &code.replace("GATE", gate));
                fixture.write(file.0, &file.1.replace("GATE", gate));
                let report = Report::of(&fixture, "");
                assert_eq!(report.problems(), Vec::from_iter(expected), "{gate} {code}");
                assert_eq!(report.pattern, pattern, "{gate} {code}");
            }
            // An import does not tell what the code does with it.
            fixture.write("src-tauri/src/lib.rs", "use devtools as other;");
            assert_eq!(Report::of(&fixture, "").problems(), [""; 0], "{code}");
        }
    }

    /// Calls the function with the registration.
    const INNER: &str = "\npub fn attach(b: B) -> B { register(b) }";

    #[test]
    fn doctor_says_when_it_cannot_tell_what_release_builds_do() {
        let inner = format!("{}{INNER}", REGISTER.replace("attach", "register"));
        let helper = format!("{PLAIN}devtools = {{ path = \"../devtools\" }}");
        let calls = "use devtools::*;\nfn run(b: B) { attach(b) }";
        for (index, (manifest, code, attach)) in [
            (&*helper, calls, &*inner),
            // The app's own module hands it on.
            (&helper, "mod tools;\nfn run(b: B) { tools::attach(b) }", REGISTER),
            // Either can be what leads to the registration.
            (
                &helper,
                "fn run() { devtools::log() }\n#[cfg(debug_assertions)]\nfn with(b: B) { devtools::attach(b) }",
                &inner,
            ),
            (
                PLAIN,
                "use tauri_plugin_connector as connector;\n#[cfg(debug_assertions)]\nfn attach(b: B) -> B { b.plugin(connector::init()) }",
                "",
            ),
            // The build script sets the condition.
            (
                PLAIN,
                "#[cfg(devtools)]\nfn attach(b: B) -> B { b.plugin(tauri_plugin_connector::init()) }",
                "",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let fixture = app_with_helper(&format!("unknown-{index}"), manifest, PLAIN, attach);
            fixture.write("src-tauri/capabilities/default.json", GRANT);
            fixture.write("src-tauri/src/lib.rs", code);
            fixture.write("src-tauri/src/tools.rs", "pub use devtools::attach;");
            Report::of(&fixture, "").cannot_tell(code);
            // They do not even have the plugin.
            if index == 4 {
                fixture.write("src-tauri/Cargo.toml", OPTIONAL);
                let report = Report::of(&fixture, "");
                assert_eq!(report.pattern, SetupPattern::FeatureGated);
                let mut details = report.checks.iter().flat_map(|check| &check.detail);
                assert!(!details.any(|detail| detail.contains("cannot tell")));
            }
        }
    }

    /// Cargo rejects that. On Windows, the main thread has 1 MB for its stack.
    #[test]
    fn crates_that_use_each_other_do_not_stop_doctor() {
        let uses = |name: &str| format!("{PLAIN}{name} = {{ path = \"../{name}\" }}");
        let fixture = app_with_helper("cycle", &uses("devtools"), &uses("tools"), REGISTER);
        let code = "pub fn start(b: B) { devtools::attach(b) }";
        fixture.write("tools/Cargo.toml", &uses("devtools"));
        fixture.write("tools/src/lib.rs", code);
        let code = format!("{REGISTER}\npub fn more(b: B) {{ tools::start(b) }}");
        fixture.write("devtools/src/lib.rs", &code);
        std::thread::scope(|scope| {
            let thread = std::thread::Builder::new().stack_size(1 << 20);
            let run = || Report::of(&fixture, "").labels(|_| true);
            let labels = thread.spawn_scoped(scope, run).unwrap().join().unwrap();
            assert!(!labels.is_empty());
        });
    }

    /// All functions of the 24 crates call the next of three layers, so 64,000
    /// ways lead to the registration.
    #[test]
    fn a_workspace_with_more_calls_than_doctor_follows_is_no_problem() {
        let crates = |layer: usize| match layer {
            3 => vec!["devtools".to_string()],
            _ => (0..8).map(|index| format!("c{layer}{index}")).collect(),
        };
        let uses = |layer: usize| -> String {
            let uses = crates(layer).into_iter();
            uses.map(|name| format!("{name} = {{ path = \"../{name}\" }}\n"))
                .collect()
        };
        let code = |layer: usize| {
            let calls = crates(layer).into_iter();
            let calls: String = calls.map(|name| format!("{name}::attach(b); ")).collect();
            let names = ["attach", "a", "b", "c", "d"];
            names
                .map(|name| format!("pub fn {name}(b: B) {{ {calls} }}\n"))
                .concat()
        };
        let manifest = format!("{PLAIN}{}", uses(0));
        let fixture = app_with_helper("many-calls", &manifest, PLAIN, REGISTER);
        fixture.write("src-tauri/capabilities/default.json", GRANT);
        fixture.write("src-tauri/src/lib.rs", &code(0));
        for layer in 0..3 {
            for name in crates(layer) {
                let manifest = format!("[dependencies]\n{}", uses(layer + 1));
                fixture.write(&format!("{name}/Cargo.toml"), &manifest);
                fixture.write(&format!("{name}/src/lib.rs"), &code(layer + 1));
            }
        }
        Report::of(&fixture, "").cannot_tell("24 crates");
    }

    /// An app that calls `devtools` where `condition` holds, and may use its
    /// permission with `feature`.
    fn calls_helper(condition: &str, feature: &str) -> String {
        format!(
            r#"
fn run(b: B) {{
    {condition}
    let b = devtools::attach(b);
    b.setup(|app| {{
        #[cfg(feature = "{feature}")]
        app.add_capability(include_str!("../capabilities-dev/dev-connector.json"))?;
        Ok(())
    }})
}}
"#
        )
    }

    /// The manifest of an app that uses `devtools`.
    fn with_helper(optional: [bool; 2], features: &str) -> String {
        let [connector, helper] = optional;
        format!(
            r#"
[dependencies]
tauri-plugin-connector = {{ version = "0.17", optional = {connector} }}
devtools = {{ path = "../devtools", optional = {helper} }}
[features]
{features}
"#
        )
    }

    #[test]
    fn a_call_of_a_helper_crate_waits_for_a_feature_of_the_app() {
        let guide = "dev-connector = [\"dep:tauri-plugin-connector\"]";
        let both = format!("{guide}\ninspect = []");
        let two = "dev-connector = [\"devtools\", \"dep:tauri-plugin-connector\"]\n\
                   devtools = [\"dep:devtools\"]";
        for (index, (optional, features, waits_for)) in [
            ([true, false], guide, "dev-connector"),
            ([false, false], "dev-connector = []", "dev-connector"),
            // Only one of the two turns on the call, too.
            ([true, true], two, "dev-connector"),
            ([true, false], guide, "dev_connector"),
            ([true, false], &both, "inspect"),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("helper-waits-{index}");
            let fixture = app_with_helper(&name, &with_helper(optional, features), PLAIN, ATTACH);
            fixture.write(DEV_CAPABILITY.0, GRANT);
            let gate = |feature: &str| format!("#[cfg(feature = \"{feature}\")]");
            let call = |feature: &str| calls_helper(&gate(feature), "dev-connector");
            fixture.write("src-tauri/src/lib.rs", &call(waits_for));
            if waits_for != "dev-connector" {
                let report = Report::of(&fixture, "");
                assert_eq!(report.problems()[0], NO_FEATURE, "{waits_for}");
                let mut details = report
                    .checks
                    .iter()
                    .filter_map(|check| check.detail.as_ref());
                let detail = format!(
                    "src-tauri/src/lib.rs has `devtools::attach` under cfg(feature = \"{waits_for}\")"
                );
                assert!(details.any(|found| found.replace('\\', "/") == detail));
                let fix = report.fix(NO_FEATURE).replace('\\', "/");
                let step = format!(
                    "- put `{}` above the `devtools::attach` in src-tauri/src/lib.rs, in place of its condition",
                    gate("dev-connector")
                );
                assert_eq!(fix.split_once('\n').unwrap().1, step, "{waits_for}");
                fixture.write("src-tauri/src/lib.rs", &call("dev-connector"));
            }
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [""; 0], "{features}");
            assert_eq!(report.command, "cargo tauri dev --features dev-connector");
            // Without the feature, nothing registers the plugin.
            fixture.write("package.json", r#"{ "scripts": { "app": "tauri dev" } }"#);
            let label = "No dev script enables the connector's Cargo feature";
            assert_eq!(Report::of(&fixture, "").problems(), [label], "{features}");
        }

        // For two of them, while no build has another call.
        let late = "pub fn late(b: B) { b.plugin(tauri_plugin_connector::init()) }";
        let helper = format!("{late}{ATTACH}");
        let fixture = app_with_helper(
            "helper-waits-both",
            &with_helper([true, false], &both),
            PLAIN,
            &helper,
        );
        fixture.write(DEV_CAPABILITY.0, GRANT);
        let condition = "all(feature = \"dev-connector\", feature = \"inspect\")";
        let code = calls_helper(&format!("#[cfg({condition})]"), "dev-connector");
        let other = "#[cfg(feature = \"late\")]\nfn more(b: B) { devtools::late(b) }";
        fixture.write("src-tauri/src/lib.rs", &format!("{code}{other}"));
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        let command = "cargo tauri dev --features dev-connector,inspect";
        assert_eq!(report.command, command);
        let label =
            format!("Plugin registered in devtools/src/lib.rs (called under cfg({condition}))");
        assert!(report
            .labels(|status| status == Status::Ok)
            .contains(&label));

        // For one that `Cargo.toml` lacks.
        fixture.write("src-tauri/Cargo.toml", &with_helper([true, false], ""));
        let code = calls_helper("#[cfg(feature = \"inspect\")]", "inspect");
        fixture.write("src-tauri/src/lib.rs", &code);
        let line = "inspect = [\"dep:tauri-plugin-connector\"]";
        assert!(Report::of(&fixture, "").fix(NO_FEATURE).ends_with(line));
    }

    /// Without the `use`, the call does not compile.
    #[test]
    fn a_call_gets_its_condition_together_with_its_import() {
        let features = "dev-connector = [\"dep:tauri-plugin-connector\"]\ninspect = []";
        let manifest = with_helper([true, false], features);
        let inner = format!("{ATTACH}{INNER}").replacen("attach", "register", 1);
        let method = format!("pub struct Tools;\nimpl Tools {{ {ATTACH} }}");
        let both = "`attach` and the `use devtools` in src-tauri/src/lib.rs";
        for (index, (name, call, helper, places)) in [
            ("attach", "attach", &inner, both.to_string()),
            (
                "Tools",
                "Tools::attach",
                &method,
                both.replace("attach", "Tools::attach"),
            ),
            // Doctor does not see which code that is.
            (
                "*",
                "attach",
                &inner,
                "`use devtools` in src-tauri/src/lib.rs and above the code that needs it".into(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let fixture = app_with_helper(&format!("import-{index}"), &manifest, PLAIN, helper);
            fixture.write(DEV_CAPABILITY.0, GRANT);
            let code = |feature: &str| {
                let gate = format!("#[cfg(feature = \"{feature}\")]");
                format!(
                    "{gate}\nuse devtools::{name};\nfn run(b: B) {{ {gate}\nlet b = {call}(b); }}"
                )
            };
            fixture.write("src-tauri/src/lib.rs", &code("inspect"));
            let fix = Report::of(&fixture, "").fix(NO_FEATURE).replace('\\', "/");
            let step = format!(
                "- put `#[cfg(feature = \"dev-connector\")]` above the {places}, in place of its condition"
            );
            assert_eq!(fix.split_once('\n').unwrap().1, step);
            fixture.write("src-tauri/src/lib.rs", &code("dev-connector"));
            let labels = Report::of(&fixture, "").problems();
            assert!(!labels.contains(&NO_FEATURE.to_string()), "{labels:?}");
        }
    }

    /// It has features of its own.
    #[test]
    fn a_crate_between_the_app_and_the_helper_does_not_get_a_feature_of_the_app() {
        let guide = "dev-connector = [\"dep:tauri-plugin-connector\"]";
        let plain = "devtools = { path = \"../devtools\" }";
        let optional = "devtools = { path = \"../devtools\", optional = true }\n\
                        [features]\nremote = [\"dep:devtools\"]";
        let gate = |feature: &str| {
            format!("- put `#[cfg(feature = \"{feature}\")]` above the `tools::start` in src-tauri/src/lib.rs")
        };
        let by_hand = |feature: &str| {
            format!("- let only the app's feature `{feature}` turn on the `devtools::attach` in tools/src/lib.rs")
        };
        for (index, (features, uses, [call, inner], label, step)) in [
            (
                guide,
                plain,
                ["", "#[cfg(feature = \"dev_tools\")]"],
                NO_FEATURE,
                by_hand("dev-connector"),
            ),
            // Builds without `inspect` have neither crate.
            (
                "default = [\"inspect\"]\ninspect = [\"dep:tools\", \"dep:tauri-plugin-connector\"]",
                plain,
                [""; 2],
                IN_EVERY_BUILD,
                gate("inspect"),
            ),
            // They have the one that cannot do without the other.
            (
                "default = [\"inspect\"]\ninspect = [\"tools/remote\", \"dep:tauri-plugin-connector\"]",
                optional,
                [""; 2],
                IN_EVERY_BUILD,
                by_hand("inspect"),
            ),
            // They have both.
            (
                &*format!("default = [\"ui\"]\nui = []\n{guide}"),
                plain,
                ["#[cfg(feature = \"ui\")]", ""],
                "Plugin registered in devtools/src/lib.rs (called under cfg(feature = \"ui\"))",
                gate("dev-connector"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("helper-between-{index}");
            let is_optional = features.contains("dep:tools");
            let manifest = with_helper([true, is_optional], features).replace("devtools", "tools");
            let fixture = app_with_helper(&name, &manifest, PLAIN, REGISTER);
            let code = format!("fn run(b: B) {{ {call}\nlet b = tools::start(b); }}");
            fixture.write("src-tauri/src/lib.rs", &code);
            fixture.write("tools/Cargo.toml", &format!("[dependencies]\n{uses}"));
            let code = format!("pub fn start(b: B) {{ {inner}\nlet b = devtools::attach(b); }}");
            fixture.write("tools/src/lib.rs", &code);
            let fix = Report::of(&fixture, "").fix(label).replace('\\', "/");
            let calls: Vec<&str> = fix.lines().filter(|line| line.contains("::")).collect();
            assert_eq!(calls, [step], "{features}");
        }
    }

    #[test]
    fn a_call_of_a_helper_crate_in_release_builds_only_is_reported() {
        let manifest = with_helper([false, false], "");
        let fixture = app_with_helper("helper-release", &manifest, PLAIN, REGISTER);
        fixture.write("src-tauri/capabilities/default.json", GRANT);
        let code = "fn run(b: B) { #[cfg(not(debug_assertions))]\nlet b = devtools::attach(b); }";
        fixture.write("src-tauri/src/lib.rs", code);
        let report = Report::of(&fixture, "");
        let label = "No development build registers the plugin";
        let registered =
            "Plugin registered in devtools/src/lib.rs (called under cfg(not(debug_assertions)))";
        assert_eq!(report.problems(), [label, registered]);
        assert_eq!(
            report.fix(label).replace('\\', "/"),
            "register it under another condition:\n- put `#[cfg(debug_assertions)]` above the \
             `devtools::attach` in src-tauri/src/lib.rs, in place of its condition"
        );
        // The app's own code comes before what it does not call.
        fixture.write("src-tauri/src/lib.rs", DEBUG_ONLY);
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        let label = "Plugin registered in src-tauri/src/lib.rs (cfg(debug_assertions))";
        let labels = report.labels(|status| status == Status::Ok);
        assert!(labels.contains(&label.to_string()), "{labels:?}");
    }

    /// Before that, the app cannot turn the code on, whatever its own code
    /// waits for.
    #[test]
    fn a_helper_crate_gets_the_feature_that_its_code_waits_for() {
        let attach = format!("#[cfg(feature = \"connector\")]\n{REGISTER}");
        let helper = OPTIONAL.split("[features]").next().unwrap();
        let line = "write this line under `[features]` in";
        let instead = "in place of one with the same name:\n   ";
        let inner = format!(
            "- {line} devtools/Cargo.toml, {instead} connector = [\"dep:tauri-plugin-connector\"]"
        );
        let outer = format!(
            "- add `optional = true` to `tauri-plugin-connector` in src-tauri/Cargo.toml\n\
             - {line} src-tauri/Cargo.toml, {instead} dev-connector = [\"dep:tauri-plugin-connector\"]\n"
        );
        for (index, (optional, features, call, steps)) in [
            ([false, false], "", "", outer + &inner),
            (
                [true, true],
                "devtools = [\"dep:devtools\"]\ndev-connector = [\"dep:tauri-plugin-connector\"]",
                "#[cfg(feature = \"devtools\")]",
                inner.clone(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("helper-lacks-{index}");
            let fixture = app_with_helper(&name, &with_helper(optional, features), helper, &attach);
            fixture.write("src-tauri/src/lib.rs", &calls_helper(call, "dev-connector"));
            fixture.write(DEV_CAPABILITY.0, GRANT);
            let fix = Report::of(&fixture, "").fix(NO_FEATURE).replace('\\', "/");
            let (_, found) = fix.split_once('\n').unwrap();
            assert!(found.starts_with(&steps), "{found}");
            assert!(!found.contains("devtools::attach"), "{found}");
        }
    }

    /// Then builds without the feature must do without the crate's code or the
    /// app's call.
    #[test]
    fn a_helper_crate_that_is_on_by_default_is_left_to_a_feature() {
        let guide = "dev-connector = [\"dep:tauri-plugin-connector\"]";
        let inner = OPTIONAL.replace("dev-connector", "connector");
        let take = |feature: &str| {
            format!("- take `{feature}` out of `default` in src-tauri/Cargo.toml\n")
        };
        let gate = |feature: &str, call: &str| {
            format!("- put `#[cfg(feature = \"{feature}\")]` above the `devtools::{call}` in src-tauri/src/lib.rs\n")
        };
        let register = "- put the registration behind the feature:\n    \
                        #[cfg(feature = \"connector\")]\n    \
                        let builder = builder.plugin(tauri_plugin_connector::init());\n";
        for (index, (is_optional, features, helper, attach, call, feature, steps)) in [
            (
                false,
                "default = [\"dev-connector\"]\n\
                 dev-connector = [\"dep:tauri-plugin-connector\", \"devtools/connector\"]",
                &*inner,
                REGISTER,
                "",
                "dev-connector",
                take("dev-connector") + register,
            ),
            (
                true,
                "default = [\"inspect\"]\n\
                 inspect = [\"dep:devtools\", \"dep:tauri-plugin-connector\"]",
                PLAIN,
                REGISTER,
                "#[cfg(feature = \"inspect\")]\ndevtools::start();\ndevtools::log(1);\ndevtools::log(2);",
                "inspect",
                take("inspect") + &gate("inspect", "log") + &gate("inspect", "attach"),
            ),
            // Another default feature turns on the call.
            (
                false,
                &*format!("default = [\"ui\"]\nui = []\n{guide}"),
                PLAIN,
                REGISTER,
                "#[cfg(feature = \"ui\")]",
                "dev-connector",
                gate("dev-connector", "attach"),
            ),
            // `tauri dev` would still add the capability.
            (
                false,
                &*format!("default = [\"dev-connector\"]\n{guide}"),
                PLAIN,
                ATTACH,
                "#[cfg(feature = \"dev-connector\")]\nlet b = devtools::attach(b);\n\
                 #[cfg(any(debug_assertions, feature = \"dev-connector\"))]",
                "dev-connector",
                take("dev-connector") + &gate("dev-connector", "attach"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("helper-default-{index}");
            let manifest = with_helper([true, is_optional], features);
            let fixture = app_with_helper(&name, &manifest, helper, attach);
            fixture.write("src-tauri/src/lib.rs", &calls_helper(call, feature));
            fixture.write(DEV_CAPABILITY.0, GRANT);
            let fix = Report::of(&fixture, "").fix("Plugin registered in devtools");
            let fix = fix.replace('\\', "/");
            let (_, found) = fix.split_once('\n').unwrap();
            let start = format!(
                "- start the app with the feature:\n    $ cargo tauri dev --features {feature}"
            );
            assert_eq!(found, steps + &start, "{features}");
        }
    }

    /// Cargo accepts only one source of the connector.
    #[test]
    fn a_missing_dependency_is_suggested_from_where_it_is_in_use() {
        let vendored = "tauri-plugin-connector = { path = \"../vendor/connector\" }";
        let vendor = ("vendor/connector/Cargo.toml", "");
        let manifest = "[dependencies]\ndevtools = { path = \"../devtools\" }";
        let helper = format!("[dependencies]\n{vendored}");
        let fixture = app_with_helper("helper-source", manifest, &helper, ATTACH);
        fixture.write(vendor.0, vendor.1);
        let lines = Report::of(&fixture, "").snippet(NOT_IN_THE_APP);
        let line = vendored.replace(" }", ", optional = true }");
        assert_eq!(lines.lines().nth(1), Some(&*line));

        let manifest = format!("[dev-dependencies]\n{vendored}");
        let fixture = app("setup-source", &manifest, DEBUG_ONLY, &[vendor]);
        let lines = Report::of(&fixture, "").snippet("Cargo dependency");
        assert_eq!(lines, format!("[dependencies]\n{vendored}"));
    }

    #[test]
    fn an_app_in_another_folder_with_toml_files_passes() {
        let fixture = Fixture::new(
            "setup-toml",
            &[
                ("native/Tauri.toml", "identifier = \"com.example.app\""),
                ("native/Cargo.toml", PLAIN),
                ("native/src/main.rs", DEBUG_ONLY),
                (
                    "native/capabilities/dev/tools.toml",
                    "identifier = \"dev\"\npermissions = [\"connector:default\"]",
                ),
            ],
        );
        for (cwd, command) in [
            ("", "cd native && cargo tauri dev"),
            ("native", "cargo tauri dev"),
        ] {
            let report = Report::of(&fixture, cwd);
            assert_eq!(report.problems(), [""; 0], "{cwd:?}");
            assert_eq!(report.pattern, SetupPattern::Legacy, "{cwd:?}");
            assert_eq!(report.command, command, "{cwd:?}");
        }
    }

    #[test]
    fn features_named_in_the_config_count() {
        let fixture = Fixture::new(
            "setup-config",
            &[
                (
                    "src-tauri/tauri.conf.json5",
                    "{ identifier: 'com.example.app', /* on */ build: { features: ['dev-connector'] }, }",
                ),
                ("src-tauri/Cargo.toml", OPTIONAL),
                ("src-tauri/src/lib.rs", GATED),
                DEV_CAPABILITY,
                ("package.json", r#"{ "scripts": { "app": "tauri dev" } }"#),
            ],
        );
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        assert_eq!(report.command, "npm run app");
        let enabled = "tauri.conf.json5 build.features enables connector feature (dev-connector)";
        assert!(report
            .labels(|status| status == Status::Ok)
            .contains(&enabled.to_string()));

        // One of them turns the code off, so no build has it.
        let conf = r#"{ "identifier": "a.b", "build": { "features": ["production"] } }"#;
        fixture.write("src-tauri/tauri.conf.json5", conf);
        let manifest = format!("{OPTIONAL}\nproduction = []");
        fixture.write("src-tauri/Cargo.toml", &manifest);
        let code = GATED.replace(
            "feature = \"dev-connector\"",
            "not(feature = \"production\")",
        );
        fixture.write("src-tauri/src/lib.rs", &code);
        assert_eq!(Report::of(&fixture, "").problems()[0], NO_FEATURE);
    }

    /// One turns on the dependency, another the code, and the project asks for
    /// both.
    #[test]
    fn features_that_work_together_are_no_problem() {
        let connector = "[\"dep:tauri-plugin-connector\"]";
        for (index, (features, code, config, asked)) in [
            // The one that Cargo names after the dependency.
            (
                "dev-connector = []",
                "dev-connector",
                None,
                "dev-connector,tauri-plugin-connector",
            ),
            (
                &*format!("devtools = []\ninspector = {connector}"),
                "devtools",
                None,
                "devtools,inspector",
            ),
            (
                &*format!("dev-connector = {connector}\ninspect = []"),
                "inspect",
                Some("dev-connector"),
                "inspect",
            ),
            (
                "dev-connector = []",
                "dev-connector",
                Some("tauri-plugin-connector"),
                "dev-connector",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let code = GATED.replace("= \"dev-connector\"", &format!("= \"{code}\""));
            let script = |command: &str| format!(r#"{{ "scripts": {{ "app": "{command}" }} }}"#);
            let asks = script(&format!("tauri dev --features {asked}"));
            let files = [DEV_CAPABILITY, ("package.json", &*asks)];
            let manifest = with_helper([true, false], &format!("ui = []\n{features}"));
            let fixture = app(&format!("setup-together-{index}"), &manifest, &code, &files);
            // `ui` has nothing to do with the connector.
            let on: Vec<&str> = ["ui"].into_iter().chain(config).collect();
            let conf = serde_json::json!({
                "identifier": "com.example.app",
                "build": { "features": on }
            });
            fixture.write("src-tauri/tauri.conf.json", &conf.to_string());
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [""; 0], "{features}");
            assert_eq!(report.pattern, SetupPattern::FeatureGated, "{features}");
            let needed: Vec<&str> = config.into_iter().chain(asked.split(',')).collect();
            let label = format!(
                "package.json dev script enables connector feature ({})",
                needed.join(", ")
            );
            let labels = report.labels(|status| status == Status::Ok);
            assert!(labels.contains(&label), "{labels:?}");
            // Unless nothing asks for both.
            fixture.write("package.json", &script("tauri dev"));
            let label = match config {
                Some(_) => "No dev script enables the connector's Cargo feature",
                None => NO_FEATURE,
            };
            assert_eq!(Report::of(&fixture, "").problems()[0], label, "{features}");
        }
    }

    /// `dep:` would take away the one that Cargo names after the dependency.
    #[test]
    fn a_feature_that_the_project_asks_for_is_kept() {
        let conf =
            r#"{ "identifier": "a.b", "build": { "features": ["tauri-plugin-connector"] } }"#;
        let command = "tauri dev --features dev-connector,tauri-plugin-connector";
        let script = format!(r#"{{ "scripts": {{ "app": "{command}" }} }}"#);
        for (index, file) in [
            ("src-tauri/tauri.conf.json", conf),
            ("package.json", &*script),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("setup-asked-{index}");
            let manifest = OPTIONAL.split("[features]").next().unwrap();
            let fixture = app(&name, manifest, GATED, &[DEV_CAPABILITY, file]);
            let line = r#"dev-connector = ["tauri-plugin-connector"]"#;
            assert!(Report::of(&fixture, "").fix(NO_FEATURE).ends_with(line));
        }
    }

    #[test]
    fn an_app_without_the_connector_is_led_through_the_guide() {
        let fixture = app(
            "setup-none",
            "[dependencies]\ntauri = \"2\"",
            "fn run() {}",
            &[],
        );
        let report = Report::of(&fixture, "");
        assert_eq!(report.pattern, SetupPattern::None);
        assert_eq!(
            report.problems(),
            [
                "Cargo dependency `tauri-plugin-connector` is missing",
                "Plugin not registered",
                "Permission `connector:default` missing",
            ]
        );
        // Following the three steps leads to a project that passes.
        let permission = report.snippet("Permission");
        let (capability, load) = permission.split_once("\n}\n").unwrap();
        fixture.write("src-tauri/Cargo.toml", &report.snippet("Cargo dependency"));
        fixture.write(
            "src-tauri/src/lib.rs",
            &format!(
                "fn run() {{ let builder = new();\n{}\nbuilder.setup(|app| {{ {load} }}) }}",
                report.snippet("Plugin not registered")
            ),
        );
        fixture.write(DEV_CAPABILITY.0, &format!("{capability}\n}}"));
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        assert_eq!(report.pattern, SetupPattern::FeatureGated);
    }

    /// `manifest` with `lines` in place of those with the same name.
    fn corrected(manifest: &str, lines: &str) -> String {
        let mut manifest: toml::Table = manifest.parse().unwrap();
        for (name, lines) in lines.parse::<toml::Table>().unwrap() {
            let table = manifest.entry(name).or_insert(toml::Table::new().into());
            let lines = lines.as_table().unwrap().clone();
            table.as_table_mut().unwrap().extend(lines);
        }
        manifest.to_string()
    }

    #[test]
    fn the_suggested_lines_fit_into_the_manifest() {
        let elsewhere = if cfg!(windows) { "unix" } else { "windows" };
        let feature = "[features]\ndev-connector = [\"dep:tauri-plugin-connector\"]";
        let connector = "tauri-plugin-connector = { version = \"0.17\", optional = true }";
        let missing = "Cargo dependency `tauri-plugin-connector` is missing";
        for (index, (manifest, label)) in [
            (
                format!("[target.'cfg({elsewhere})'.dependencies]\n{connector}\n{feature}"),
                missing,
            ),
            (
                format!("[workspace]\n[dependencies]\ntauri-plugin-connector = {{ workspace = true, optional = true }}\n{feature}"),
                missing,
            ),
            (
                "[dependencies]\ntauri = \"2\"\n[features]\ndefault = [\"ui\"]\nui = []\ndev-connector = [\"ui\"]".into(),
                missing,
            ),
            // The code waits for the feature, but the feature forgets the
            // dependency.
            (
                format!("[dependencies]\n{connector}\n[features]\nui = []\ndev-connector = [\"ui\"]"),
                NO_FEATURE,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let script = r#"{ "scripts": { "app": "tauri dev --features dev-connector" } }"#;
            let files = [DEV_CAPABILITY, ("package.json", script)];
            let fixture = app(&format!("setup-lines-{index}"), &manifest, GATED, &files);
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [label], "{manifest}");
            let mut lines = report.snippet(label);
            if label == NO_FEATURE {
                lines.insert_str(0, "[features]\n");
            }
            let manifest = corrected(&manifest, &lines);
            fixture.write("src-tauri/Cargo.toml", &manifest);
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [""; 0], "{manifest}");
            assert_eq!(report.pattern, SetupPattern::FeatureGated, "{manifest}");
        }
    }

    #[test]
    fn a_gate_for_a_plain_dependency_keeps_the_connector_in_debug_builds() {
        let code = |gate: &str| {
            format!("fn run(b: B) {{\n{gate}\nlet b = b.plugin(tauri_plugin_connector::init()); }}")
        };
        let files = [("src-tauri/capabilities/default.json", GRANT)];
        let fixture = app("setup-ungated", PLAIN, &code(""), &files);
        let snippet = Report::of(&fixture, "").snippet("Plugin registered");
        let gate = snippet.lines().next().unwrap();
        assert_eq!(gate, "#[cfg(debug_assertions)]");
        fixture.write("src-tauri/src/lib.rs", &code(gate));
        let report = Report::of(&fixture, "");
        assert_eq!(report.problems(), [""; 0]);
        assert_eq!(report.pattern, SetupPattern::Legacy);

        // The same for an app that has only the dependency so far.
        let fixture = app("setup-unregistered", PLAIN, "fn run() {}", &[]);
        let report = Report::of(&fixture, "");
        let snippet = report.snippet("Plugin not registered");
        assert!(snippet.starts_with("#[cfg(debug_assertions)]"), "{snippet}");
        let fix = report.fix("Permission").replace('\\', "/");
        assert!(
            fix.ends_with("a capability in src-tauri/capabilities"),
            "{fix}"
        );
    }

    #[test]
    fn a_connector_that_is_on_by_default_is_left_to_a_feature() {
        let ungated = GATED.replace("#[cfg(feature = \"dev-connector\")]", "");
        let behind = |condition: &str| GATED.replace("feature = \"dev-connector\"", condition);
        let (tools, desktop) = (
            behind("feature = \"tools\""),
            behind("feature = \"desktop\""),
        );
        let both = behind("all(feature = \"inspect\", feature = \"tools\")");
        for (index, (features, optional, code, steps)) in [
            (
                "default = [\"dev-connector\"]\ndev-connector = [\"dep:tauri-plugin-connector\"]",
                true,
                GATED,
                "- take `dev-connector` out of `default` in src-tauri/Cargo.toml\n\
                 - start the app with the feature:\n    $ cargo tauri dev --features dev-connector",
            ),
            (
                "default = [\"ui\", \"tools\"]\nui = []\ntools = [\"tauri-plugin-connector\"]",
                true,
                &*ungated,
                "- take `tools` out of `default` in src-tauri/Cargo.toml\n\
                 - put the registration behind the feature:\n    #[cfg(feature = \"tools\")]\n    \
                 let builder = builder.plugin(tauri_plugin_connector::init());\n\
                 - put `#[cfg(feature = \"tools\")]` above the `add_capability` in src-tauri/src/lib.rs\n\
                 - start the app with the feature:\n    $ cargo tauri dev --features tools",
            ),
            // Release builds keep what else is in the list.
            (
                "default = [\"desktop\"]\ndesktop = [\"updater\", \"tools\"]\nupdater = []\n\
                 tools = [\"dep:tauri-plugin-connector\"]",
                true,
                &*tools,
                "- take `tools` out of `desktop` in src-tauri/Cargo.toml\n\
                 - start the app with the feature:\n    $ cargo tauri dev --features tools",
            ),
            (
                "default = [\"desktop\"]\ndesktop = [\"updater\", \"dep:tauri-plugin-connector\"]\nupdater = []",
                true,
                &*desktop,
                "- take `desktop` out of `default` in src-tauri/Cargo.toml, which also leaves out `updater`\n\
                 - start the app with the feature:\n    $ cargo tauri dev --features desktop",
            ),
            // The code needs both, but only one is the connector's.
            (
                "default = [\"inspect\", \"tools\"]\ninspect = []\ntools = [\"dep:tauri-plugin-connector\"]",
                true,
                &*both,
                "- take `tools` out of `default` in src-tauri/Cargo.toml\n\
                 - start the app with the feature:\n    $ cargo tauri dev --features tools",
            ),
            // `--features` does not accept such an entry.
            (
                "default = [\"dep:tauri-plugin-connector\"]",
                true,
                &*ungated,
                "- take `dep:tauri-plugin-connector` out of `default` in src-tauri/Cargo.toml\n\
                 - write this line under `[features]` in src-tauri/Cargo.toml, in place of one with the same name:\n    \
                 dev-connector = [\"dep:tauri-plugin-connector\"]\n\
                 - put the registration behind the feature:\n    #[cfg(feature = \"dev-connector\")]\n    \
                 let builder = builder.plugin(tauri_plugin_connector::init());\n\
                 - put `#[cfg(feature = \"dev-connector\")]` above the `add_capability` in src-tauri/src/lib.rs\n\
                 - start the app with the feature:\n    $ cargo tauri dev --features dev-connector",
            ),
            (
                "default = [\"dev-connector\"]\ndev-connector = []",
                false,
                GATED,
                "- take `dev-connector` out of `default` in src-tauri/Cargo.toml\n\
                 - add `optional = true` to `tauri-plugin-connector` in src-tauri/Cargo.toml\n\
                 - write this line under `[features]` in src-tauri/Cargo.toml, in place of one with the same name:\n    \
                 dev-connector = [\"dep:tauri-plugin-connector\"]\n\
                 - start the app with the feature:\n    $ cargo tauri dev --features dev-connector",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = format!(
                "[dependencies]\ntauri-plugin-connector = {{ version = \"0.17\", optional = {optional} }}\n[features]\n{features}"
            );
            let fixture = app(&format!("setup-default-{index}"), &manifest, code, &[DEV_CAPABILITY]);
            let fix = Report::of(&fixture, "").fix("Plugin registered in");
            let fix = fix.replace('\\', "/");
            let (_, found) = fix.split_once('\n').unwrap();
            assert_eq!(found, steps, "{features}");
        }
    }

    /// Without the connector, Tauri does not know its permissions.
    #[test]
    fn a_permission_leaves_release_builds_together_with_the_connector() {
        // The import is not behind the feature yet.
        let code = r#"
use tauri_plugin_connector::ConnectorBuilder;
#[cfg(feature = "dev-connector")]
fn attach(b: B) -> B { b.plugin(ConnectorBuilder::new().build()) }
"#;
        for (index, (connector, features, label)) in [
            (
                "{ version = \"0.17\", optional = true }",
                "default = [\"dev-connector\"]\ndev-connector = [\"dep:tauri-plugin-connector\"]",
                "Plugin registered in",
            ),
            (
                "\"0.17\"",
                "dev-connector = []",
                "The dependency is not optional",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = format!(
                "[dependencies]\ntauri-plugin-connector = {connector}\n[features]\n{features}"
            );
            let files = [("src-tauri/capabilities/default.json", GRANT)];
            let fixture = app(&format!("setup-leaves-{index}"), &manifest, code, &files);
            let report = Report::of(&fixture, "");
            let mut checks = report.checks.iter();
            let check = checks.find(|check| check.label.contains(label)).unwrap();
            let advice = check.fix.as_ref().or(check.detail.as_ref()).unwrap();
            let advice = advice.replace('\\', "/");
            for step in [
                "- put `#[cfg(feature = \"dev-connector\")]` above the `use` in src-tauri/src/lib.rs",
                "- move the connector's permissions from src-tauri/capabilities/default.json \
                 to src-tauri/capabilities-dev/dev-connector.json:",
                "\"/capabilities-dev/dev-connector.json\"",
            ] {
                assert!(advice.contains(step), "{features}: {step}\n{advice}");
            }
        }
    }

    #[test]
    fn the_capability_has_the_same_condition_as_the_plugin() {
        let code = |plugin: &str, capability: &str| {
            format!(
                r#"
fn run(b: B) {{
    #[cfg({plugin})]
    let b = b.plugin(tauri_plugin_connector::init());
    b.setup(|app| {{
        #[cfg({capability})]
        app.add_capability(include_str!("../capabilities-dev/dev-connector.json"))?;
        Ok(())
    }})
}}
"#
            )
        };
        let added = "Capability added in src-tauri/src/lib.rs";
        let unloaded = "Capability in src-tauri/capabilities-dev/dev-connector.json is not loaded";
        let feature = "feature = \"dev-connector\"";
        let optional = format!("{OPTIONAL}\nui = []");
        for (index, (manifest, plugin, capability, problem)) in [
            // A build without the plugin does not know the permission.
            (&*optional, feature, "all()", Some(added)),
            (&optional, feature, "debug_assertions", Some(added)),
            // No development build has the capability.
            (&optional, feature, "not(debug_assertions)", Some(unloaded)),
            (
                &optional,
                feature,
                "feature = \"dev_connector\"",
                Some(unloaded),
            ),
            (PLAIN, "debug_assertions", feature, Some(unloaded)),
            // The command that doctor names does not turn this on.
            (&optional, feature, "feature = \"ui\"", Some(unloaded)),
            // A build script can turn this on.
            (&optional, feature, "devtools", None),
            // Every build has the plugin, whether or not it registers it.
            (PLAIN, "debug_assertions", "all()", None),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("setup-condition-{index}");
            let fixture = app(
                &name,
                manifest,
                &code(plugin, capability),
                &[DEV_CAPABILITY],
            );
            let report = Report::of(&fixture, "");
            let problems = report.problems();
            assert_eq!(
                problems.len(),
                problem.iter().len(),
                "{capability}: {problems:?}"
            );
            let Some(problem) = problem else { continue };
            assert!(
                problems[0].starts_with(problem),
                "{capability}: {problems:?}"
            );
            let fix = report
                .checks
                .iter()
                .find_map(|check| check.fix.clone())
                .unwrap();
            let step = format!(
                "put `#[cfg({plugin})]` above the `add_capability` in src-tauri/src/lib.rs"
            );
            assert!(
                fix.replace('\\', "/").starts_with(&step),
                "{capability}: {fix}"
            );
            // Followed, it helps.
            fixture.write("src-tauri/src/lib.rs", &code(plugin, plugin));
            assert_eq!(Report::of(&fixture, "").problems(), [""; 0], "{capability}");
        }

        // The condition has to hold in the command that doctor names.
        let connector =
            "[dependencies]\ntauri-plugin-connector = { version = \"0.17\", optional = true }";
        let all = "feature = \"dev-connector\", feature = \"tools\"";
        for (index, (features, plugin, capability, script, condition)) in [
            (
                "dev-connector = [\"dep:tauri-plugin-connector\"]\nui = []",
                feature,
                "feature = \"ui\"",
                Some("dev-connector,ui"),
                None,
            ),
            // The script turns the connector on with another feature.
            (
                "dev-connector = [\"dep:tauri-plugin-connector\"]\ntools = [\"dep:tauri-plugin-connector\"]",
                &*format!("any({all})"),
                feature,
                Some("tools"),
                Some("feature = \"tools\""),
            ),
            // Every build has the connector.
            (
                "default = [\"dep:tauri-plugin-connector\"]\ntools = [\"dep:tauri-plugin-connector\"]",
                "debug_assertions",
                "feature = \"tools\"",
                None,
                Some("debug_assertions"),
            ),
            // Not once the other advice is followed.
            (
                "default = [\"dep:tauri-plugin-connector\"]",
                "all()",
                "feature = \"dev_connector\"",
                None,
                Some(feature),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = format!("{connector}\n[features]\n{features}");
            let script = script.map(|features| {
                format!(r#"{{ "scripts": {{ "app": "tauri dev --features {features}" }} }}"#)
            });
            let mut files = vec![DEV_CAPABILITY];
            files.extend(script.iter().map(|script| ("package.json", &**script)));
            let name = format!("setup-started-{index}");
            let fixture = app(&name, &manifest, &code(plugin, capability), &files);
            let report = Report::of(&fixture, "");
            let Some(condition) = condition else {
                assert_eq!(report.problems(), [""; 0], "{features}");
                continue;
            };
            assert_eq!(
                report.fix("is not loaded").replace('\\', "/"),
                format!("put `#[cfg({condition})]` above the `add_capability` in src-tauri/src/lib.rs, in place of its condition"),
                "{features}"
            );
        }
    }

    /// `dev_connector` in the code, `dev-connector` in `Cargo.toml`. A second
    /// feature would leave the rest of the code behind the first.
    #[test]
    fn a_wrong_feature_name_is_corrected_in_the_code() {
        let code = |import: &str, plugin: &str, capability: &str| {
            format!(
                r#"
#[cfg(feature = "{import}")]
use tauri_plugin_connector::ConnectorBuilder;
fn run(b: B) {{
    #[cfg(feature = "{plugin}")]
    let b = b.plugin(ConnectorBuilder::new().build());
    b.setup(|app| {{
        #[cfg(feature = "{capability}")]
        app.add_capability(include_str!("../capabilities-dev/dev-connector.json"))?;
        Ok(())
    }})
}}
"#
            )
        };
        let (dash, line) = ("dev-connector", "dev_connector");
        for (index, (feature, [import, plugin, capability])) in [
            (dash, [dash, line, dash]),
            (dash, [line, line, dash]),
            (dash, [line, line, line]),
            ("other", [dash, dash, dash]),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = OPTIONAL.replace("dev-connector = [", &format!("{feature} = ["));
            let name = format!("setup-typo-{index}");
            let code_now = code(import, plugin, capability);
            let fixture = app(&name, &manifest, &code_now, &[DEV_CAPABILITY]);
            let report = Report::of(&fixture, "");
            let start = format!("cargo tauri dev --features {feature}");
            assert_eq!(report.command, start, "{code_now}");
            let gate = |code: &str| {
                format!("put `#[cfg(feature = \"{feature}\")]` above the `{code}` in src-tauri/src/lib.rs, in place of its condition")
            };
            let mut steps = format!(
                "let one feature turn on both the dependency and the code:\n\
                 - put the registration behind the feature:\n    #[cfg(feature = \"{feature}\")]\n    \
                 let builder = builder.plugin(tauri_plugin_connector::init());"
            );
            if import != feature {
                steps = format!("{steps}\n- {}", gate("use"));
            }
            let mut fixes = vec![steps];
            fixes.extend((capability != feature).then(|| gate("add_capability")));
            let found = report.checks.iter().filter_map(|check| check.fix.as_ref());
            let found: Vec<String> = found.map(|fix| fix.replace('\\', "/")).collect();
            assert_eq!(found, fixes, "{code_now}");
            fixture.write("src-tauri/src/lib.rs", &code(feature, feature, feature));
            assert_eq!(Report::of(&fixture, "").problems(), [""; 0], "{code_now}");
        }
    }

    /// `if cfg!(...)` leaves the code in every build.
    #[test]
    fn a_condition_at_run_time_does_not_keep_code_out_of_a_build() {
        let code = |condition: &str| {
            format!("fn run(mut b: B) {{ if {condition} {{ b = b.plugin(tauri_plugin_connector::init()); }} }}")
        };
        let build = r#"fn main() { capabilities_path_pattern("capabilities-dev/*"); }"#;
        let gated = [DEV_CAPABILITY, ("src-tauri/build.rs", build)];
        let plain = [("src-tauri/capabilities/default.json", GRANT)];
        for (index, (condition, printed)) in [
            (
                "cfg!(feature = \"dev-connector\")",
                "cfg!(feature = \"dev-connector\")",
            ),
            ("cfg!(debug_assertions)", "cfg!(debug_assertions)"),
            ("tauri::is_dev()", "cfg!(dev)"),
        ]
        .into_iter()
        .enumerate()
        {
            // `tauri build` lacks the crate that the code names.
            let name = format!("setup-run-time-{index}");
            let fixture = app(&name, OPTIONAL, &code(condition), &gated);
            let report = Report::of(&fixture, "");
            assert_eq!(
                report.problems(),
                [format!(
                    "Plugin registered in src-tauri/src/lib.rs ({printed})"
                )]
            );
            assert_eq!(report.pattern, SetupPattern::Mixed, "{condition}");
            let snippet = report.snippet("Plugin registered");
            let gate = "#[cfg(feature = \"dev-connector\")]\n";
            assert!(snippet.trim_start().starts_with(gate), "{snippet}");
            if index > 0 {
                // It has the crate, and does not start the connector.
                let fixture = app(&name, PLAIN, &code(condition), &plain);
                assert_eq!(Report::of(&fixture, "").problems(), [""; 0], "{condition}");
            }
        }
    }

    /// The fix for the permission and the one for the connector do not
    /// contradict each other.
    #[test]
    fn a_new_capability_is_for_the_builds_that_keep_the_connector() {
        let code = |gate: &str| {
            format!("#[cfg({gate})]\nfn attach(b: B) -> B {{ b.plugin(tauri_plugin_connector::init()) }}")
        };
        for (index, (optional, features, gate, place)) in [
            // Every build keeps it.
            (
                true,
                "default = [\"dep:tauri-plugin-connector\"]",
                "debug_assertions",
                "to the `permissions` of a capability in src-tauri/capabilities",
            ),
            // Release builds are to lose it.
            (
                false,
                "default = [\"dev-connector\"]\ndev-connector = []",
                "any(debug_assertions, feature = \"dev-connector\")",
                "create src-tauri/capabilities-dev/dev-connector.json:\n",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let manifest = format!(
                "[dependencies]\ntauri-plugin-connector = {{ version = \"0.17\", optional = {optional} }}\n[features]\n{features}"
            );
            let name = format!("setup-new-capability-{index}");
            let fixture = app(&name, &manifest, &code(gate), &[]);
            let fix = Report::of(&fixture, "").fix("Permission");
            let fix = fix.replace('\\', "/");
            assert!(fix.contains(place), "{features}: {fix}");
        }
    }

    #[test]
    fn the_registration_uses_the_name_that_the_dependency_has() {
        let manifest = OPTIONAL
            .replace(
                "tauri-plugin-connector = {",
                "my-tools = { package = \"tauri-plugin-connector\",",
            )
            .replace("dep:tauri-plugin-connector", "dep:my-tools");
        let fixture = app("setup-renamed", &manifest, "fn run() {}", &[]);
        assert_eq!(
            Report::of(&fixture, "").snippet("Plugin not registered"),
            "#[cfg(feature = \"dev-connector\")]\nlet builder = builder.plugin(my_tools::init());"
        );
    }

    #[test]
    fn mistakes_are_found_and_named() {
        let bad_script = r#"{ "scripts": { "app": "tauri dev" } }"#;
        let good_script = r#"{ "scripts": { "app": "tauri dev --features dev-connector" } }"#;
        let cases: &[(&str, &str, &str, Files, SetupPattern, &str, &str)] = &[
            (
                "only a dev-dependency",
                "[dev-dependencies]\ntauri-plugin-connector = \"0.17\"",
                DEBUG_ONLY,
                &[("src-tauri/capabilities/default.json", GRANT)],
                SetupPattern::Mixed,
                "Cargo dependency `tauri-plugin-connector` is missing",
                "[dependencies]",
            ),
            (
                "a missing dependency whose feature is on by default",
                "[features]\ndefault = [\"dev-connector\"]\ndev-connector = []",
                GATED,
                &[DEV_CAPABILITY],
                SetupPattern::Mixed,
                "Cargo dependency `tauri-plugin-connector` is missing",
                "dev-connector = [\"dep:tauri-plugin-connector\"]",
            ),
            (
                "a feature for a dependency that is not optional",
                "[dependencies]\ntauri-plugin-connector = \"0.17\"\n[features]\ndev-connector = [\"dep:tauri-plugin-connector\"]",
                GATED,
                &[DEV_CAPABILITY],
                SetupPattern::Mixed,
                "Cargo rejects src-tauri/Cargo.toml",
                "add `optional = true` to `tauri-plugin-connector` in src-tauri/Cargo.toml",
            ),
            (
                "a feature that forgets the dependency",
                "[dependencies]\ntauri-plugin-connector = { version = \"0.17\", optional = true }\n[features]\ndev-connector = []",
                GATED,
                &[DEV_CAPABILITY, ("package.json", good_script)],
                SetupPattern::Mixed,
                NO_FEATURE,
                "dev-connector = [\"dep:tauri-plugin-connector\"]",
            ),
            (
                "a gate on a feature that Cargo.toml does not have",
                "[dependencies]\ntauri-plugin-connector = \"0.17\"\n[features]\nui = []",
                GATED,
                &[DEV_CAPABILITY],
                SetupPattern::Mixed,
                NO_FEATURE,
                "- add `optional = true` to `tauri-plugin-connector` in src-tauri/Cargo.toml\n- write this line",
            ),
            (
                "a condition that no development build meets",
                PLAIN,
                "#[cfg(test)]\nfn run(b: B) { b.plugin(tauri_plugin_connector::init()); }",
                &[("src-tauri/capabilities/default.json", GRANT)],
                SetupPattern::Mixed,
                "No development build registers the plugin",
                "#[cfg(debug_assertions)]",
            ),
            (
                "an optional dependency without any feature",
                "[dependencies]\ntauri-plugin-connector = { version = \"0.17\", optional = true }",
                GATED,
                &[DEV_CAPABILITY],
                SetupPattern::Mixed,
                NO_FEATURE,
                "dev-connector = [\"dep:tauri-plugin-connector\"]",
            ),
            (
                "code that a build without the feature cannot compile",
                OPTIONAL,
                DEBUG_ONLY,
                &[DEV_CAPABILITY, ("src-tauri/build.rs", r#"fn main() { capabilities_path_pattern("capabilities-dev/*"); }"#)],
                SetupPattern::Mixed,
                "Plugin registered in src-tauri/src/lib.rs (cfg(debug_assertions))",
                "#[cfg(feature = \"dev-connector\")]",
            ),
            (
                "a connector in release builds",
                PLAIN,
                "fn run(b: B) { b.plugin(tauri_plugin_connector::init()); }",
                &[("src-tauri/capabilities/default.json", GRANT)],
                SetupPattern::Mixed,
                "Plugin registered in src-tauri/src/lib.rs (no cfg gate detected)",
                "release builds start the connector too",
            ),
            (
                "a feature that is on by default",
                "[dependencies]\ntauri-plugin-connector = { version = \"0.17\", optional = true }\n[features]\ndefault = [\"dev-connector\"]\ndev-connector = [\"dep:tauri-plugin-connector\"]",
                GATED,
                &[DEV_CAPABILITY],
                SetupPattern::FeatureGated,
                "Plugin registered in src-tauri/src/lib.rs (cfg(feature = \"dev-connector\"))",
                "take `dev-connector` out of `default`",
            ),
            (
                "an import that a build without the crate cannot compile",
                OPTIONAL,
                r#"
use tauri_plugin_connector::ConnectorBuilder;
#[cfg(feature = "dev-connector")]
fn attach(b: B, app: &App) -> B {
    app.add_capability(include_str!("../capabilities-dev/dev-connector.json"));
    b.plugin(ConnectorBuilder::new().build())
}
"#,
                &[DEV_CAPABILITY],
                SetupPattern::Mixed,
                "Plugin registered in src-tauri/src/lib.rs (cfg(feature = \"dev-connector\"))",
                "do not compile this code:\n- put `#[cfg(feature = \"dev-connector\")]` above the `use` in src-tauri/src/lib.rs",
            ),
            (
                "an import under another name, which hides the registration",
                OPTIONAL,
                r#"
use tauri_plugin_connector as connector;
fn attach(b: B, app: &App) -> B {
    #[cfg(feature = "dev-connector")]
    app.add_capability(include_str!("../capabilities-dev/dev-connector.json"));
    b.plugin(connector::init())
}
"#,
                &[DEV_CAPABILITY],
                SetupPattern::Mixed,
                "Plugin registered in src-tauri/src/lib.rs (no cfg gate detected)",
                "let builder = builder.plugin(tauri_plugin_connector::init());\n- put `#[cfg(feature = \"dev-connector\")]` above the `use`",
            ),
            (
                "a permission that release builds do not know",
                OPTIONAL,
                r#"
#[cfg(feature = "dev-connector")]
fn attach(b: B) -> B { b.plugin(tauri_plugin_connector::init()) }
"#,
                &[("src-tauri/capabilities/tools/connector.toml", "identifier = \"dev\"\npermissions = [\"connector:default\"]")],
                SetupPattern::FeatureGated,
                "Permission \"connector:default\" in src-tauri/capabilities/tools/connector.toml (expected under capabilities-dev/)",
                "\"/capabilities-dev/dev-connector.json\"",
            ),
            (
                "a capability that nothing loads",
                OPTIONAL,
                r#"
#[cfg(feature = "dev-connector")]
fn attach(b: B) -> B { b.plugin(tauri_plugin_connector::init()) }
"#,
                &[("src-tauri/capabilities-dev/tools.json", GRANT)],
                SetupPattern::FeatureGated,
                "Capability in src-tauri/capabilities-dev/tools.json is not loaded",
                "\"/capabilities-dev/tools.json\"",
            ),
            (
                "a capability file with a syntax error",
                OPTIONAL,
                GATED,
                &[("src-tauri/capabilities-dev/dev-connector.json", "{ permissions: ['connector:default' }")],
                SetupPattern::FeatureGated,
                "Capability file src-tauri/capabilities-dev/dev-connector.json cannot be read",
                "correct the file",
            ),
            (
                "a dev script without the feature",
                OPTIONAL,
                GATED,
                &[DEV_CAPABILITY, ("package.json", bad_script)],
                SetupPattern::FeatureGated,
                "No dev script enables the connector's Cargo feature",
                "cargo tauri dev --features dev-connector",
            ),
            (
                "a package.json with a syntax error",
                OPTIONAL,
                GATED,
                &[DEV_CAPABILITY, ("package.json", "{ broken")],
                SetupPattern::FeatureGated,
                "package.json is not valid JSON",
                "fix the syntax error",
            ),
        ];
        for (index, (mistake, manifest, code, more, pattern, label, fix)) in
            cases.iter().enumerate()
        {
            let fixture = app(&format!("setup-wrong-{index}"), manifest, code, more);
            let report = Report::of(&fixture, "");
            assert_eq!(report.problems(), [*label], "{mistake}");
            assert_eq!(report.pattern, *pattern, "{mistake}");
            let found = report.fix(&label.replace('/', std::path::MAIN_SEPARATOR_STR));
            assert!(found.replace('\\', "/").contains(fix), "{mistake}: {found}");
        }
    }

    #[test]
    fn a_manifest_with_a_syntax_error_is_named_with_the_place() {
        let fixture = app(
            "setup-broken",
            "[dependencies]\ntauri = 2.0.0",
            GATED,
            &[DEV_CAPABILITY],
        );
        let report = Report::of(&fixture, "");
        // Nothing is said about the rest, which may be fine.
        assert_eq!(
            report.labels(|status| status != Status::Info),
            ["Plugin setup not checked: src-tauri/Cargo.toml cannot be read"]
        );
        let detail = report.checks[0].detail.as_deref().unwrap();
        assert!(detail.contains("at line 2 column "), "{detail}");
    }

    #[test]
    fn the_report_names_the_pattern() {
        for (pattern, name) in [
            (SetupPattern::FeatureGated, "feature-gated"),
            (SetupPattern::Legacy, "legacy"),
            (SetupPattern::Mixed, "mixed"),
            (SetupPattern::None, "none"),
        ] {
            assert_eq!(pattern.as_str(), name);
        }
    }

    #[test]
    fn snapdom_is_found_among_all_kinds_of_dependencies() {
        for kind in ["dependencies", "devDependencies"] {
            let package = format!(r#"{{ "{kind}": {{ "@zumer/snapdom": "^2" }} }}"#);
            let fixture = app(
                &format!("setup-snapdom-{kind}"),
                OPTIONAL,
                GATED,
                &[DEV_CAPABILITY, ("package.json", &package)],
            );
            let labels = Report::of(&fixture, "").labels(|status| status == Status::Ok);
            let found = labels.contains(&"Frontend dependency: @zumer/snapdom".into());
            assert!(found, "{kind}: {labels:?}");
        }
        let fixture = app("setup-no-snapdom", OPTIONAL, GATED, &[DEV_CAPABILITY]);
        let labels = Report::of(&fixture, "").labels(|status| status == Status::Info);
        let missing = "Frontend dependency `@zumer/snapdom` is missing (optional)";
        assert!(labels.contains(&missing.into()), "{labels:?}");
    }

    #[test]
    fn the_older_pattern_is_pointed_to_the_guide() {
        let fixture = app(
            "setup-legacy",
            PLAIN,
            DEBUG_ONLY,
            &[("src-tauri/capabilities/default.json", GRANT)],
        );
        let report = Report::of(&fixture, "");
        let note = report.checks.last().unwrap();
        assert_eq!(note.status, Status::Info);
        let label = "Using legacy debug_assertions gate";
        assert!(note.label.starts_with(label), "{}", note.label);
        let detail = note.detail.as_deref().unwrap();
        assert!(detail.contains("skills get setup"), "{detail}");
    }
}
