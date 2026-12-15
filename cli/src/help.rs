//! The top-level help, with the commands grouped by task.
//!
//! clap lists subcommands under a single heading, so the command list is
//! rendered here from clap's own descriptions and placed into the help
//! template. xtask uses [`groups`] for the same list in the manual.

use clap::Command;
use std::fmt::Write;

/// The commands under each heading, in the order they're listed.
pub const GROUPS: &[(&str, &[&str])] = &[
    (
        "Setup",
        &["install", "uninstall", "update", "track", "untrack"],
    ),
    (
        "Downloading and uploading",
        &["clone", "fetch", "pull", "push", "checkout"],
    ),
    ("Locking", &["lock", "locks", "unlock"]),
    (
        "Inspecting",
        &["status", "ls-files", "env", "ext", "logs", "version"],
    ),
    ("Maintenance", &["prune", "fsck", "dedup", "migrate"]),
    (
        "Git filters and hooks",
        &[
            "clean",
            "smudge",
            "filter-process",
            "merge-driver",
            "post-checkout",
            "post-commit",
            "post-merge",
            "pre-push",
        ],
    ),
    ("Plumbing", &["pointer", "standalone-file", "completion"]),
];

/// The subcommands of `root` under each heading of [`GROUPS`].
///
/// # Panics
///
/// If a command in [`GROUPS`] isn't a subcommand of `root`.
pub fn groups(root: &Command) -> Vec<(&'static str, Vec<&Command>)> {
    GROUPS
        .iter()
        .map(|(heading, names)| {
            let commands = names
                .iter()
                .map(|name| {
                    root.find_subcommand(name)
                        .unwrap_or_else(|| panic!("no command {name}"))
                })
                .collect();
            (*heading, commands)
        })
        .collect()
}

/// `root`, with the grouped command list in its help.
pub fn with_grouped_commands(root: Command) -> Command {
    let header = root.get_styles().get_header();
    let width = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    let mut list = String::new();
    for (heading, commands) in groups(&root) {
        writeln!(list, "{header}{heading}:{header:#}").unwrap();
        for command in commands {
            let name = command.get_name();
            let about = command.get_about().map(ToString::to_string);
            writeln!(list, "  {name:width$}  {}", about.unwrap_or_default()).unwrap();
        }
        list.push('\n');
    }
    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{list}\
         {header}Options:{header:#}\n{{options}}\n\n\
         Run 'git lfs help <command>' for the options of a command.\n"
    );
    root.help_template(template)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::Cli;
    use clap::CommandFactory;

    #[test]
    fn groups_list_every_command_once() {
        let mut grouped: Vec<&str> = GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect();
        grouped.sort_unstable();
        let mut commands: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|command| command.get_name().to_owned())
            .collect();
        commands.sort_unstable();
        assert_eq!(grouped, commands);
    }

    #[test]
    fn help_lists_commands_under_their_headings() {
        let help = with_grouped_commands(Cli::command())
            .render_help()
            .to_string();
        let mut lines = help.lines();
        for (heading, names) in GROUPS {
            lines.find(|line| *line == format!("{heading}:")).unwrap();
            for name in *names {
                let line = lines.next().unwrap();
                assert!(line.starts_with(&format!("  {name} ")), "{line}");
            }
        }
    }
}
