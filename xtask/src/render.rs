//! Puts a page together, as a man page or as Markdown.
//!
//! Both have the same sections in the same order:
//!
//! - the title
//! - NAME, the one-line summary
//! - SYNOPSIS, the usage from clap
//! - DESCRIPTION, from clap or from [`ManContent::description`]
//! - OPTIONS
//! - COMMANDS, grouped by task, on the `git-lfs` page only
//! - the sections in [`ManContent::extra_sections`]
//! - REPORTING BUGS
//! - VERSION, in the man page only

use git_lfs::man::{ManContent, REPORTING_BUGS};

use crate::{groff, markdown, post_process};

/// Render the man page `page_name` for `cmd`.
///
/// clap_mangen writes the name, synopsis, options and version. The
/// sections in `extras` are converted from Markdown to groff. `section`
/// is the man page section: `1` for commands, `5` for file formats.
pub fn render_man(
    page_name: &str,
    cmd: clap::Command,
    extras: &ManContent,
    section: &str,
) -> std::io::Result<Vec<u8>> {
    use std::io::Write as _;

    // clap_mangen takes the title from the command's name, and a
    // subcommand doesn't inherit its parent's version.
    let groups = man_command_groups(page_name, &cmd);
    let cmd = cmd.name(page_name.to_owned()).version(git_lfs::VERSION);
    let has_subcommands = cmd.get_subcommands().next().is_some();
    let man = clap_mangen::Man::new(cmd).section(section);

    let mut out = Vec::<u8>::new();
    man.render_title(&mut out)?;
    man.render_name_section(&mut out)?;
    man.render_synopsis_section(&mut out)?;

    if let Some(md) = extras.description {
        writeln!(out, ".SH DESCRIPTION")?;
        out.extend_from_slice(groff::from_markdown(md).as_bytes());
    } else {
        man.render_description_section(&mut out)?;
    }

    man.render_options_section(&mut out)?;
    // clap_mangen writes the SUBCOMMANDS heading even for a command with
    // none.
    if let Some(groups) = groups {
        out.extend_from_slice(groups.as_bytes());
    } else if has_subcommands {
        man.render_subcommands_section(&mut out)?;
    }

    for (title, body_md) in extras.extra_sections {
        writeln!(out, ".SH {title}")?;
        out.extend_from_slice(groff::from_markdown(body_md).as_bytes());
    }

    // The same on every page.
    writeln!(out, ".SH REPORTING BUGS")?;
    out.extend_from_slice(groff::from_markdown(REPORTING_BUGS).as_bytes());

    man.render_version_section(&mut out)?;

    // clap_mangen writes the help text as it is. Convert the code spans
    // and the references to other man pages in it.
    let s = String::from_utf8(out).expect("clap_mangen emits utf-8");
    Ok(post_process::for_groff(s).into_bytes())
}

/// Render the manual page `page_name` for `cmd`, in Markdown.
///
/// The layout is the man page's. The sections in `extras` are Markdown
/// already.
pub fn render_md(page_name: &str, cmd: &clap::Command, extras: &ManContent) -> String {
    let mut out = String::new();
    markdown::render_title(&mut out, page_name);
    markdown::render_name(&mut out, page_name, cmd);
    markdown::render_synopsis(&mut out, page_name, cmd);

    if let Some(md) = extras.description {
        out.push_str("## Description\n\n");
        out.push_str(md.trim_end());
        out.push_str("\n\n");
    } else {
        markdown::render_description(&mut out, cmd);
    }

    if page_name == ROOT_PAGE {
        markdown::render_options(&mut out, cmd, false);
        markdown::render_command_groups(&mut out, &git_lfs::help::groups(cmd));
    } else {
        markdown::render_options(&mut out, cmd, true);
    }

    for (title, body) in extras.extra_sections {
        out.push_str("## ");
        out.push_str(&pretty_title(title));
        out.push_str("\n\n");
        out.push_str(body.trim_end());
        out.push_str("\n\n");
    }

    // The same on every page.
    out.push_str("## Reporting bugs\n\n");
    out.push_str(REPORTING_BUGS.trim_end());
    out.push('\n');

    // Turn the references to other man pages into links.
    post_process::for_markdown(out)
}

/// The page of the top-level command, which lists the commands in the
/// groups of the top-level help.
const ROOT_PAGE: &str = "git-lfs";

/// The COMMANDS section of the `git-lfs` man page, in groff, in the
/// format clap_mangen uses for SUBCOMMANDS. `None` for any other page.
fn man_command_groups(page_name: &str, cmd: &clap::Command) -> Option<String> {
    use std::fmt::Write as _;

    if page_name != ROOT_PAGE {
        return None;
    }
    let mut out = String::from(".SH COMMANDS\n");
    for (heading, commands) in git_lfs::help::groups(cmd) {
        let _ = writeln!(out, ".SS {heading}");
        for command in commands {
            let page = format!("{ROOT_PAGE}-{}", command.get_name()).replace('-', "\\-");
            let about = command
                .get_about()
                .map(|s| s.to_string())
                .unwrap_or_default();
            let _ = writeln!(out, ".TP\n{page}(1)\n{about}");
        }
    }
    Some(out)
}

/// `title` with only its first letter in upper case: `Examples` for
/// `EXAMPLES`. Man pages have headings in upper case.
fn pretty_title(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
