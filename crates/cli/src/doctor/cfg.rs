//! Rust's `cfg(...)` conditions, and which of them hold in a build here.

use std::collections::BTreeSet;
use std::env::consts;
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Cfg {
    All(Vec<Cfg>),
    Any(Vec<Cfg>),
    Not(Box<Cfg>),
    /// `name` or `name = "value"`.
    Is(String, Option<String>),
    /// `cfg!(...)`: the code behind it is compiled either way.
    AtRunTime(Box<Cfg>),
}

/// The build a condition is checked for: this machine's desktop target.
pub(super) struct Build<'a> {
    pub(super) features: &'a BTreeSet<String>,
    pub(super) release: bool,
}

impl Cfg {
    /// Parse the text inside `cfg(...)`.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let (cfg, rest) = Self::read(text)?;
        rest.trim_matches(|c: char| c.is_whitespace() || c == ',')
            .is_empty()
            .then_some(cfg)
    }

    fn read(text: &str) -> Option<(Self, &str)> {
        let text = text.trim_start();
        let end = text
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(text.len());
        let (name, rest) = text.split_at(end);
        if name.is_empty() {
            return None;
        }
        let rest = rest.trim_start();
        if let Some(value) = rest.strip_prefix('=') {
            let (value, rest) = value.trim_start().strip_prefix('"')?.split_once('"')?;
            return Some((Self::Is(name.into(), Some(value.into())), rest));
        }
        let Some(mut rest) = rest.strip_prefix('(') else {
            return Some((Self::Is(name.into(), None), rest));
        };
        let mut parts = Vec::new();
        loop {
            rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix(')') {
                let cfg = match name {
                    "all" => Self::All(parts),
                    "any" => Self::Any(parts),
                    "not" => Self::Not(Box::new(parts.pop()?)),
                    _ => return None,
                };
                return Some((cfg, rest));
            }
            let (part, after) = Self::read(rest)?;
            parts.push(part);
            let after = after.trim_start();
            rest = after.strip_prefix(',').unwrap_or(after);
        }
    }

    /// Features that have to be on for this condition, as far as it names
    /// them outside `not(...)`.
    pub(super) fn features(&self) -> Vec<&str> {
        match self {
            Self::All(parts) | Self::Any(parts) => {
                parts.iter().flat_map(|part| part.features()).collect()
            }
            Self::Is(name, Some(feature)) if name == "feature" => vec![feature],
            Self::AtRunTime(part) => part.features(),
            _ => Vec::new(),
        }
    }

    /// Whether all of `parts` hold in `build`. `None` if that depends on one
    /// that cannot be known here, set by a build script say.
    pub(super) fn all(parts: &[Self], build: &Build) -> Option<bool> {
        Self::list(parts, false, build)
    }

    /// `decisive` settles the whole list, whatever else is in it.
    fn list(parts: &[Self], decisive: bool, build: &Build) -> Option<bool> {
        let mut known = true;
        for part in parts {
            match part.holds(build) {
                Some(value) if value == decisive => return Some(decisive),
                Some(_) => {}
                None => known = false,
            }
        }
        known.then_some(!decisive)
    }

    fn holds(&self, build: &Build) -> Option<bool> {
        match self {
            Self::All(parts) => Self::list(parts, false, build),
            Self::Any(parts) => Self::list(parts, true, build),
            Self::Not(part) => part.holds(build).map(|value| !value),
            Self::AtRunTime(part) => part.holds(build),
            Self::Is(name, value) => Some(match (name.as_str(), value.as_deref()) {
                ("feature", Some(feature)) => build.features.contains(feature),
                // `dev` and `desktop` come from tauri-build.
                ("debug_assertions" | "dev", None) => !build.release,
                ("desktop" | "true", None) => true,
                ("mobile" | "test" | "doc" | "doctest" | "miri" | "false", None) => false,
                ("unix" | "windows", None) => consts::FAMILY == name,
                ("target_family", Some(family)) => consts::FAMILY == family,
                ("target_os", Some(os)) => consts::OS == os,
                ("target_arch", Some(arch)) => consts::ARCH == arch,
                _ => return None,
            }),
        }
    }
}

impl fmt::Display for Cfg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let list = |f: &mut fmt::Formatter<'_>, name: &str, parts: &[Self]| {
            let parts: Vec<String> = parts.iter().map(Self::to_string).collect();
            write!(f, "{name}({})", parts.join(", "))
        };
        match self {
            Self::All(parts) => list(f, "all", parts),
            Self::Any(parts) => list(f, "any", parts),
            Self::Not(part) => write!(f, "not({part})"),
            Self::AtRunTime(part) => write!(f, "{part}"),
            Self::Is(name, None) => f.write_str(name),
            Self::Is(name, Some(value)) => write!(f, "{name} = \"{value}\""),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditions_are_checked_for_a_build() {
        let here = format!("target_os = \"{}\"", consts::OS);
        let elsewhere = format!("not({here})");
        for (conditions, features, release, expected) in [
            (&["debug_assertions"][..], &[][..], false, Some(true)),
            (&["debug_assertions"], &[], true, Some(false)),
            (&[r#"feature = "dev""#], &["dev"], true, Some(true)),
            (&[r#"feature = "dev""#], &["other"], false, Some(false)),
            (
                &["all(debug_assertions, not(mobile))"],
                &[],
                false,
                Some(true),
            ),
            (
                &[r#"all(debug_assertions, feature="x",)"#],
                &[],
                false,
                Some(false),
            ),
            (&[r#"any(feature = "x", desktop)"#], &[], false, Some(true)),
            (&[r#"not(feature = "live")"#], &[], false, Some(true)),
            (&["any(unix, windows)"], &[], false, Some(true)),
            (&["all(unix, windows)"], &[], false, Some(false)),
            (&[&here], &[], false, Some(true)),
            (&[&elsewhere], &[], false, Some(false)),
            (&[], &[], false, Some(true)),
            (&["unix", "windows"], &[], false, Some(false)),
            // Set by a build script, perhaps.
            (&["custom"], &[], false, None),
            (&["not(custom)"], &[], false, None),
            (&["custom", "debug_assertions"], &[], false, None),
            (&["custom", "debug_assertions"], &[], true, Some(false)),
            (&["any(custom, desktop)"], &[], false, Some(true)),
        ] {
            let parts: Option<Vec<Cfg>> = conditions.iter().map(|text| Cfg::parse(text)).collect();
            let build = Build {
                features: &features.iter().map(|f| f.to_string()).collect(),
                release,
            };
            let found = Cfg::all(&parts.unwrap(), &build);
            assert_eq!(found, expected, "{conditions:?} {features:?} {release}");
        }
    }

    #[test]
    fn conditions_print_as_written() {
        let text = r#"all(debug_assertions, any(feature = "a", not(windows)))"#;
        assert_eq!(Cfg::parse(text).unwrap().to_string(), text);
        let features = r#"all(feature = "a", any(feature = "b"), not(feature = "c"))"#;
        assert_eq!(Cfg::parse(features).unwrap().features(), ["a", "b"]);
        let lines = "\r\n    any(\r\n        unix,\r\n        windows,\r\n    ),\r\n";
        assert_eq!(Cfg::parse(lines).unwrap().to_string(), "any(unix, windows)");
        for bad in ["", "all(", "feature = x", "debug_assertions)", "none(a)"] {
            assert_eq!(Cfg::parse(bad), None, "{bad}");
        }
    }
}
