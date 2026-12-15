//! Renders the name, synopsis, description and options of a command as
//! Markdown, from its clap definition.

use std::fmt::Write as _;

pub fn render_title(out: &mut String, page_name: &str) {
    let _ = writeln!(out, "# {page_name}\n");
}

pub fn render_name(out: &mut String, page_name: &str, cmd: &clap::Command) {
    let _ = writeln!(out, "## Name\n");
    let about = cmd.get_about().map(|s| s.to_string()).unwrap_or_default();
    if about.is_empty() {
        let _ = writeln!(out, "`{page_name}`\n");
    } else {
        let _ = writeln!(out, "`{page_name}` - {about}\n");
    }
}

pub fn render_synopsis(out: &mut String, page_name: &str, cmd: &clap::Command) {
    let _ = writeln!(out, "## Synopsis\n");
    let _ = writeln!(out, "```");
    let _ = writeln!(out, "{}", build_synopsis(page_name, cmd));
    let _ = writeln!(out, "```\n");
}

pub fn render_description(out: &mut String, cmd: &clap::Command) {
    let body = cmd
        .get_long_about()
        .map(|s| s.to_string())
        .or_else(|| cmd.get_about().map(|s| s.to_string()))
        .unwrap_or_default();
    if body.is_empty() {
        return;
    }
    let _ = writeln!(out, "## Description\n");
    let _ = writeln!(out, "{}\n", body.trim_end());
}

/// Write the arguments, flags and subcommands of `cmd`. The subcommands are
/// left out with `subcommands` false, for a page that lists them in
/// groups with [`render_command_groups`].
pub fn render_options(out: &mut String, cmd: &clap::Command, subcommands: bool) {
    let positionals: Vec<_> = cmd.get_arguments().filter(|a| a.is_positional()).collect();
    let flags: Vec<_> = cmd
        .get_arguments()
        .filter(|a| !a.is_positional() && !a.is_hide_set())
        .collect();
    let subs: Vec<_> = cmd
        .get_subcommands()
        .filter(|s| subcommands && !s.is_hide_set())
        .collect();

    if positionals.is_empty() && flags.is_empty() && subs.is_empty() {
        return;
    }

    let _ = writeln!(out, "## Options\n");

    if !positionals.is_empty() {
        let _ = writeln!(out, "### Arguments\n");
        for a in &positionals {
            render_arg(out, a);
        }
    }
    if !flags.is_empty() {
        let _ = writeln!(out, "### Flags\n");
        for a in &flags {
            render_arg(out, a);
        }
    }
    if !subs.is_empty() {
        let _ = writeln!(out, "### Subcommands\n");
        render_command_list(out, &subs);
    }
}

/// Write a Commands section, with the commands in `groups` under a
/// heading each.
pub fn render_command_groups(out: &mut String, groups: &[(&str, Vec<&clap::Command>)]) {
    let _ = writeln!(out, "## Commands\n");
    for (heading, commands) in groups {
        let _ = writeln!(out, "### {heading}\n");
        render_command_list(out, commands);
    }
}

/// Write `commands` as a list, each with its one-line summary.
fn render_command_list(out: &mut String, commands: &[&clap::Command]) {
    for command in commands {
        let name = command.get_name();
        let about = command
            .get_about()
            .map(|s| s.to_string())
            .unwrap_or_default();
        if about.is_empty() {
            let _ = writeln!(out, "- `{name}`");
        } else {
            let _ = writeln!(out, "- `{name}`: {about}");
        }
    }
    out.push('\n');
}

/// Write one argument as a list item: its names and value placeholder,
/// then its help text indented below.
fn render_arg(out: &mut String, arg: &clap::Arg) {
    let id = arg.get_id().as_str();
    let header = if arg.is_positional() {
        format!("`<{}>`", id.to_uppercase())
    } else {
        let mut parts: Vec<String> = Vec::new();
        if let Some(short) = arg.get_short() {
            parts.push(format!("`-{short}`"));
        }
        if let Some(long) = arg.get_long() {
            parts.push(format!("`--{long}`"));
        }
        let names = parts.join(", ");
        let placeholder = arg
            .get_value_names()
            .filter(|_| arg.get_action().takes_values())
            .and_then(|n| n.first())
            .map(|n| format!(" `<{n}>`"))
            .unwrap_or_default();
        format!("{names}{placeholder}")
    };

    let help = arg
        .get_long_help()
        .map(|s| s.to_string())
        .or_else(|| arg.get_help().map(|s| s.to_string()))
        .unwrap_or_default();

    let _ = writeln!(out, "- {header}");
    for line in help.lines() {
        // A blank line gets no indent, which would be trailing
        // whitespace.
        if line.is_empty() {
            out.push('\n');
        } else {
            let _ = writeln!(out, "    {line}");
        }
    }
    out.push('\n');
}

/// The usage line clap prints for `cmd`, with `page_name` as the
/// program, such as `git-lfs-fetch [OPTIONS] [ARGS]`.
fn build_synopsis(page_name: &str, cmd: &clap::Command) -> String {
    let mut clone = cmd.clone();
    clone = clone
        .name(page_name.to_owned())
        .bin_name(page_name.to_owned());
    let usage = clone.render_usage().to_string();
    usage
        .strip_prefix("Usage: ")
        .unwrap_or(&usage)
        .trim()
        .to_owned()
}
