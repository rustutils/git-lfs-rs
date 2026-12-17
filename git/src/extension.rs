//! Pointer extension config.
//!
//! Extensions run external programs on each object during clean and
//! smudge, as described in [`docs/extensions.md`][ext]. Each is configured
//! with `lfs.extension.<name>.clean`, `.smudge` and `.priority`. Only
//! `priority` can come from `.lfsconfig`.
//!
//! [ext]: https://gitlab.com/rustutils/git-lfs-rs/-/blob/main/docs/extensions.md

use std::collections::BTreeSet;

use crate::Config;

/// One configured extension.
///
/// Unset keys come back empty, and an unset, unparsable or negative
/// priority as 0, as in upstream. Callers that run extensions must reject
/// an empty `clean` or `smudge` themselves.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ExtensionConfig {
    /// The `<name>` of `lfs.extension.<name>`.
    pub name: String,
    /// Command for the clean filter.
    pub clean: String,
    /// Command for the smudge filter.
    pub smudge: String,
    /// Position in the chain. Lower runs first on clean.
    pub priority: i64,
}

/// Every configured extension, sorted by priority.
///
/// Extensions with the same priority are sorted by name. Upstream rejects
/// duplicate priorities, which [`duplicate_priority`] finds.
pub fn list_extensions(config: &Config) -> Vec<ExtensionConfig> {
    let mut extensions: Vec<ExtensionConfig> = list_extension_names(config)
        .into_iter()
        .map(|name| read_extension(config, &name))
        .collect();
    extensions.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.name.cmp(&b.name)));
    extensions
}

/// The second of two `extensions` with the same priority, if there are any.
///
/// Upstream doesn't run or list extensions then, since their order isn't
/// defined. `extensions` must be sorted by priority, as [`list_extensions`]
/// returns them.
pub fn duplicate_priority(extensions: &[ExtensionConfig]) -> Option<&ExtensionConfig> {
    extensions
        .windows(2)
        .find(|pair| pair[0].priority == pair[1].priority)
        .map(|pair| &pair[1])
}

/// The names of all configured extensions.
///
/// An extension that only `.lfsconfig` names is listed too, with its
/// priority and no commands.
pub fn list_extension_names(config: &Config) -> BTreeSet<String> {
    config
        .entries()
        .filter_map(|(key, _)| extension_name_from_key(key))
        .collect()
}

/// Get `<name>` from `lfs.extension.<name>.<key>`.
///
/// As upstream, any key names the extension, and a name with a dot is
/// left out, since a pointer can't record it.
fn extension_name_from_key(key: &str) -> Option<String> {
    let rest = key.strip_prefix("lfs.extension.")?;
    let (name, key) = rest.split_once('.')?;
    (!key.contains('.')).then(|| name.to_owned())
}

fn read_extension(config: &Config, name: &str) -> ExtensionConfig {
    let lookup = |suffix: &str| -> String {
        config
            .get(&format!("lfs.extension.{name}.{suffix}"))
            .unwrap_or_default()
            .to_owned()
    };
    let clean = lookup("clean");
    let smudge = lookup("smudge");
    let priority = lookup("priority")
        .parse::<i64>()
        .ok()
        .filter(|priority| *priority >= 0)
        .unwrap_or(0);
    ExtensionConfig {
        name: name.to_owned(),
        clean,
        smudge,
        priority,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(entries: &[(&str, &str)]) -> Config {
        Config::from_entries(
            entries.iter().map(|(k, v)| (k.to_string(), v.to_string())),
            [],
        )
    }

    #[test]
    fn lists_extensions_by_priority_then_name() {
        let config = config(&[
            ("lfs.extension.zed.clean", "zed-clean %f"),
            ("lfs.extension.zed.smudge", "zed-smudge %f"),
            ("lfs.extension.zed.priority", "2"),
            ("lfs.extension.bar.priority", "-1"),
            ("lfs.extension.abc.priority", "nonsense"),
            ("lfs.extension.dotted.name.clean", "x"),
            ("lfs.extensions", "x"),
            ("core.editor", "vi"),
        ]);
        let listed: Vec<(String, i64)> = list_extensions(&config)
            .into_iter()
            .map(|e| (e.name, e.priority))
            .collect();
        assert_eq!(
            listed,
            [("abc".into(), 0), ("bar".into(), 0), ("zed".into(), 2)]
        );
        let zed = read_extension(&config, "zed");
        assert_eq!(
            (zed.clean.as_str(), zed.smudge.as_str()),
            ("zed-clean %f", "zed-smudge %f")
        );
        assert_eq!(
            list_extension_names(&config)
                .into_iter()
                .collect::<Vec<_>>(),
            ["abc", "bar", "zed"]
        );
    }

    #[test]
    fn finds_the_second_of_two_with_one_priority() {
        let listed = list_extensions(&config(&[
            ("lfs.extension.a.priority", "1"),
            ("lfs.extension.b.priority", "2"),
            ("lfs.extension.c.priority", "2"),
        ]));
        assert_eq!(
            duplicate_priority(&listed).map(|e| e.name.as_str()),
            Some("c")
        );
        assert!(duplicate_priority(&listed[..2]).is_none());
    }
}
