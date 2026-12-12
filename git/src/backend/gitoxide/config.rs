//! Config entries from gix, in the form `git config --list` prints them.

use std::sync::Arc;

use gix::bstr::ByteSlice;
use gix::config::Source;

use super::{OrGix, io_error, unsupported};
use crate::config::ConfigList;
use crate::{GixError, Unsupported};

/// The entries of `file` that Git would list, in order.
///
/// Keys are in Git's canonical case: the section and the name in lower
/// case, the subsection as written. gix's own settings, which Git
/// doesn't have, are left out.
pub(super) fn list(file: &gix::config::File) -> ConfigList {
    let mut entries = ConfigList::new();
    for section in file.sections() {
        if matches!(section.meta().source, Source::Api | Source::EnvOverride) {
            continue;
        }
        let header = section.header();
        let mut prefix = header.name().to_str_lossy().to_ascii_lowercase();
        if let Some(sub) = header.subsection_name() {
            prefix.push('.');
            prefix.push_str(&sub.to_str_lossy());
        }
        for (name, value) in section.body() {
            entries.push((
                format!("{prefix}.{}", name.to_ascii_lowercase()),
                value.to_str_lossy().into_owned(),
            ));
        }
    }
    entries
}

/// The entries of the config file in `bytes`.
///
/// Unsupported if it doesn't parse, where Git says why, or includes
/// another file.
pub(super) fn parse(bytes: &[u8]) -> Result<ConfigList, GixError> {
    let meta = gix::config::file::Metadata::from(Source::Local);
    let file = match gix::config::File::from_bytes_no_includes(bytes, meta, Default::default()) {
        Ok(file) => file,
        Err(e) => {
            return Err(GixError::Unsupported {
                what: Unsupported::Config,
                source: Some(Arc::new(e)),
            });
        }
    };
    let includes = file.sections().any(|section| {
        let name = section.header().name();
        name.eq_ignore_ascii_case(b"include") || name.eq_ignore_ascii_case(b"includeif")
    });
    if includes {
        return unsupported(Unsupported::Config);
    }
    Ok(list(&file))
}

/// The blob `revision` names, read as a config file, such as
/// `:.lfsconfig`. `None` where it names nothing, or no blob.
pub(super) fn blob(repo: &gix::Repository, revision: &str) -> Result<Option<ConfigList>, GixError> {
    // Like Git, nothing to read where the revision names nothing.
    let Ok(id) = repo.rev_parse_single(revision) else {
        return Ok(None);
    };
    // An object that's missing locally, as in a partial clone, is Git's
    // to fetch.
    let object = id.object().or_gix()?;
    if object.kind != gix::object::Kind::Blob {
        return Ok(None);
    }
    parse(&object.data).map(Some)
}

/// The last value of `key` in the repository's own config file, read
/// now, as `git config --local --get` gives it.
///
/// Unsupported where Git's answer may differ: the file includes another,
/// or `GIT_CONFIG` is set, which Git doesn't allow with `--local`.
pub(super) fn local_value(
    common_dir: &std::path::Path,
    key: &str,
) -> Result<Option<String>, GixError> {
    if std::env::var_os("GIT_CONFIG").is_some() {
        return unsupported(Unsupported::Config);
    }
    let bytes = match std::fs::read(common_dir.join("config")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(e)),
    };
    let key = crate::config::fold_key(key);
    Ok(parse(&bytes)?
        .into_iter()
        .rev()
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v))
}

/// The settings in `GIT_CONFIG_PARAMETERS`, which `git -c` passes on, as
/// `key=value`, or `key` alone for a key without a value.
///
/// gix doesn't read the variable. `None` if it's set but doesn't parse.
pub(super) fn parameters() -> Option<Vec<Vec<u8>>> {
    match std::env::var_os("GIT_CONFIG_PARAMETERS") {
        None => Some(Vec::new()),
        Some(value) => parse_parameters(value.as_encoded_bytes()),
    }
}

/// Parse `GIT_CONFIG_PARAMETERS`: words quoted as by Git's `sq_quote`,
/// separated by spaces. Each is `'key'='value'`, `'key'` alone, or in
/// the older form `'key=value'`.
fn parse_parameters(mut input: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut settings = Vec::new();
    loop {
        input = input.trim_ascii_start();
        if input.is_empty() {
            return Some(settings);
        }
        let mut setting = quoted_word(&mut input)?;
        if let Some(rest) = input.strip_prefix(b"=") {
            input = rest;
            setting.push(b'=');
            if input.first() == Some(&b'\'') {
                setting.extend(quoted_word(&mut input)?);
            }
        }
        settings.push(setting);
    }
}

/// One word quoted as by Git's `sq_quote`, where `'` is written `'\''`
/// and `!` is written `'\!'`, taken from the start of `input`.
fn quoted_word(input: &mut &[u8]) -> Option<Vec<u8>> {
    let mut rest = input.strip_prefix(b"'")?;
    let mut word = Vec::new();
    loop {
        let end = rest.iter().position(|&b| b == b'\'')?;
        word.extend_from_slice(&rest[..end]);
        rest = &rest[end + 1..];
        match rest {
            [b'\\', c @ (b'\'' | b'!'), b'\'', tail @ ..] => {
                word.push(*c);
                rest = tail;
            }
            _ => break,
        }
    }
    *input = rest;
    Some(word)
}

#[cfg(test)]
mod tests {
    use super::super::Gitoxide;
    use super::parse_parameters;
    use crate::backend::{Backend, Shell};
    use crate::config::ConfigScope;
    use crate::tests::commit_helper::{init_repo, run};

    #[test]
    fn lists_config_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        std::fs::write(
            dir.join("included.cfg"),
            "[lfs]\n\turl = https://included.example/\n",
        )
        .unwrap();
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join(".git/config"))
            .unwrap();
        std::io::Write::write_all(
            &mut config,
            concat!(
                "[Remote \"Origin\"]\n",
                "\tURL = https://example.com/r.git\n",
                "\tlfsUrl = \"https://quoted.example/ with space\"\n",
                "[lfs \"https://Host.example/\"]\n",
                "\taccess = basic\n",
                "[core]\n",
                "\tflag\n",
                "\tlong = one \\\n",
                "two\n",
                "\tescaped = \"tab\\there\"\n",
                "[include]\n",
                "\tpath = ../included.cfg\n",
                "[lfs]\n",
                "\tconcurrentTransfers = 3 ; a comment\n",
                "\tconcurrentTransfers = 4\n",
            )
            .as_bytes(),
        )
        .unwrap();
        drop(config);

        let shell = Shell::open(dir).0.config().unwrap();
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        assert_eq!(gitoxide.config().unwrap(), shell);
    }

    #[test]
    fn gets_local_values_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        run(dir, &["config", "lfs.repositoryformatversion", "0"]);
        run(dir, &["config", "--add", "multi.value", "one"]);
        run(dir, &["config", "--add", "multi.value", "two"]);
        run(
            dir,
            &["config", "lfs.https://Host.example/.access", "basic"],
        );
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let shell = Shell::open(dir).0;
        let check = |when: &str| {
            for key in [
                "lfs.repositoryformatversion",
                "LFS.RepositoryFormatVersion",
                "multi.value",
                "lfs.https://Host.example/.access",
                "lfs.https://host.example/.access",
                "nothing.here",
                "nosection",
            ] {
                assert_eq!(
                    gitoxide.config_get(&ConfigScope::Local, key).unwrap(),
                    shell.config_get(&ConfigScope::Local, key).unwrap(),
                    "{key} {when}"
                );
            }
        };
        check("at first");
        // Read again, not from what was opened.
        gitoxide
            .config_set(&ConfigScope::Local, "lfs.repositoryformatversion", "1")
            .unwrap();
        check("after a change");
    }

    #[test]
    fn parses_git_config_parameters() {
        let parsed = |s: &str| {
            parse_parameters(s.as_bytes()).map(|v| {
                v.iter()
                    .map(|w| String::from_utf8_lossy(w).into_owned())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(parsed(""), Some(vec![]));
        assert_eq!(
            parsed("'lfs.url'='https://x/' 'core.flag' 'a.b'= 'old.style=v'"),
            Some(vec![
                "lfs.url=https://x/".into(),
                "core.flag".into(),
                "a.b=".into(),
                "old.style=v".into()
            ])
        );
        assert_eq!(
            parsed(r"'a.b'='it'\''s'\!''"),
            Some(vec!["a.b=it's!".into()])
        );
        assert_eq!(parsed("'unterminated"), None);
        assert_eq!(parsed("bare"), None);
    }

    #[test]
    fn reads_lfsconfig_as_git_does() {
        let tmp = init_repo();
        let dir = tmp.path();
        let lfsconfig = dir.join(".lfsconfig");
        std::fs::write(
            &lfsconfig,
            "[lfs]\n\turl = https://lfsconfig.example/\n[remote \"Origin\"]\n\tlfsurl = x\n",
        )
        .unwrap();
        let (gitoxide, _) = Gitoxide::open(dir).unwrap();
        let shell = Shell::open(dir).0;
        assert_eq!(
            gitoxide.config_file(&lfsconfig).unwrap(),
            shell.config_file(&lfsconfig).unwrap()
        );
        for revision in [":.lfsconfig", "HEAD:.lfsconfig", "HEAD", "nothing"] {
            assert_eq!(
                gitoxide.config_blob(revision).unwrap(),
                shell.config_blob(revision).unwrap(),
                "{revision} before adding"
            );
        }
        crate::tests::commit_helper::run(dir, &["add", ".lfsconfig"]);
        crate::tests::commit_helper::run(dir, &["commit", "-qm", "lfsconfig"]);
        for revision in [":.lfsconfig", "HEAD:.lfsconfig", "HEAD"] {
            assert_eq!(
                gitoxide.config_blob(revision).unwrap(),
                shell.config_blob(revision).unwrap(),
                "{revision} after committing"
            );
        }
    }
}
