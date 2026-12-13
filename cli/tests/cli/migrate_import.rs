//! `t-migrate-import.sh`.
//!
//! Where the shell tests check that a `.gitattributes` line matches, these
//! check the whole line. Where they check that an object isn't stored with
//! some size, these check that it isn't stored at all.

use crate::harness::{Repo, Run, Test, oid};
use crate::migrate_fixtures::{self as fixtures, Attrs};

const MD: &str = "*.md filter=lfs diff=lfs merge=lfs -text";
const TXT: &str = "*.txt filter=lfs diff=lfs merge=lfs -text";

/// Run `git lfs migrate import` with `args`, with stderr merged into
/// stdout.
fn import(repo: &Repo, args: &[&str]) -> Run {
    repo.lfs_command()
        .args(["migrate", "import"])
        .args(args)
        .merged()
        .run()
}

/// The object ID of the contents of `path` at `rev`.
fn oid_at(repo: &Repo, rev: &str, path: &str) -> String {
    oid(repo.blob(rev, path).expect("no such blob"))
}

/// The lines of `.gitattributes` at `rev`, sorted, or `None` if there's
/// no such file.
fn attrs(repo: &Repo, rev: &str) -> Option<Vec<String>> {
    let blob = repo.blob(rev, ".gitattributes")?;
    let mut lines: Vec<String> = blob.lines().map(str::to_owned).collect();
    lines.sort();
    Some(lines)
}

/// Check that `.gitattributes` at `rev` has exactly `lines`, in any order.
#[track_caller]
fn assert_attrs(repo: &Repo, rev: &str, lines: &[&str]) {
    let mut expected: Vec<&str> = lines.to_vec();
    expected.sort();
    assert_eq!(
        attrs(repo, rev).expect("no .gitattributes"),
        expected,
        "{rev}"
    );
}

/// Check that there's no `.gitattributes` at `rev`.
#[track_caller]
fn refute_attrs(repo: &Repo, rev: &str) {
    assert_eq!(attrs(repo, rev), None, "{rev}");
}

/// Check that `ref` points where it did, at `before`.
#[track_caller]
fn assert_ref_unmoved(repo: &Repo, rev: &str, before: &str) {
    assert_eq!(repo.rev_parse(rev), before, "{rev} moved");
}

#[test]
fn migrate_import_default_branch() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let md = oid_at(&repo, "main", "a.md");
    let txt = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");

    import(&repo, &[]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md, 140);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 120);
    repo.assert_local_object(&md, 140);
    repo.assert_local_object(&txt, 120);
    repo.refute_local_object(&md_feature);
    assert_attrs(&repo, "refs/heads/main", &[MD, TXT]);
    refute_attrs(&repo, "refs/heads/my-feature");
    let hook = std::fs::read_to_string(repo.git_dir().join("hooks/pre-push")).unwrap();
    assert!(hook.contains("git-lfs"), "{hook}");
}

/// The shell test's fixture isn't bare: it just runs with `--everything`.
#[test]
fn migrate_import_bare_repository() {
    let t = Test::new();
    let repo = fixtures::multiple_remote_branches(&t);
    import(&repo, &["--everything"]).ok();
}

#[test]
fn migrate_import_given_branch() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let md = oid_at(&repo, "main", "a.md");
    let txt = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");

    import(&repo, &["my-feature"]).ok();

    repo.assert_pointer("refs/heads/my-feature", "a.md", &md_feature, 30);
    repo.assert_pointer("refs/heads/my-feature", "a.txt", &txt, 120);
    repo.assert_pointer("refs/heads/main", "a.md", &md, 140);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 120);
    repo.assert_local_object(&md, 140);
    repo.assert_local_object(&md_feature, 30);
    repo.assert_local_object(&txt, 120);
    assert_attrs(&repo, "refs/heads/main", &[MD, TXT]);
    assert_attrs(&repo, "refs/heads/my-feature", &[MD, TXT]);
}

#[test]
fn migrate_import_default_branch_with_filter() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let md = oid_at(&repo, "main", "a.md");
    let txt = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");

    import(&repo, &["--include", "*.md"]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md, 140);
    repo.refute_pointer("refs/heads/main", "a.txt");
    repo.assert_local_object(&md, 140);
    repo.refute_local_object(&txt);
    repo.refute_local_object(&md_feature);
    assert_attrs(&repo, "refs/heads/main", &[MD]);
    refute_attrs(&repo, "refs/heads/my-feature");
}

#[test]
fn migrate_import_given_branch_with_filter() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let md = oid_at(&repo, "main", "a.md");
    let txt = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");

    import(&repo, &["--include", "*.md", "my-feature"]).ok();

    repo.assert_pointer("refs/heads/my-feature", "a.md", &md_feature, 30);
    repo.assert_pointer("refs/heads/my-feature~1", "a.md", &md, 140);
    repo.refute_pointer("refs/heads/my-feature", "a.txt");
    repo.assert_local_object(&md, 140);
    repo.assert_local_object(&md_feature, 30);
    repo.refute_local_object(&txt);
    assert_attrs(&repo, "refs/heads/main", &[MD]);
    assert_attrs(&repo, "refs/heads/my-feature", &[MD]);
}

#[test]
fn migrate_import_git_objects_symlink() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let other = t.dir().join("other");
    std::fs::create_dir(&other).unwrap();
    let objects = repo.path().join(".git/objects");
    std::fs::rename(&objects, other.join("objects")).unwrap();
    std::os::unix::fs::symlink("../../other/objects", &objects).unwrap();
    let md = oid_at(&repo, "main", "a.md");
    let txt = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");

    import(&repo, &[]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md, 140);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 120);
    repo.assert_local_object(&md, 140);
    repo.assert_local_object(&txt, 120);
    repo.refute_local_object(&md_feature);
}

#[test]
fn migrate_import_default_branch_exclude_remote_refs() {
    let t = Test::new();
    let repo = fixtures::single_remote_branch(&t);
    let remote = "refs/remotes/origin/main";
    let md_remote = oid_at(&repo, remote, "a.md");
    let txt_remote = oid_at(&repo, remote, "a.txt");
    let md = oid_at(&repo, "main", "a.md");
    let txt = oid_at(&repo, "main", "a.txt");
    let remote_before = repo.rev_parse(remote);

    import(&repo, &[]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md, 50);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 30);
    repo.assert_local_object(&md, 50);
    repo.assert_local_object(&txt, 30);
    repo.refute_local_object(&md_remote);
    repo.refute_local_object(&txt_remote);
    assert_attrs(&repo, "refs/heads/main", &[MD, TXT]);
    refute_attrs(&repo, remote);
    assert_ref_unmoved(&repo, remote, &remote_before);
}

#[test]
fn migrate_import_given_branch_exclude_remote_refs() {
    let t = Test::new();
    let repo = fixtures::multiple_remote_branches(&t);
    let remote = "refs/remotes/origin/main";
    let md_main = oid_at(&repo, "main", "a.md");
    let md_remote = oid_at(&repo, remote, "a.md");
    let md_feature = oid_at(&repo, "my-feature", "a.md");
    let txt_main = oid_at(&repo, "main", "a.txt");
    let txt_remote = oid_at(&repo, remote, "a.txt");
    let txt_feature = oid_at(&repo, "my-feature", "a.txt");

    import(&repo, &["my-feature"]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md_main, 21);
    repo.assert_pointer("refs/heads/my-feature", "a.md", &md_feature, 31);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt_main, 20);
    repo.assert_pointer("refs/heads/my-feature", "a.txt", &txt_feature, 30);
    repo.assert_local_object(&md_feature, 31);
    repo.assert_local_object(&md_main, 21);
    repo.assert_local_object(&txt_feature, 30);
    repo.assert_local_object(&txt_main, 20);
    repo.refute_local_object(&md_remote);
    repo.refute_local_object(&txt_remote);
    assert_attrs(&repo, "refs/heads/main", &[MD, TXT]);
    refute_attrs(&repo, remote);
    assert_attrs(&repo, "refs/heads/my-feature", &[MD, TXT]);
}

/// Without `--skip-fetch`, the remote refs are fetched first, so what the
/// remote already has isn't rewritten even if the local copy of its ref is
/// gone.
#[test]
fn migrate_import_fetches_remote_refs_first() {
    let t = Test::new();
    let repo = fixtures::single_remote_branch(&t);
    let remote = "refs/remotes/origin/main";
    let md_main = oid_at(&repo, "main", "a.md");
    let pushed = repo.rev_parse(remote);
    repo.git(["update-ref", "-d", remote]).ok();

    import(&repo, &[]).ok();

    assert_eq!(repo.rev_parse(remote), pushed);
    repo.assert_pointer("refs/heads/main", "a.md", &md_main, 50);
    let blob = repo.git(["cat-file", "-p", &format!("{pushed}:a.md")]).ok();
    assert!(!blob.stdout().starts_with("version "), "{blob}");
    // The pushed commit is still in the history of `main`.
    repo.git(["merge-base", "--is-ancestor", &pushed, "main"])
        .ok();
}

#[test]
fn migrate_import_given_ref_skip_fetch() {
    let t = Test::new();
    let repo = fixtures::single_remote_branch(&t);
    let remote = "refs/remotes/origin/main";
    let md_main = oid_at(&repo, "main", "a.md");
    let md_remote = oid_at(&repo, remote, "a.md");
    let txt_main = oid_at(&repo, "main", "a.txt");
    let txt_remote = oid_at(&repo, remote, "a.txt");
    repo.git(["tag", "pseudo-remote", &repo.rev_parse(remote)])
        .ok();
    // Without the remote ref, and without fetching it again, nothing is
    // excluded.
    repo.git(["update-ref", "-d", remote]).ok();

    import(&repo, &["--skip-fetch"]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md_main, 50);
    repo.assert_pointer("pseudo-remote", "a.md", &md_remote, 140);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt_main, 30);
    repo.assert_pointer("pseudo-remote", "a.txt", &txt_remote, 120);
    repo.assert_local_object(&md_main, 50);
    repo.assert_local_object(&txt_main, 30);
    repo.assert_local_object(&md_remote, 140);
    repo.assert_local_object(&txt_remote, 120);
    assert_attrs(&repo, "refs/heads/main", &[MD, TXT]);
    assert_attrs(&repo, "pseudo-remote", &[MD, TXT]);
}

/// Check that `migrate import --everything` follows the tag `v1.0.0` from
/// [`fixtures::single_local_branch_with_tags`].
fn assert_tag_follows(annotated: bool) {
    let t = Test::new();
    let repo = fixtures::single_local_branch_with_tags(&t, annotated);
    let txt = oid_at(&repo, "main", "a.txt");

    import(&repo, &["--everything"]).ok();

    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 2);
    repo.assert_local_object(&txt, 2);
    let tags = repo.git(["tag", "--points-at", "HEAD"]).ok();
    assert_eq!(tags.stdout(), "v1.0.0\n", "{tags}");
}

#[test]
fn migrate_import_un_annotated_tags() {
    assert_tag_follows(false);
}

#[test]
fn migrate_import_annotated_tags() {
    assert_tag_follows(true);
}

/// An annotated tag follows its commit when only the branch is named, and a tag
/// of that tag does too. Both keep their messages.
#[test]
fn migrate_import_annotated_tags_outside_the_walk() {
    let t = Test::new();
    let repo = fixtures::single_local_branch_with_tags(&t, true);
    repo.git(["tag", "outer", "-m", "of a tag", "v1.0.0"]).ok();

    import(&repo, &["--include=*.txt", "main"]).ok();

    let head = repo.rev_parse("main");
    for (tag, message) in [("v1.0.0", "v1.0.0"), ("outer", "of a tag")] {
        assert_eq!(repo.rev_parse(&format!("{tag}^{{commit}}")), head, "{tag}");
        let kind = repo.git(["cat-file", "-t", tag]).ok();
        assert_eq!(kind.stdout(), "tag\n", "{tag}");
        let shown = repo
            .git(["tag", "-l", "--format=%(contents:subject)", tag])
            .ok();
        assert_eq!(shown.stdout(), format!("{message}\n"), "{tag}");
    }
    // `outer` points at the new `v1.0.0`, not straight at the commit.
    repo.git(["cat-file", "-p", "outer"])
        .ok()
        .has(&format!("object {}", repo.rev_parse("v1.0.0")));
}

/// The oids of `a.md` and `a.txt` on `main`, `origin/main`, and
/// `my-feature` of [`fixtures::multiple_remote_branches`].
struct RemoteBranchOids {
    md_main: String,
    md_remote: String,
    md_feature: String,
    txt_main: String,
    txt_remote: String,
    txt_feature: String,
}

impl RemoteBranchOids {
    fn new(repo: &Repo) -> Self {
        let remote = "refs/remotes/origin/main";
        Self {
            md_main: oid_at(repo, "main", "a.md"),
            md_remote: oid_at(repo, remote, "a.md"),
            md_feature: oid_at(repo, "my-feature", "a.md"),
            txt_main: oid_at(repo, "main", "a.txt"),
            txt_remote: oid_at(repo, remote, "a.txt"),
            txt_feature: oid_at(repo, "my-feature", "a.txt"),
        }
    }
}

/// Check that migrating `my-feature` but not `main`, with `args`, migrated
/// only the commit on `my-feature`.
fn assert_feature_only(args: &[&str]) {
    let t = Test::new();
    let repo = fixtures::multiple_remote_branches(&t);
    let oids = RemoteBranchOids::new(&repo);
    let main = repo.rev_parse("main");

    import(&repo, args).ok();

    repo.assert_pointer("refs/heads/my-feature", "a.md", &oids.md_feature, 31);
    repo.assert_pointer("refs/heads/my-feature", "a.txt", &oids.txt_feature, 30);
    repo.assert_local_object(&oids.md_feature, 31);
    repo.refute_local_object(&oids.md_main);
    repo.assert_local_object(&oids.txt_feature, 30);
    repo.refute_local_object(&oids.txt_main);
    repo.refute_local_object(&oids.md_remote);
    repo.refute_local_object(&oids.txt_remote);
    assert_ref_unmoved(&repo, "main", &main);
    refute_attrs(&repo, "refs/heads/main");
    refute_attrs(&repo, "refs/remotes/origin/main");
    assert_attrs(&repo, "refs/heads/my-feature", &[MD, TXT]);
}

#[test]
fn migrate_import_include_exclude_ref() {
    assert_feature_only(&[
        "--include-ref=refs/heads/my-feature",
        "--exclude-ref=refs/heads/main",
    ]);
}

#[test]
fn migrate_import_include_exclude_ref_args() {
    assert_feature_only(&["my-feature", "^main"]);
}

#[test]
fn migrate_import_include_exclude_ref_with_filter() {
    let t = Test::new();
    let repo = fixtures::multiple_remote_branches(&t);
    let oids = RemoteBranchOids::new(&repo);

    import(
        &repo,
        &[
            "--include=*.txt",
            "--include-ref=refs/heads/my-feature",
            "--exclude-ref=refs/heads/main",
        ],
    )
    .ok();

    repo.assert_pointer("refs/heads/my-feature", "a.txt", &oids.txt_feature, 30);
    repo.refute_pointer("refs/heads/my-feature", "a.md");
    repo.refute_local_object(&oids.md_feature);
    repo.refute_local_object(&oids.md_main);
    repo.assert_local_object(&oids.txt_feature, 30);
    repo.refute_local_object(&oids.txt_main);
    repo.refute_local_object(&oids.md_remote);
    repo.refute_local_object(&oids.txt_remote);
    refute_attrs(&repo, "refs/heads/main");
    refute_attrs(&repo, "refs/remotes/origin/main");
    assert_attrs(&repo, "refs/heads/my-feature", &[TXT]);
}

#[test]
fn migrate_import_invalid_ref() {
    let t = Test::new();
    let repo = t.init("migrate-import-invalid-ref");
    repo.git(["commit", "--allow-empty", "-m", "initial commit"])
        .ok();
    import(&repo, &["--yes", "jibberish"])
        .fails()
        .has("can't resolve ref");
}

/// Check that `--above 121B` migrates `name`, 140 bytes, but not `a.txt`,
/// 120 bytes, from [`fixtures::single_local_branch_untracked`], and tracks
/// it by its path.
fn assert_above(name: &str) {
    let t = Test::new();
    let repo = fixtures::single_local_branch_untracked(&t, name);
    let big = oid_at(&repo, "main", name);
    let txt = oid_at(&repo, "main", "a.txt");

    import(&repo, &["--above", "121B"]).ok();

    repo.assert_local_object(&big, 140);
    repo.assert_pointer("refs/heads/main", name, &big, 140);
    repo.refute_pointer("refs/heads/main", "a.txt");
    repo.refute_local_object(&txt);
    let line = format!("/{name} filter=lfs diff=lfs merge=lfs -text");
    assert_attrs(&repo, "refs/heads/main", &[&line]);
    repo.git(["check-attr", "filter", "--", "a.txt"])
        .ok()
        .has("filter: unspecified");
}

#[test]
fn migrate_import_above() {
    assert_above("a.md");
}

#[test]
fn migrate_import_above_without_extension() {
    assert_above("just-b");
}

/// `b.txt` sorts after `a.txt`, so a pattern from it mustn't match `a.txt`
/// too.
#[test]
fn migrate_import_above_with_multiple_files() {
    assert_above("b.txt");
}

#[test]
fn migrate_import_above_with_include_or_exclude() {
    let t = Test::new();
    let repo = fixtures::single_local_branch_untracked(&t, "a.md");
    let main = repo.rev_parse("main");
    for args in [
        &["--above", "121B", "--include", "*.md"][..],
        &["--above", "121B", "--exclude", "*.txt"],
        &["--above", "121B", "--fixup"],
    ] {
        import(&repo, args).fails();
    }
    assert_ref_unmoved(&repo, "main", &main);
}

#[test]
fn migrate_import_existing_gitattributes() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_gitattrs(&t, Attrs::Plain);
    let txt = oid_at(&repo, "main", "a.txt");

    import(
        &repo,
        &["--yes", "--include-ref=refs/heads/main", "--include=*.txt"],
    )
    .ok();

    repo.assert_local_object(&txt, 120);
    let main = repo.blob("refs/heads/main", ".gitattributes");
    assert_eq!(
        main.as_deref(),
        Some(
            "*.txt filter=lfs diff=lfs merge=lfs -text\n\
             *.other filter=lfs diff=lfs merge=lfs -text\n"
        )
    );
    let prev = repo.blob("refs/heads/main^1", ".gitattributes");
    assert_eq!(
        prev.as_deref(),
        Some("*.txt filter=lfs diff=lfs merge=lfs -text\n")
    );
}

#[test]
fn migrate_import_exclude_with_existing_gitattributes() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_gitattrs(&t, Attrs::Plain);
    let txt = oid_at(&repo, "main", "a.txt");

    import(
        &repo,
        &[
            "--yes",
            "--include-ref=refs/heads/main",
            "--include=*.txt",
            "--exclude=*.bin",
        ],
    )
    .ok();

    repo.assert_local_object(&txt, 120);
    let main = repo.blob("refs/heads/main", ".gitattributes");
    assert_eq!(
        main.as_deref(),
        Some(
            "*.txt filter=lfs diff=lfs merge=lfs -text\n\
             *.other filter=lfs diff=lfs merge=lfs -text\n\
             *.bin !text -filter -merge -diff\n"
        )
    );
    let prev = repo.blob("refs/heads/main^1", ".gitattributes");
    assert_eq!(
        prev.as_deref(),
        Some(
            "*.txt filter=lfs diff=lfs merge=lfs -text\n\
             *.bin !text -filter -merge -diff\n"
        )
    );
}

#[test]
fn migrate_import_existing_gitattributes_with_different_permissions() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_gitattrs(&t, Attrs::Executable);
    let txt = oid_at(&repo, "main", "a.txt");
    assert!(fixtures::is_executable(&repo, ".gitattributes"));

    import(
        &repo,
        &["--yes", "--include-ref=refs/heads/main", "--include=*.txt"],
    )
    .ok();

    assert!(!fixtures::is_executable(&repo, ".gitattributes"));
    repo.assert_local_object(&txt, 120);
    let main = repo.blob("refs/heads/main", ".gitattributes");
    assert_eq!(
        main.as_deref(),
        Some(
            "*.txt filter=lfs diff=lfs merge=lfs -text\n\
             *.other filter=lfs diff=lfs merge=lfs -text\n"
        )
    );
    let prev = repo.blob("refs/heads/main^1", ".gitattributes");
    assert_eq!(
        prev.as_deref(),
        Some("*.txt filter=lfs diff=lfs merge=lfs -text\n")
    );
    let tree = repo.git(["ls-tree", "refs/heads/main"]).ok().stdout();
    let modes: Vec<&str> = tree.lines().map(|l| &l[..6]).collect();
    assert_eq!(modes, ["100644", "100644"], "{tree}");
}

#[test]
fn migrate_import_existing_gitattributes_symlink() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_gitattrs(&t, Attrs::Link);
    let main = repo.rev_parse("main");

    import(
        &repo,
        &["--yes", "--include-ref=refs/heads/main", "--include=*.txt"],
    )
    .fails()
    .has("expected '.gitattributes' to be a file, got a symbolic link");

    assert_ref_unmoved(&repo, "main", &main);
    let tree = repo
        .git(["ls-tree", "main", "--", ".gitattributes"])
        .ok()
        .stdout();
    assert!(tree.starts_with("120000 blob "), "{tree}");
}

#[test]
fn migrate_import_identical_contents_different_permissions() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    repo.write("foo.dat", "foo\n");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "add file"]).ok();
    fixtures::make_executable(&repo, "foo.dat");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "make file executable"]).ok();
    assert!(fixtures::is_executable(&repo, "foo.dat"));

    import(&repo, &["--everything", "--include=*.dat"]).ok();

    assert!(fixtures::is_executable(&repo, "foo.dat"));
    let tree = repo.git(["ls-tree", "main", "--", "foo.dat"]).ok().stdout();
    assert!(tree.starts_with("100755 blob "), "{tree}");
    let before = repo
        .git(["ls-tree", "main~1", "--", "foo.dat"])
        .ok()
        .stdout();
    assert!(before.starts_with("100644 blob "), "{before}");
}

#[test]
fn migrate_import_tags_with_same_name_as_branches() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    repo.write("hello.dat", "hello");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "add file"]).ok();
    repo.git(["branch", "foo"]).ok();
    repo.git(["tag", "foo"]).ok();
    repo.git(["tag", "bar"]).ok();

    import(&repo, &["--everything", "--include=*.dat"]).ok();

    let branch = repo.rev_parse("refs/heads/foo");
    assert_eq!(branch, repo.rev_parse("refs/tags/foo"));
    assert_eq!(branch, repo.rev_parse("refs/tags/bar"));
    repo.assert_pointer("refs/heads/foo", "hello.dat", &oid("hello"), 5);
}

/// The fixture made bare, unlike the other test of this name.
#[test]
fn migrate_import_bare_repository_made_bare() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let md = oid_at(&repo, "main", "a.md");
    let repo = fixtures::make_bare(&t, repo);

    import(&repo, &["--include-ref=main"]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md, 140);
    repo.assert_local_object(&md, 140);
}

#[test]
fn migrate_import_nested_sub_trees_no_filter() {
    let t = Test::new();
    let repo = fixtures::single_local_branch_deep_trees(&t);
    let txt = oid_at(&repo, "main", "foo/bar/baz/a.txt");

    import(&repo, &["--everything"]).ok();

    repo.assert_pointer("main", "foo/bar/baz/a.txt", &txt, 120);
    repo.assert_local_object(&txt, 120);
}

#[test]
fn migrate_import_prefix_includes() {
    for include in ["foo/bar/baz/**", "foo/**/baz/a.txt", "*.txt"] {
        let t = Test::new();
        let repo = fixtures::single_local_branch_deep_trees(&t);
        let txt = oid_at(&repo, "main", "foo/bar/baz/a.txt");

        import(&repo, &[&format!("--include={include}")]).ok();

        repo.assert_local_object(&txt, 120);
    }
}

#[test]
fn migrate_import_everything() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let txt = oid_at(&repo, "main", "a.txt");
    let md = oid_at(&repo, "main", "a.md");
    let md_feature = oid_at(&repo, "my-feature", "a.md");

    import(&repo, &["--everything"]).ok();

    repo.assert_pointer("main", "a.txt", &txt, 120);
    repo.assert_pointer("main", "a.md", &md, 140);
    repo.assert_pointer("my-feature", "a.md", &md_feature, 30);
}

#[test]
fn migrate_import_ambiguous_reference() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    // A tag named like the object ID of HEAD.
    let head = repo.rev_parse("HEAD");
    repo.git(["tag", &head]).ok();

    import(&repo, &["--everything"]).ok();
}

#[test]
fn migrate_import_everything_with_args() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let run = import(&repo, &["--everything", "main"]).fails();
    assert_eq!(
        run.stdout().trim_end(),
        "Cannot use --everything with explicit reference arguments",
        "{run}"
    );
}

#[test]
fn migrate_import_everything_with_include_ref() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let run = import(&repo, &["--everything", "--include-ref=refs/heads/main"]).fails();
    assert_eq!(
        run.stdout().trim_end(),
        "Cannot use --everything with --include-ref or --exclude-ref",
        "{run}"
    );
}

#[test]
fn migrate_import_everything_with_exclude_ref() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let run = import(&repo, &["--everything", "--exclude-ref=refs/heads/main"]).fails();
    assert_eq!(
        run.stdout().trim_end(),
        "Cannot use --everything with --include-ref or --exclude-ref",
        "{run}"
    );
}

#[test]
fn migrate_import_everything_and_include_with_glob_pattern() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let md_main = oid_at(&repo, "main", "a.md");
    let txt_main = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");
    let txt_feature = oid_at(&repo, "my-feature", "a.txt");
    let head = repo.rev_parse("HEAD");

    import(
        &repo,
        &["--verbose", "--everything", "--include=*.[mM][dD]", "--yes"],
    )
    .ok()
    .has(&format!("  commit {head}: a.md"));

    repo.assert_pointer("refs/heads/main", "a.md", &md_main, 140);
    repo.assert_pointer("refs/heads/my-feature", "a.md", &md_feature, 30);
    repo.assert_local_object(&md_main, 140);
    repo.assert_local_object(&md_feature, 30);
    repo.refute_local_object(&txt_main);
    repo.refute_local_object(&txt_feature);
}

#[test]
fn migrate_import_everything_with_tag_pointing_to_tag() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let md_main = oid_at(&repo, "main", "a.md");
    let txt_main = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");
    let txt_feature = oid_at(&repo, "my-feature", "a.txt");
    repo.git(["tag", "-a", "-m", "abc", "abc", "refs/heads/main"])
        .ok();
    repo.git(["tag", "-a", "-m", "def", "def", "refs/tags/abc"])
        .ok();
    let head = repo.rev_parse("HEAD");

    import(
        &repo,
        &["--verbose", "--everything", "--include=*.[mM][dD]", "--yes"],
    )
    .ok()
    .has(&format!("  commit {head}: a.md"));

    repo.assert_pointer("refs/heads/main", "a.md", &md_main, 140);
    repo.assert_pointer("refs/tags/abc", "a.md", &md_main, 140);
    repo.assert_pointer("refs/tags/def", "a.md", &md_main, 140);
    repo.assert_pointer("refs/heads/my-feature", "a.md", &md_feature, 30);
    // `--points-at` lists the tag itself too.
    let at_abc = repo.git(["tag", "--points-at", "refs/tags/abc"]).ok();
    assert!(at_abc.stdout().lines().any(|l| l == "def"), "{at_abc}");
    let at_def = repo.git(["tag", "--points-at", "refs/tags/def"]).ok();
    assert!(!at_def.stdout().lines().any(|l| l == "abc"), "{at_def}");
    repo.assert_local_object(&md_main, 140);
    repo.assert_local_object(&md_feature, 30);
    repo.refute_local_object(&txt_main);
    repo.refute_local_object(&txt_feature);
}

#[test]
fn migrate_import_nested_sub_trees_and_include_with_wildcard() {
    let t = Test::new();
    let repo = fixtures::single_local_branch_deep_trees(&t);
    let txt = oid_at(&repo, "main", "foo/bar/baz/a.txt");

    import(&repo, &["--include=**/*ar/**"]).ok();

    repo.assert_pointer("refs/heads/main", "foo/bar/baz/a.txt", &txt, 120);
    repo.assert_local_object(&txt, 120);
}

#[test]
fn migrate_import_handle_copies_of_files() {
    let t = Test::new();
    let repo = fixtures::single_local_branch_deep_trees(&t);
    std::fs::copy(
        repo.path().join("foo/bar/baz/a.txt"),
        repo.path().join("a.txt"),
    )
    .unwrap();
    repo.git(["add", "a.txt"]).ok();
    repo.git(["commit", "-m", "duplicated file"]).ok();
    let txt = oid_at(&repo, "main", "foo/bar/baz/a.txt");
    let root = repo.blob("main", "a.txt");

    import(&repo, &["--include=foo/**"]).ok();

    repo.assert_pointer("refs/heads/main", "foo/bar/baz/a.txt", &txt, 120);
    repo.assert_local_object(&txt, 120);
    // a.txt isn't under foo, so it stays out of LFS.
    assert_eq!(repo.blob("main", "a.txt"), root);
}

/// Check that `--include=*.txt` migrates the files that end in `.txt`, but
/// not `bar.txt/b.md`, with `lfs.pathFilterCacheSize` set to `cache`.
fn assert_filter_matches_files_only(cache: Option<&str>) {
    let t = Test::new();
    let repo = fixtures::single_local_branch_same_file_tree_ext(&t);
    let txt_root = oid_at(&repo, "main", "a.txt");
    let txt_foo = oid_at(&repo, "main", "foo/a.txt");
    let md_bar = oid_at(&repo, "main", "bar.txt/b.md");
    let txt_bar = oid_at(&repo, "main", "bar.txt/b.txt");
    if let Some(cache) = cache {
        repo.git(["config", "lfs.pathFilterCacheSize", cache]).ok();
    }

    import(&repo, &["--include=*.txt"]).ok();

    repo.assert_local_object(&txt_root, 120);
    repo.assert_local_object(&txt_foo, 120);
    repo.assert_local_object(&txt_bar, 120);
    repo.refute_local_object(&md_bar);
    repo.refute_pointer("main", "bar.txt/b.md");
}

#[test]
fn migrate_import_filter_matches_files_only_path_cache_settings() {
    assert_filter_matches_files_only(None);
    for cache in ["none", "1", "2", "unlimited", "not valid"] {
        assert_filter_matches_files_only(Some(cache));
    }
}

/// Every commit reachable from a ref, in `git log` order.
fn all_commits(repo: &Repo) -> Vec<String> {
    let log = repo.git(["log", "--all", "--pretty=format:%H"]).ok();
    log.stdout().lines().map(str::to_owned).collect()
}

#[test]
fn migrate_import_object_map() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let map = t.dir().join("object-map.txt");
    let old = all_commits(&repo);

    import(
        &repo,
        &["--everything", "--object-map", map.to_str().unwrap()],
    )
    .ok();

    let new = all_commits(&repo);
    let mut expected: Vec<String> = old
        .iter()
        .zip(&new)
        .map(|(old, new)| format!("{old},{new}"))
        .collect();
    expected.sort();
    let contents = std::fs::read_to_string(&map).unwrap();
    let mut actual: Vec<&str> = contents.lines().collect();
    actual.sort();
    assert_eq!(actual, expected);
    assert_ne!(old, new);
}

#[test]
fn migrate_import_include_with_space() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_space(&t);
    let txt = oid_at(&repo, "main", "a file.txt");

    import(&repo, &["--include", "a file.txt"]).ok();

    repo.assert_pointer("refs/heads/main", "a file.txt", &txt, 50);
    let attrs = repo.read(".gitattributes");
    assert_eq!(attrs.matches("a[[:space:]]file.txt").count(), 1, "{attrs}");
}

#[test]
fn migrate_import_handle_symbolic_link() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_symlink(&t);
    let txt = oid_at(&repo, "main", "a.txt");
    let link = oid_at(&repo, "main", "link.txt");

    import(&repo, &["--include=*.txt"]).ok();

    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 120);
    repo.assert_local_object(&txt, 120);
    // link.txt is a symbolic link, so it stays out of LFS.
    repo.refute_local_object(&link);
    let tree = repo
        .git(["ls-tree", "main", "--", "link.txt"])
        .ok()
        .stdout();
    assert!(tree.starts_with("120000 blob "), "{tree}");
    assert_eq!(repo.blob("main", "link.txt").as_deref(), Some("a.txt"));
}

#[test]
fn migrate_import_commit_allow_empty() {
    let t = Test::new();
    let repo = t.init("migrate---allow-empty");
    repo.git(["commit", "--allow-empty", "-m", "initial commit"])
        .ok();
    let head = repo.rev_parse("HEAD");

    import(&repo, &["--everything"]).ok();

    assert_ref_unmoved(&repo, "HEAD", &head);
}

#[test]
fn migrate_import_multiple_remotes() {
    let t = Test::new();
    let repo = fixtures::multiple_remotes(&t);
    let main = repo.rev_parse("main");

    import(&repo, &[]).ok();

    assert_ref_unmoved(&repo, "main", &main);
}

/// Check that `migrate import --everything` with `answer` on stdin refuses
/// to migrate the dirty working tree of
/// [`fixtures::local_branch_with_dirty_copy`], asking `prompts` times.
fn assert_dirty_refused(answer: &str, prompts: usize) {
    let t = Test::new();
    let repo = fixtures::local_branch_with_dirty_copy(&t);
    let main = repo.rev_parse("main");

    let run = repo
        .lfs_command()
        .args(["migrate", "import", "--everything"])
        .stdin(answer)
        .merged()
        .run()
        .has("working copy must not be dirty");
    let asked = run
        .output()
        .matches("override changes in your working copy")
        .count();
    assert_eq!(asked, prompts, "{run}");

    assert_ref_unmoved(&repo, "main", &main);
}

#[test]
fn migrate_import_dirty_copy_default_negative_answer() {
    assert_dirty_refused("\n", 1);
}

#[test]
fn migrate_import_dirty_copy_negative_answer() {
    assert_dirty_refused("n\n", 1);
}

#[test]
fn migrate_import_dirty_copy_unknown_then_negative_answer() {
    assert_dirty_refused("x\nn\n", 2);
}

#[test]
fn migrate_import_dirty_copy_positive_answer() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_dirty_copy(&t);
    let txt = oid("a.txt");

    repo.lfs_command()
        .args(["migrate", "import", "--everything"])
        .stdin("y\n")
        .merged()
        .run()
        .ok()
        .has("changes in your working copy will be overridden ...");

    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 5);
    repo.assert_local_object(&txt, 5);
}

#[test]
fn migrate_import_non_standard_refs() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches_non_standard(&t);
    let md = oid_at(&repo, "main", "a.md");
    let txt = oid_at(&repo, "main", "a.txt");
    let md_feature = oid_at(&repo, "my-feature", "a.md");

    import(&repo, &["--everything"]).ok();

    repo.assert_pointer("refs/heads/main", "a.md", &md, 140);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 120);
    repo.assert_pointer("refs/pull/1/base", "a.md", &md, 140);
    repo.assert_pointer("refs/pull/1/base", "a.txt", &txt, 120);
    repo.assert_pointer("refs/heads/my-feature", "a.md", &md_feature, 30);
    repo.assert_pointer("refs/heads/my-feature", "a.txt", &txt, 120);
    repo.assert_pointer("refs/pull/1/head", "a.md", &md_feature, 30);
    repo.assert_pointer("refs/pull/1/head", "a.txt", &txt, 120);
    repo.assert_local_object(&md, 140);
    repo.assert_local_object(&txt, 120);
    repo.assert_local_object(&md_feature, 30);
}

/// `--everything` leaves the notes and the stash where they were. They
/// aren't history to rewrite.
#[test]
fn migrate_import_everything_leaves_notes_and_stash() {
    let t = Test::new();
    let repo = t.init("migrate-notes-and-stash");
    repo.write("a.bin", "binary data\n");
    commit_files(&repo, "initial commit");
    repo.git(["notes", "add", "-m", "a note"]).ok();
    repo.write("a.bin", "stashed change\n");
    repo.git(["stash"]).ok();
    let main = repo.rev_parse("main");
    let notes = repo.rev_parse("refs/notes/commits");
    let stash = repo.rev_parse("refs/stash");

    import(&repo, &["--everything", "--include=*.bin"]).ok();

    assert_ne!(repo.rev_parse("main"), main, "main not rewritten");
    repo.assert_pointer("refs/heads/main", "a.bin", &oid("binary data\n"), 12);
    assert_ref_unmoved(&repo, "refs/notes/commits", &notes);
    assert_ref_unmoved(&repo, "refs/stash", &stash);
}

/// The lines of `.gitattributes` in the working tree that start with
/// `prefix`.
fn attrs_starting(repo: &Repo, prefix: &str) -> usize {
    let attrs = repo.read(".gitattributes");
    attrs.lines().filter(|l| l.starts_with(prefix)).count()
}

#[test]
fn migrate_import_copied_file() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_copied_file(&t);

    import(&repo, &["--above=1b"]).ok();

    assert_eq!(attrs_starting(&repo, "/dir/a.txt "), 1);
    assert_eq!(attrs_starting(&repo, "/a.txt "), 1);
}

#[test]
fn migrate_import_copied_file_with_only_a_single_path() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_copied_file(&t);
    let txt = oid("a.txt");

    import(&repo, &["--include=/a.txt", "--everything"]).ok();

    assert_eq!(attrs_starting(&repo, "/dir/a.txt"), 0);
    assert_eq!(attrs_starting(&repo, "/a.txt "), 1);
    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 5);
    repo.refute_pointer("refs/heads/main", "dir/a.txt");
}

/// A pattern without a slash matches the file name in any directory, like a
/// `.gitattributes` pattern.
#[test]
fn migrate_import_include_without_slash_matches_any_directory() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_copied_file(&t);
    let txt = oid("a.txt");

    import(&repo, &["--include=a.txt"]).ok();

    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 5);
    repo.assert_pointer("refs/heads/main", "dir/a.txt", &txt, 5);
}

/// With `core.ignorecase`, a pattern matches regardless of case.
#[test]
fn migrate_import_include_ignores_case_with_core_ignorecase() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let txt = oid_at(&repo, "main", "a.txt");
    repo.git(["config", "core.ignorecase", "true"]).ok();

    import(&repo, &["--include=*.TXT"]).ok();

    repo.assert_pointer("refs/heads/main", "a.txt", &txt, 120);
    repo.refute_pointer("refs/heads/main", "a.md");
}

/// The patterns are escaped in `.gitattributes` as upstream does it, so a space
/// doesn't split the line.
#[test]
fn migrate_import_escapes_patterns() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("a b#c.txt", "a b#c.txt contents");
    repo.write("x\\y.md", "x\\y.md contents");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "initial"]).ok();

    import(&repo, &["--include=a b#c.txt", "--exclude=x\\y.md"]).ok();

    assert_attrs(
        &repo,
        "main",
        &[
            r"a[[:space:]]b\#c.txt filter=lfs diff=lfs merge=lfs -text",
            r"x\\y.md !text -filter -merge -diff",
        ],
    );
    repo.assert_pointer(
        "refs/heads/main",
        "a b#c.txt",
        &oid("a b#c.txt contents"),
        18,
    );
    let run = repo
        .git(["check-attr", "filter", "--", "a b#c.txt"])
        .ok()
        .stdout();
    assert_eq!(run, "a b#c.txt: filter: lfs\n");
}

/// With `--above`, a backslash in a path is escaped in its `.gitattributes`
/// line, so the line matches that file.
#[test]
fn migrate_import_above_escapes_backslash() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("x\\y.bin", "x\\y.bin contents");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "initial"]).ok();

    import(&repo, &["--above=1b"]).ok();

    repo.assert_pointer("refs/heads/main", "x\\y.bin", &oid("x\\y.bin contents"), 16);
    let run = repo
        .git(["check-attr", "filter", "--", "x\\y.bin", "xy.bin"])
        .ok()
        .stdout();
    assert_eq!(
        run,
        "\"x\\\\y.bin\": filter: lfs\nxy.bin: filter: unspecified\n"
    );
}

#[test]
fn migrate_import_filename_special_characters() {
    let t = Test::new();
    let repo = fixtures::local_branch_with_special_character_files(&t);

    import(&repo, &["--above=1b"]).ok();

    let run = repo
        .git([
            "check-attr",
            "filter",
            "--",
            "test - special.bin",
            "test (test2) special.bin",
            "test * ** special.bin",
        ])
        .ok();
    assert_eq!(run.count("filter: lfs"), 3, "{run}");
}

/// With `--above`, glob characters and `#` in a path get a backslash in
/// its `.gitattributes` line, as upstream writes it, so the line matches
/// that file and not the names the glob would.
#[test]
fn migrate_import_above_escapes_glob_characters() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("[ab]*.bin", "glob contents");
    repo.write("x#?.bin", "hash contents");
    repo.write("a.bin", "x");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "initial"]).ok();

    import(&repo, &["--above=5b"]).ok();

    assert_attrs(
        &repo,
        "main",
        &[
            "/\\[ab\\]\\*.bin filter=lfs diff=lfs merge=lfs -text",
            "/x\\#\\?.bin filter=lfs diff=lfs merge=lfs -text",
        ],
    );
    let run = repo
        .git([
            "check-attr",
            "filter",
            "--",
            "[ab]*.bin",
            "x#?.bin",
            "a.bin",
        ])
        .ok()
        .stdout();
    assert_eq!(
        run,
        "[ab]*.bin: filter: lfs\nx#?.bin: filter: lfs\na.bin: filter: unspecified\n"
    );
}

/// Paths that Git quotes, with a double quote, a newline or a carriage
/// return in them, are converted under their own names.
#[cfg(unix)]
#[test]
fn migrate_import_paths_that_git_quotes() {
    let t = Test::new();
    let repo = t.init("repo");
    let names = ["q\"uote.bin", "new\nline.bin", "cr\rx.bin"];
    for name in names {
        repo.write(name, name);
    }
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "initial"]).ok();

    import(&repo, &["--include=*.bin"]).ok();

    for name in names {
        repo.assert_pointer("refs/heads/main", name, &oid(name), name.len());
        repo.assert_local_object(&oid(name), name.len());
    }
    let files = repo
        .git(["ls-tree", "-r", "-z", "--name-only", "HEAD"])
        .ok()
        .stdout();
    let mut files: Vec<&str> = files.split_terminator('\0').collect();
    files.sort();
    assert_eq!(
        files,
        [
            ".gitattributes",
            "cr\rx.bin",
            "new\nline.bin",
            "q\"uote.bin"
        ]
    );
}

/// Without `--include`, each converted file is tracked by its extension,
/// from the last dot of its name, so a dotfile like `.big` gets `*.big`.
/// A file without a dot is tracked by its own path.
#[test]
fn migrate_import_tracks_dotfiles_and_files_without_an_extension() {
    let t = Test::new();
    let repo = t.init("repo");
    let files = [".big", "a.bin", "Makefile", "dir.d/README", "end."];
    for name in files {
        repo.write(name, name);
    }
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "initial"]).ok();

    import(&repo, &[]).ok();

    assert_attrs(
        &repo,
        "main",
        &[
            "*. filter=lfs diff=lfs merge=lfs -text",
            "*.big filter=lfs diff=lfs merge=lfs -text",
            "*.bin filter=lfs diff=lfs merge=lfs -text",
            "/Makefile filter=lfs diff=lfs merge=lfs -text",
            "/dir.d/README filter=lfs diff=lfs merge=lfs -text",
        ],
    );
    let run = repo
        .git([&["check-attr", "filter", "--"][..], &files].concat())
        .ok();
    assert_eq!(run.count("filter: lfs"), files.len(), "{run}");
}

/// A blob at paths that are and aren't included is converted at the one
/// and kept at the other, in each commit that has it.
#[test]
fn migrate_import_the_same_blob_at_an_included_and_an_excluded_path() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("a.md", "same\n");
    repo.write("a.txt", "same\n");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "one"]).ok();
    repo.write("d/b.txt", "same\n");
    repo.write("d/b.md", "same\n");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "two"]).ok();

    import(&repo, &["--include=*.md"]).ok();

    let same = oid("same\n");
    for (rev, md, txt) in [("main~1", "a.md", "a.txt"), ("main", "d/b.md", "d/b.txt")] {
        repo.assert_pointer(rev, md, &same, 5);
        assert_eq!(repo.blob(rev, txt).as_deref(), Some("same\n"), "{rev}");
    }
    repo.assert_pointer("main", "a.md", &same, 5);
    assert_eq!(repo.blob("main", "a.txt").as_deref(), Some("same\n"));
}

/// A blob read again for an included path, in each of several commits,
/// is read through one `git cat-file`, not one per commit.
#[cfg(unix)]
#[test]
fn migrate_import_reads_blobs_again_through_one_git() {
    use crate::harness::{git_runs, runs_of};

    let t = Test::new();
    let repo = t.init("repo");
    for i in 0..3 {
        let content = format!("version {i}\n");
        // `a.md` comes first in the tree, so the blob is written out as it
        // is, then read again to convert it for `a.txt`.
        repo.write("a.md", &content);
        repo.write("a.txt", &content);
        repo.commit_all(&format!("commit {i}"));
    }

    let log = git_runs(&t, &repo, &["migrate", "import", "--include=*.txt"]);

    let runs = runs_of(&log, "cat-file");
    assert!(runs.len() <= 1, "git cat-file ran more than once:\n{log}");
    for i in 0..3 {
        let rev = format!("main~{}", 2 - i);
        let content = format!("version {i}\n");
        repo.assert_pointer(&rev, "a.txt", &oid(&content), content.len());
        assert_eq!(repo.blob(&rev, "a.md"), Some(content), "{rev}");
    }
}

/// In a bare repository, what a remote-tracking ref has is rewritten too.
#[test]
fn migrate_import_in_a_bare_repository() {
    let t = Test::new();
    let repo = fixtures::single_remote_branch(&t);
    let pushed = repo.rev_parse("refs/remotes/origin/main");
    let md_pushed = oid_at(&repo, &pushed, "a.md");
    t.command(t.dir(), "git")
        .args(["clone", "--bare"])
        .args([repo.path()])
        .args(["bare.git"])
        .run()
        .ok();
    let bare = t.repo("bare.git");
    bare.git(["update-ref", "refs/remotes/origin/main", &pushed])
        .ok();

    import(&bare, &["--include=*.md"]).ok();

    bare.assert_pointer("main~1", "a.md", &md_pushed, 140);
}

/// Commit `files`, which are already written, as `message`.
fn commit_files(repo: &Repo, message: &str) {
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", message]).ok();
}

/// A rewrite that fails partway leaves the branch where it was, not at the last
/// commit that got through.
#[test]
fn migrate_import_failure_leaves_refs_alone() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("a.txt", "one\n");
    commit_files(&repo, "one");
    repo.write("b.bin", "two\n");
    commit_files(&repo, "two");

    // Nothing can be stored: the directory for temporary files is a file.
    let lfs = repo.git_dir().join("lfs");
    std::fs::create_dir_all(&lfs).unwrap();
    std::fs::write(lfs.join("tmp"), "").unwrap();

    let before = repo.rev_parse("HEAD");
    import(&repo, &["--include=*.bin"]).fails();

    assert_ref_unmoved(&repo, "HEAD", &before);
    let count = repo.git(["rev-list", "--count", "HEAD"]).ok();
    assert_eq!(count.stdout().trim(), "2");
}

/// A commit written in another encoding keeps its author's bytes and its
/// `encoding` header.
#[cfg(unix)]
#[test]
fn migrate_import_keeps_a_commit_encoding() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let repo = t.init("repo");
    repo.write("a.txt", "one\n");
    commit_files(&repo, "one");
    repo.write("b.bin", "two\n");
    repo.git(["add", "."]).ok();
    // Jörg, in Latin-1.
    repo.command("git")
        .args([
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "-m",
            "two",
        ])
        .env("GIT_AUTHOR_NAME", OsStr::from_bytes(b"J\xf6rg"))
        .run()
        .ok();
    repo.write("c.txt", "three\n");
    commit_files(&repo, "three");

    import(&repo, &["--include=*.bin"]).ok();

    let count = repo.git(["rev-list", "--count", "HEAD"]).ok();
    assert_eq!(count.stdout().trim(), "3");
    // The one byte that isn't UTF-8 is still one byte.
    repo.git(["cat-file", "-p", "HEAD~1"])
        .ok()
        .has("author J\u{fffd}rg <")
        .has("encoding ISO-8859-1");
    repo.assert_pointer("HEAD~1", "b.bin", &oid("two\n"), 4);
}

/// File names that aren't UTF-8 keep their bytes, and the files are checked out
/// afterwards.
#[cfg(target_os = "linux")]
#[test]
fn migrate_import_keeps_file_names_that_are_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let repo = t.init("repo");
    // café.bin and téxt.txt, in Latin-1.
    let bin = repo.path().join(OsStr::from_bytes(b"caf\xe9.bin"));
    std::fs::write(&bin, "binary\n").unwrap();
    std::fs::write(
        repo.path().join(OsStr::from_bytes(b"t\xe9xt.txt")),
        "text\n",
    )
    .unwrap();
    commit_files(&repo, "one");

    import(&repo, &["--include=*.bin"]).ok();

    let tree = repo.git(["ls-tree", "-r", "--name-only", "HEAD"]).ok();
    let mut names: Vec<String> = tree.stdout().lines().map(str::to_owned).collect();
    names.sort();
    assert_eq!(
        names,
        [r#""caf\351.bin""#, r#""t\351xt.txt""#, ".gitattributes"]
    );
    assert_eq!(repo.git(["status", "--porcelain"]).ok().stdout(), "");
    // Upstream's own checkout leaves the pointer in the file, so check
    // one out here.
    std::fs::remove_file(&bin).unwrap();
    repo.command("git")
        .args(["checkout", "--"])
        .args([bin.file_name().unwrap()])
        .run()
        .ok();
    assert_eq!(std::fs::read(&bin).unwrap(), b"binary\n");
}

/// A file name with non-ASCII UTF-8 keeps its name, though Git quotes it
/// in what it hands over.
#[test]
fn migrate_import_keeps_a_non_ascii_file_name() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("café.bin", "binary\n");
    commit_files(&repo, "one");

    import(&repo, &["--include=*.bin"]).ok();

    let tree = repo
        .git([
            "-c",
            "core.quotePath=false",
            "ls-tree",
            "--name-only",
            "HEAD",
        ])
        .ok();
    let names: Vec<String> = tree.stdout().lines().map(str::to_owned).collect();
    assert_eq!(names, [".gitattributes", "café.bin"]);
    repo.assert_pointer("HEAD", "café.bin", &oid("binary\n"), 7);
}

/// A signed tag is rewritten with its message and signature kept, as upstream
/// does. `git fast-export` stops at one by default.
#[test]
fn migrate_import_keeps_a_signed_tag() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("b.bin", "two\n");
    commit_files(&repo, "one");

    // Signed as far as Git can tell without checking the signature.
    let tag = format!(
        "object {}\ntype commit\ntag v1\ntagger A <a@example.com> 1 +0000\n\n\
         release\n-----BEGIN PGP SIGNATURE-----\n\nabc\n-----END PGP SIGNATURE-----\n",
        repo.rev_parse("HEAD")
    );
    let id = repo.command("git").args(["mktag"]).stdin(tag).run().ok();
    repo.git(["update-ref", "refs/tags/v1", id.stdout().trim()])
        .ok();

    import(&repo, &["--everything", "--include=*.bin"]).ok();

    repo.assert_pointer("HEAD", "b.bin", &oid("two\n"), 4);
    assert_eq!(repo.rev_parse("v1^{commit}"), repo.rev_parse("HEAD"));
    repo.git(["cat-file", "-p", "v1"])
        .ok()
        .has("release")
        .has("-----BEGIN PGP SIGNATURE-----");
}

/// The top-level `.gitattributes` keeps its own lines when another file in the
/// commit has the same content.
#[test]
fn migrate_import_keeps_gitattributes_lines_shared_with_another_file() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write(".gitattributes", "*.txt text\n");
    repo.write("sub/.gitattributes", "*.txt text\n");
    repo.write("a.bin", "binary\n");
    commit_files(&repo, "first");

    import(&repo, &["--include=*.bin"]).ok();

    assert_attrs(
        &repo,
        "HEAD",
        &["*.txt text", "*.bin filter=lfs diff=lfs merge=lfs -text"],
    );
    assert_eq!(
        repo.blob("HEAD", "sub/.gitattributes").as_deref(),
        Some("*.txt text\n")
    );
}

/// The same, when the other file with that content came in an earlier commit.
#[test]
fn migrate_import_keeps_gitattributes_lines_shared_with_an_earlier_file() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("notes", "*.txt text\n");
    repo.write("a.bin", "binary\n");
    commit_files(&repo, "first");
    repo.write(".gitattributes", "*.txt text\n");
    commit_files(&repo, "second");

    import(&repo, &["--include=*.bin"]).ok();

    assert_attrs(
        &repo,
        "HEAD",
        &["*.txt text", "*.bin filter=lfs diff=lfs merge=lfs -text"],
    );
}

/// A `.gitattributes` in a subdirectory isn't converted, even when
/// `--include` matches it.
#[test]
fn migrate_import_leaves_a_nested_gitattributes_that_include_matches() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("sub/.gitattributes", "*.txt text\n");
    repo.write("a.bin", "binary\n");
    commit_files(&repo, "first");

    import(&repo, &["--include=*"]).ok();

    repo.assert_pointer("HEAD", "a.bin", &oid("binary\n"), 7);
    assert_eq!(
        repo.blob("HEAD", "sub/.gitattributes").as_deref(),
        Some("*.txt text\n")
    );
}

/// An `--object-map` file that can't be created stops the migration before any
/// history changes.
#[test]
fn migrate_import_object_map_that_cannot_be_created() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let main = repo.rev_parse("refs/heads/main");
    let map = t.dir().join("no-such-directory/object-map.txt");

    import(
        &repo,
        &["--everything", "--object-map", map.to_str().unwrap()],
    )
    .fails()
    .has("could not create object map file");
    assert_ref_unmoved(&repo, "refs/heads/main", &main);
    repo.assert_clean_status();
}

/// Like upstream, an `--object-map` file that is already there isn't written
/// over.
#[test]
fn migrate_import_object_map_that_exists() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let main = repo.rev_parse("refs/heads/main");
    let map = t.dir().join("object-map.txt");
    std::fs::write(&map, "kept\n").unwrap();

    import(
        &repo,
        &["--everything", "--object-map", map.to_str().unwrap()],
    )
    .fails()
    .has(&format!(
        "could not create object map file\n  -> creating file at {}\n",
        map.display()
    ));
    assert_ref_unmoved(&repo, "refs/heads/main", &main);
    assert_eq!(std::fs::read_to_string(&map).unwrap(), "kept\n");
}

/// An object that can't be stored stops the migration with the file it was
/// converting, the trace down to the system error, and a hint. No ref moves.
#[cfg(unix)]
#[test]
fn migrate_import_with_an_unwritable_store_says_why() {
    use std::os::unix::fs::PermissionsExt;
    let t = Test::new();
    if t.is_root() {
        return;
    }
    let repo = fixtures::multiple_local_branches(&t);
    let main = repo.rev_parse("refs/heads/main");
    let objects = repo.git_dir().join("lfs/objects");
    std::fs::create_dir_all(&objects).unwrap();
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o555)).unwrap();
    let run = repo
        .lfs_command()
        .args(["migrate", "import", "--everything", "--include=*.txt"])
        .run();
    std::fs::set_permissions(&objects, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = run.fails();
    let stderr = run.stderr();
    let lines: Vec<&str> = stderr.lines().collect();
    let start = lines
        .iter()
        .position(|l| *l == "can't rewrite the history")
        .unwrap_or_else(|| panic!("{run}"));
    assert!(lines[start + 1].starts_with("  -> can't store "), "{run}");
    assert!(
        lines[start + 2].starts_with("  -> can't store object "),
        "{run}"
    );
    assert!(
        lines[start + 3].starts_with("  -> creating directory "),
        "{run}"
    );
    assert!(
        lines[start + 4].starts_with("  -> Permission denied"),
        "{run}"
    );
    run.has("hint: check that you can create that directory, and who owns it");
    assert_ref_unmoved(&repo, "refs/heads/main", &main);
}

/// Commit HEAD's tree again on top of HEAD, as a commit that is signed
/// as far as Git can tell without checking the signature.
fn commit_signed(repo: &Repo) {
    let commit = format!(
        "tree {}\nparent {}\nauthor A <a@example.com> 1 +0000\n\
         committer A <a@example.com> 1 +0000\n\
         gpgsig -----BEGIN PGP SIGNATURE-----\n \n abc\n -----END PGP SIGNATURE-----\n\n\
         signed\n",
        repo.rev_parse("HEAD^{tree}"),
        repo.rev_parse("HEAD")
    );
    let id = repo
        .command("git")
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(commit)
        .run()
        .ok();
    repo.git(["update-ref", "HEAD", id.stdout().trim()]).ok();
}

/// Whether `git fast-export` can keep the signature of a commit.
fn git_keeps_commit_signatures(repo: &Repo) -> bool {
    let usage = repo
        .command("git")
        .args(["fast-export", "-h"])
        .merged()
        .run();
    usage.stdout().contains("signed-commits")
}

/// A signed commit with nothing to convert is left as it is, signature
/// included, as upstream does.
#[test]
fn migrate_import_leaves_a_signed_commit_with_nothing_to_convert() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("a.txt", "one\n");
    commit_files(&repo, "one");
    commit_signed(&repo);
    if !git_keeps_commit_signatures(&repo) {
        return;
    }
    let head = repo.rev_parse("HEAD");

    import(&repo, &["--everything", "--above=1mb"]).ok();

    assert_ref_unmoved(&repo, "HEAD", &head);
}

/// A signed commit that is rewritten keeps its signature, as upstream does,
/// though it no longer verifies.
#[test]
fn migrate_import_keeps_the_signature_of_a_rewritten_commit() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("b.bin", "two\n");
    commit_files(&repo, "one");
    commit_signed(&repo);
    if !git_keeps_commit_signatures(&repo) {
        return;
    }

    import(&repo, &["--everything", "--include=*.bin"]).ok();

    repo.assert_pointer("HEAD", "b.bin", &oid("two\n"), 4);
    repo.git(["cat-file", "commit", "HEAD"])
        .ok()
        .has("gpgsig -----BEGIN PGP SIGNATURE-----")
        .has("signed");
}

/// A branch argument that is also the name of a file means the branch.
#[test]
fn migrate_import_branch_named_like_a_file() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("b.bin", "two\n");
    repo.write("main", "a file\n");
    commit_files(&repo, "one");

    import(&repo, &["--include=*.bin", "main"]).ok();

    repo.assert_pointer("refs/heads/main", "b.bin", &oid("two\n"), 4);
}

/// A short name that is both a tag and a branch means the tag, as it does to
/// Git, and the tag is what gets rewritten.
#[test]
fn migrate_import_name_of_a_tag_and_a_branch() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("b.bin", "two\n");
    commit_files(&repo, "one");
    repo.git(["tag", "main"]).ok();
    repo.write("c.bin", "three\n");
    commit_files(&repo, "two");
    let branch = repo.rev_parse("refs/heads/main");

    import(&repo, &["--include=*.bin", "main"]).ok();

    repo.assert_pointer("refs/tags/main", "b.bin", &oid("two\n"), 4);
    assert_ref_unmoved(&repo, "refs/heads/main", &branch);
    // Nothing was written outside `refs/`.
    assert!(!repo.git_dir().join("main").exists());
}

/// A tag of a tree has no history, so `--everything` leaves it out.
#[test]
fn migrate_import_everything_with_a_tag_of_a_tree() {
    let t = Test::new();
    let repo = t.init("repo");
    repo.write("b.bin", "two\n");
    commit_files(&repo, "one");
    let tree = repo.rev_parse("HEAD^{tree}");
    repo.git(["tag", "a-tree", &tree]).ok();

    import(&repo, &["--everything", "--include=*.bin"]).ok();

    repo.assert_pointer("HEAD", "b.bin", &oid("two\n"), 4);
    assert_ref_unmoved(&repo, "refs/tags/a-tree", &tree);
}

/// The lines already in `.gitattributes` keep their bytes: CRLF line endings,
/// text that isn't UTF-8, and a last line without a newline. Upstream rewrites
/// the file with LF endings.
#[test]
fn migrate_import_keeps_the_bytes_of_gitattributes() {
    let t = Test::new();
    let repo = t.init("repo");
    let existing = b"# caf\xe9\r\n*.txt text\r\n*.md text";
    std::fs::write(repo.path().join(".gitattributes"), existing).unwrap();
    repo.write("a.bin", "binary\n");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "one"]).ok();

    import(&repo, &["--include=*.bin", "--everything"]).ok();

    let attrs = repo
        .command("git")
        .args(["cat-file", "blob", "main:.gitattributes"])
        .run()
        .ok();
    let mut want = existing.to_vec();
    want.extend_from_slice(b"\r\n*.bin filter=lfs diff=lfs merge=lfs -text\r\n");
    assert_eq!(attrs.stdout_bytes(), want);
    repo.assert_pointer("refs/heads/main", "a.bin", &oid("binary\n"), 7);
}

/// Only `migrate export` downloads objects, so only it has `--remote`.
#[test]
fn migrate_import_and_info_have_no_remote_option() {
    let t = Test::new();
    let repo = fixtures::single_local_branch_untracked(&t, "a.md");
    for command in ["import", "info"] {
        let run = repo.lfs(["migrate", command, "--remote=origin", "--everything"]);
        assert_eq!(run.code(), Some(127), "{run}");
    }
}

/// A file larger than what migrate keeps in memory, which goes through a
/// temporary file, comes out the same after `migrate import` and `migrate
/// export`.
#[test]
fn migrate_round_trips_a_large_file() {
    const SIZE: usize = 3 << 20;
    let t = Test::new();
    let repo = t.init("migrate-large-file");
    let data: String = (0..SIZE)
        .map(|i| char::from(b'a' + (i.wrapping_mul(2_654_435_761) >> 13) as u8 % 26))
        .collect();
    repo.write("large.bin", &data);
    repo.commit_all("add large.bin");

    import(&repo, &["--include=*.bin"]).ok();
    repo.assert_pointer("HEAD", "large.bin", &oid(&data), SIZE);
    repo.lfs_command()
        .args(["migrate", "export", "--include=*.bin"])
        .merged()
        .run()
        .ok();
    assert!(repo.blob("HEAD", "large.bin").unwrap() == data);
}

/// A commit that only a tag on the remote reaches is left out, like upstream,
/// as the remote already has it.
#[test]
fn migrate_import_leaves_out_what_a_remote_tag_has() {
    let t = Test::new();
    let repo = t.remote_and_clone("migrate-import-remote-tag");
    repo.write("a.txt", "a\n");
    repo.commit_all("c1");
    repo.git(["push", "origin", "main"]).ok();
    repo.write("b.txt", "b\n");
    repo.commit_all("c2");
    repo.git(["tag", "v1"]).ok();
    repo.git(["push", "origin", "v1"]).ok();
    let before = repo.rev_parse("HEAD");

    import(&repo, &["--include=*.txt"]).ok();

    assert_ref_unmoved(&repo, "HEAD", &before);
}

/// `--everything` rewrites a branch whose name isn't UTF-8, under its own name,
/// as in upstream.
#[cfg(target_os = "linux")]
#[test]
fn migrate_import_everything_with_a_branch_that_is_not_utf8() {
    let t = Test::new();
    let repo = t.init("import-not-utf8");
    repo.write("a.txt", "a\n");
    repo.commit_all("a");
    let before = repo.branch_not_utf8("b.txt", "b\n");
    import(&repo, &["--everything", "--include=*.txt"]).ok();
    let after = repo.not_utf8_branch();
    assert_ne!(after, before);
    repo.assert_pointer(&after, "b.txt", &oid("b\n"), 2);
}

/// A branch whose name isn't UTF-8, at a commit that's rewritten, is moved to
/// the new commit, as in upstream.
#[cfg(target_os = "linux")]
#[test]
fn migrate_import_moves_a_branch_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let repo = t.init("import-moves-not-utf8");
    repo.write("a.txt", "a\n");
    repo.commit_all("a");
    repo.git([OsStr::new("branch"), OsStr::from_bytes(b"\xffb")])
        .ok();
    import(&repo, &["--include=*.txt"]).ok();
    assert_eq!(repo.not_utf8_branch(), repo.rev_parse("HEAD"));
}

/// `--everything` keeps a merge's parents and a submodule, and converts the
/// files on both sides of the merge, as in upstream.
#[test]
fn migrate_import_keeps_merges_and_submodules() {
    let t = Test::new();
    let repo = t.init("import-merge-submodule");
    repo.write("a.txt", "a\n");
    repo.add_submodule("sub");
    repo.commit_all("a");
    let gitlink = repo.rev_parse("HEAD:sub");
    repo.git(["checkout", "-b", "side"]).ok();
    repo.write("b.txt", "b\n");
    repo.commit_all("b");
    repo.git(["checkout", "-"]).ok();
    repo.write("c.txt", "c\n");
    repo.commit_all("c");
    repo.git(["merge", "--no-ff", "side", "-m", "merge"]).ok();

    import(&repo, &["--everything", "--include=*.txt"]).ok();

    let parents = repo.git(["rev-list", "--parents", "-n1", "HEAD"]).ok();
    assert_eq!(parents.stdout().split_whitespace().count(), 3, "{parents}");
    for (rev, path, contents) in [
        ("HEAD", "a.txt", "a\n"),
        ("HEAD^2", "b.txt", "b\n"),
        ("HEAD^1", "c.txt", "c\n"),
        ("HEAD", "b.txt", "b\n"),
    ] {
        repo.assert_pointer(rev, path, &oid(contents), contents.len());
    }
    assert_eq!(repo.rev_parse("HEAD:sub"), gitlink);
    assert_eq!(repo.rev_parse("HEAD~2:sub"), gitlink);
}

/// On a detached HEAD with no branch named, `import` refuses and moves
/// nothing. Upstream rewrites HEAD's history but leaves HEAD on the old
/// commits, and moves every branch whose tip it rewrote.
#[test]
fn migrate_import_detached_head() {
    let t = Test::new();
    let repo = t.init("import-detached");
    repo.write("a.bin", "a\n");
    repo.commit_all("a");
    repo.git(["checkout", "-q", "--detach"]).ok();
    let head = repo.rev_parse("HEAD");
    let run = import(&repo, &["--include=*.bin"]);
    assert_eq!(run.code(), Some(2), "{run}");
    run.has("HEAD is detached: name a branch to migrate, or use --everything");
    assert_eq!(repo.rev_parse("HEAD"), head);
    assert_eq!(repo.rev_parse("main"), head);

    import(&repo, &["--include=*.bin", "main"]).ok();
    assert_ne!(repo.rev_parse("main"), head);
}

/// Upstream's progress lines, on stderr, with nothing on stdout. Only the
/// commit that isn't on the remote is rewritten.
#[test]
fn migrate_import_prints_upstream_progress() {
    let t = Test::new();
    let repo = fixtures::single_remote_branch(&t);
    let run = repo
        .lfs_command()
        .args(["migrate", "import", "--include=*.txt"])
        .run()
        .ok();
    assert_eq!(run.stdout(), "", "{run}");
    assert_eq!(
        fixtures::done_lines(&run.stderr()),
        [
            "Fetching remote refs: ..., done.",
            "Sorting commits: ..., done.",
            "Rewriting commits: 100% (1/1), done.",
            "Updating refs: ..., done.",
            "Checkout: ..., done.",
        ],
    );
}

/// `--everything` fetches nothing, and a bare repository has nothing to
/// check out.
#[test]
fn migrate_import_progress_in_a_bare_repository() {
    let t = Test::new();
    let repo = fixtures::multiple_local_branches(&t);
    let repo = fixtures::make_bare(&t, repo);
    let run = repo
        .lfs_command()
        .args(["migrate", "import", "--everything", "--include=*.txt"])
        .run()
        .ok();
    assert_eq!(run.stdout(), "", "{run}");
    assert_eq!(
        fixtures::done_lines(&run.stderr()),
        [
            "Sorting commits: ..., done.",
            "Rewriting commits: 100% (2/2), done.",
            "Updating refs: ..., done.",
        ],
    );
}

/// A branch given whose name isn't UTF-8 is rewritten under its own name,
/// as in upstream.
#[cfg(target_os = "linux")]
#[test]
fn migrate_import_a_branch_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let repo = t.init("import-arg-not-utf8");
    repo.write("a.txt", "a\n");
    repo.commit_all("a");
    let before = repo.branch_not_utf8("b.txt", "b\n");
    repo.lfs([
        OsStr::new("migrate"),
        OsStr::new("import"),
        OsStr::new("--include=*.txt"),
        OsStr::from_bytes(b"\xffb"),
    ])
    .ok();
    let after = repo.not_utf8_branch();
    assert_ne!(after, before);
    repo.assert_pointer(&after, "b.txt", &oid("b\n"), 2);
}

/// An `--include` pattern that isn't UTF-8 converts the files it names, as
/// in upstream.
#[cfg(target_os = "linux")]
#[test]
fn migrate_import_include_that_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let t = Test::new();
    let repo = t.init("import-include-not-utf8");
    std::fs::write(repo.path().join(OsStr::from_bytes(b"\xffa.txt")), "a\n").unwrap();
    repo.write("b.txt", "b\n");
    repo.git(["add", "."]).ok();
    repo.git(["commit", "-m", "add files"]).ok();

    repo.lfs([
        OsStr::new("migrate"),
        OsStr::new("import"),
        OsStr::from_bytes(b"--include=\xff*"),
    ])
    .ok();
    let pointer = repo
        .git([
            OsStr::new("cat-file"),
            OsStr::new("-p"),
            OsStr::from_bytes(b"HEAD:\xffa.txt"),
        ])
        .ok();
    assert!(pointer.stdout().contains(&oid("a\n")), "{pointer}");
    assert_eq!(repo.blob("HEAD", "b.txt").as_deref(), Some("b\n"));
}
