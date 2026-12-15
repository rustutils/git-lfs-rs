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

/// The widest the help gets, however wide the terminal.
pub const MAX_WIDTH: usize = 100;

/// `root`, with the grouped command list in its help, wrapped to the
/// terminal's width.
pub fn with_grouped_commands(root: Command) -> Command {
    let header = root.get_styles().get_header();
    let list = command_list(&root, terminal_width().min(MAX_WIDTH));
    let template = format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{list}\
         {header}Options:{header:#}\n{{options}}\n\n\
         Run 'git lfs help <command>' for the options of a command.\n"
    );
    root.help_template(template)
}

/// The width of the terminal on stdout, or `COLUMNS`, or 100, as clap
/// finds it for the rest of the help.
fn terminal_width() -> usize {
    terminal_size::terminal_size()
        .map(|(width, _)| usize::from(width.0))
        .or_else(|| std::env::var("COLUMNS").ok()?.parse().ok())
        .unwrap_or(100)
}

/// The commands of `root` under their headings, each with its summary
/// wrapped to `columns`.
fn command_list(root: &Command, columns: usize) -> String {
    let header = root.get_styles().get_header();
    let width = GROUPS
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|name| name.len())
        .max()
        .unwrap_or(0);
    // The summaries start after the names, but get at least a few words
    // a line in a narrow terminal.
    let indent = width + 4;
    let text_width = columns.saturating_sub(indent).max(20);
    let mut list = String::new();
    for (heading, commands) in groups(root) {
        writeln!(list, "{header}{heading}:{header:#}").unwrap();
        for command in commands {
            let about = command.get_about().map(ToString::to_string);
            let about = about.unwrap_or_default();
            let mut lines = wrap(&about, text_width).into_iter();
            let first = lines.next().unwrap_or_default();
            writeln!(list, "  {:width$}  {first}", command.get_name()).unwrap();
            for line in lines {
                writeln!(list, "{:indent$}{line}", "").unwrap();
            }
        }
        list.push('\n');
    }
    list
}

/// `text` split into lines of at most `width` characters, at spaces. A
/// longer word gets a line of its own.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::Cli;
    use clap::CommandFactory;

    /// The command tree, with no escape codes in its headings.
    fn plain() -> Command {
        Cli::command().styles(clap::builder::Styles::plain())
    }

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
        let help = command_list(&plain(), MAX_WIDTH);
        let mut lines = help.lines();
        for (heading, names) in GROUPS {
            lines.find(|line| *line == format!("{heading}:")).unwrap();
            for name in *names {
                let line = lines.next().unwrap();
                assert!(line.starts_with(&format!("  {name} ")), "{line}");
            }
        }
    }

    #[test]
    fn summaries_wrap_to_the_width() {
        let list = command_list(&plain(), 50);
        assert!(
            list.lines().all(|line| line.chars().count() <= 50),
            "{list}"
        );
        // The summary of `ls-files` takes three lines at this width.
        let mut lines = list
            .lines()
            .skip_while(|line| !line.starts_with("  ls-files "));
        assert_eq!(
            lines.next(),
            Some("  ls-files         Show information about Git LFS")
        );
        assert_eq!(
            lines.next(),
            Some("                   files in the index and working")
        );
        assert_eq!(lines.next(), Some("                   tree"));
    }

    #[test]
    fn wrap_breaks_at_spaces() {
        assert_eq!(wrap("a bb ccc dddd", 6), ["a bb", "ccc", "dddd"]);
        assert_eq!(wrap("toolongword x", 4), ["toolongword", "x"]);
        assert_eq!(wrap("", 4), Vec::<String>::new());
    }
}
