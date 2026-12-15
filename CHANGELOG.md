# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a
Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `lfs.gitBackend`, or `GIT_LFS_BACKEND`, picks how Git LFS reads the
  repository, in a build with the `gitoxide` feature. `git` is the default.
  `gitoxide` reads the repository in process and runs `git` only for what
  gitoxide can't do. `gitoxide-only` never runs `git`, not even as a
  credential helper, and fails instead. An unknown value prints a warning and
  uses `git`. `git lfs env` shows the backend when it isn't `git`.

### Changed

- `git lfs help` lists the commands grouped by task, such as setup, locking
  and maintenance, with Git's filters and hooks apart. The `git-lfs` man page
  groups them the same way.
- Fewer `git` processes, in commands that started one per object, path or
  commit:
  - `git lfs migrate import` reads blobs again through one `git cat-file`.
    That happens when a blob is at a converted path and an unconverted one.
  - `git lfs unlock` checks all its files for changes with one `git status`.
  - `git lfs migrate info --fixup`, `fetch`, `prune` and `fsck` read the
    sizes of a tree's blobs as they list the tree.

### Fixed

- `git lfs clone` gives the hint to install Git when `git` can't be found.
- Pushing a branch the remote already has no longer checks locks on files
  changed only on the remote's other branches. Someone else's lock on such a
  file could block the push with `lfs.locksverify` on.
- Two commands downloading the same object at once, such as `git lfs fetch`
  in two worktrees, no longer write over each other's partial download. The
  second waits for the first, and one of them could fail with "can't save the
  download".
- Pure SSH transfers without connection sharing, with
  `lfs.ssh.autoMultiplex` off or an SSH client that can't share, use one
  connection, as upstream does. They opened up to `lfs.concurrentTransfers`
  connections, each its own SSH login. This is the default on Windows.
- An API request redirected to another host gets credentials for that host
  from the credential helpers, as upstream does. It went without, and failed
  if that host needed them.

## [0.18.0] - 2026-12-08

The project moved to `rustutils/git-lfs-rs`, to tell it apart from upstream,
and the source tarball is named to match. Server certificates are checked
against the operating system's certificates. `git lfs clean` writes upstream's
pointers when extensions are configured, and reads back the ones it writes.
Errors about files say what was being done to which path in more commands.

### Added

- `GIT_TRACE` shows each leftover temporary file a command removes, as
  upstream does.

### Changed

- `git lfs clean` writes the same pointer as upstream when extensions are
  configured. The `ext-N-<name>` lines are numbered from 0 in the order the
  extensions ran, where `N` used to be the configured priority, and an
  extension that leaves the content unchanged gets no line. A file cleaned
  by an earlier version with such extensions can show as modified once.
  Pointers written before are still read.
- An error about a file says what was being done to which path, with the
  system's reason on the next line, in more commands: `track`, `install`,
  `uninstall`, `clone`, `dedup`, `logs clear`, `merge-driver`, `pointer`
  and `migrate import --no-rewrite`.
- A server's certificate is checked against the operating system's
  certificates, as upstream does. It used to be checked against a list built
  into the binary, so a CA installed on the system needed `http.sslCAInfo`.
  A system with no certificates installed, such as a minimal container, now
  needs them, or `http.sslCAInfo`.
- The repository is `gitlab.com/rustutils/git-lfs-rs`, and its branch is
  `main`. The source tarball is `git-lfs-rs-<version>.tar.zst`, and unpacks
  into a directory of that name. The binary, the other downloads and the
  packages keep their names.
- An extension's priority can be above 9. Such an extension used to be
  ignored.
- Two extensions with the same priority are an error, as in upstream:
  `git lfs clean` fails, and `git lfs ext` prints the error in place of its
  list. A negative priority reads as 0.

### Fixed

- A pointer with an extension whose name has characters such as `-` or `.`
  is read, as upstream does. Before, `git lfs clean` wrote such a pointer
  for an extension like `my-ext`, and no command could read it back.
- `git lfs clean` fails for an extension whose name has a space, instead of
  writing a pointer that can't be read.
- An askpass program is asked only for the passphrase of an encrypted
  client key, as upstream does. Before, it was asked for a username first.
  Its prompts also show the URL as upstream does, with the username and
  path percent-encoded.
- An object linked from a Git alternate keeps its permissions, as upstream
  does. Before, they were set from `core.sharedRepository` or the umask,
  which also changed the file in the other repository.
- Directories under `.git/lfs` that already exist keep their permissions, as
  upstream does. Only the ones a command creates get theirs from
  `core.sharedRepository` or the umask.
- A `core.attributesFile` that can't be read means no global attributes, as
  in Git. Before, most commands read `$XDG_CONFIG_HOME/git/attributes`
  instead.
- Credentials for a storage request use the `credential.<url>.*` settings of
  the Git remote only when it has the endpoint's scheme, host and port, as
  upstream does. Before, a remote on another port of that host counted.

## [0.17.0] - 2026-12-06

Ctrl-C stops the transfers that are running, so a custom adapter can clean up,
then exits with code 130 as upstream does. A command that crashes writes a log
that `git lfs logs last` shows. `http.proxy` now applies to LFS requests.

Include and exclude patterns match as `.gitignore` patterns do. File names,
paths, refs and patterns that aren't UTF-8 are accepted, and printed with their
bytes, across the commands. `git lfs migrate` and trace lines print what
upstream's print. Each release has a `SHA256SUMS` file to check downloads
against.

### Added

- A command that crashes, or fails with an unexpected error such as a server
  error, writes a log to `.git/lfs/logs`, as upstream does. It prints where,
  and `git lfs logs last` shows it.
- Each release has a `SHA256SUMS` file with the checksums of its files. The
  README says how to check a download.

### Fixed

- `http.proxy` and `http.<url>.proxy` set the proxy for LFS requests, as
  upstream does. They win over `HTTPS_PROXY` and `HTTP_PROXY`, and hosts in
  `NO_PROXY` go direct. Requests to `localhost` and loopback addresses never
  use a proxy.
- `git lfs fetch --recent` matches include and exclude patterns against older
  versions of files whose names Git quotes, such as names with non-ASCII
  characters, as upstream does. They never matched.
- `git lfs fetch --all` prints how many objects it found on stdout, such as `4
  objects found, done.`, as upstream does. On a terminal, or with
  `GIT_LFS_FORCE_PROGRESS`, the count updates as the scan runs.
- `git lfs checkout` and `pull` report a failure to update Git's index after
  writing the files, such as when the index is locked, with `Error updating the
  Git index:` and a log, as upstream does. They said nothing.
- `git lfs status` names the upstream branch `origin/main` when a local branch
  has that name too, as upstream does. It printed `remotes/origin/main`.
- `git lfs update` and `install` replace a hook from an old version whose
  message ends `by deleting .git/hooks/<hook>.`, as upstream does. They
  reported it as a conflict.
- Include and exclude patterns (`-I`, `-X`, `lfs.fetchinclude` and
  `lfs.fetchexclude`) and `git lfs checkout`'s path arguments match as
  `.gitignore` patterns do, as upstream's do. `sub` matches a directory named
  `sub` at any depth, `/sub` only at the root, and `a/*.bin` only the files
  right in `a`. They ignore case if `core.ignorecase` is set.
- Ctrl-C prints `Exiting because of "interrupt" signal.` and exits with code
  130, as upstream does. Transfers stop first, so a custom adapter gets
  `terminate` and can clean up. A second Ctrl-C exits at once.
- Trace lines start with the local time and `trace git-lfs:`, as upstream's do,
  such as `08:09:31.001272 trace git-lfs: tq: sending batch of size 1`.
- The commands that work on a repository refuse one whose
  `lfs.repositoryformatversion` isn't 0, with exit code 128, and set it to 0
  when it's unset, as upstream does. These include `clone`, `pull`, `fetch`,
  `checkout`, `status`, `migrate` and the filters. Only `git lfs track` did.
- `git lfs migrate import`, `export` and `info` print upstream's progress lines
  on stderr, such as `Rewriting commits: 100% (2/2), done.`, and nothing on
  stdout but `info`'s table. They printed the old ref values and a summary of
  what they converted instead.
- `git lfs ls-files`, `git lfs fsck` and `git lfs migrate` accept refs whose
  names aren't UTF-8, as arguments and with `--include-ref` and
  `--exclude-ref`, as upstream does. `git lfs migrate import --no-rewrite`
  accepts such file names. They refused them as invalid UTF-8.
- A lockable file whose name isn't UTF-8 is made read-only by the hooks and
  `git lfs track --lockable`, as upstream does. `git lfs track` no longer fails
  with "Error marking ... modified" for such a file, and quotes its name as
  upstream does.
- `git lfs ls-files` prints a file name that isn't UTF-8 with its bytes, as
  upstream does, except in `--json`. It replaced them with U+FFFD.
- `git lfs checkout`, `git lfs lock` and `git lfs unlock` accept a path that
  isn't UTF-8, as upstream does, and `lock` and `unlock` print it with its
  bytes. They refused it as invalid UTF-8.
- `--include` and `--exclude` patterns that aren't UTF-8 are accepted by `git
  lfs fetch`, `pull`, `ls-files` and `migrate`, as upstream does, and match the
  files they name.
- `git lfs track` and `git lfs untrack` accept a pattern that isn't UTF-8, as
  upstream does. It's written to `.gitattributes` with its bytes, and `git lfs
  track` lists such patterns with their bytes. `git lfs untrack` quotes a
  pattern as upstream does.
- `git lfs fsck` prints a file name that isn't UTF-8 with its bytes in a
  corrupt object's line, and `fsck` and `git lfs checkout` quote names as
  upstream does where they quote them. They replaced such bytes with U+FFFD.
- `git lfs status` quotes file names as Git does, as upstream does, so a name
  with bytes above 0x7f, such as `café.dat`, prints as `"caf\303\251.dat"`. Set
  `core.quotepath` to false to print the bytes.  Objects to be pushed are
  listed with the bytes of their names, unquoted, as upstream lists them.

## [0.16.0] - 2026-12-05

Errors say what failed, what was being done, such as the file or Git command,
and why, with a hint where there's something to try. Git 2.34 or later is now
required.

Switching from upstream Git LFS no longer leaves files you hold locks on
read-only. Many smaller differences from upstream are closed, most of them in
`git lfs migrate`, `git lfs track` and the lock commands. Dependencies with
security advisories, among them rustls, are updated.

### Changed

- Git 2.34 or later is required, the version in Ubuntu 22.04. `git lfs install`
  refuses an older Git, and the deb and RPM packages depend on it.
- Errors say what failed and what was being done, such as the file or Git
  command, down to the system's error, with a hint where there's something to
  try.
- Retries of a transfer or batch request wait a random part of the backoff
  delay, between half and all of it, from the second retry on. Clients that
  failed together, such as when a server restarted, no longer all retry at the
  same moments. A `Retry-After` delay from the server is kept as it is.

### Fixed

- After switching from upstream Git LFS, files you hold locks on stay writable.
  The hooks get your locks from the server in place of upstream's record,
  `.git/lfs/lockcache.db`, and delete that file. Before, they made those files
  read-only until `git lfs locks --verify` ran.
- When credentials can't be asked for, such as for a URL with a carriage return
  in its path, the error says why, with the hint to set
  `credential.protectProtocol=false`. Before, it only said the credentials
  weren't found.
- `git lfs prune`, and `git lfs migrate export`, which prunes afterwards, work
  with Git before 2.36, which has no `git worktree list -z`.
- Git LFS works in submodules that Git before 2.40 recurses into with
  `submodule.recurse`. Git commands it ran failed with `doesn't support
  --super-prefix`.
- `git lfs track` lists the patterns in the system attributes file, as upstream
  does.
- A branch whose name isn't UTF-8 no longer makes `git lfs migrate` with
  `--everything`, `git lfs ls-files --all`, and `git lfs prune` fail with an
  unknown ref, and `git lfs fetch --recent` fetches its objects.  `git lfs
  migrate import` and `export` move it to the rewritten commit, where they used
  to leave it and make a branch with the bytes replaced.
- An alternate in `objects/info/alternates` whose path isn't ASCII, which Git
  writes quoted with octal escapes, is used, as upstream does. A quoted line
  that can't be unquoted is skipped.
- `git lfs fsck` reports the missing object of a file that's staged but not
  committed. It used to store the object again by cleaning the file, when its
  timestamps looked racy, and then report everything as fine.
- A pointer naming an extension that isn't configured fails with upstream's
  message, `extension 'name' is not configured`.
- `git lfs migrate info` on a detached HEAD reports on HEAD's history, as
  upstream does. It printed nothing. `import` and `export` refuse a detached
  HEAD, unless a branch is named or `--everything` is given, and now say so.
  They failed with "no resolvable refs to migrate".
- `git lfs pointer` with both `--pointer` and `--stdin` exits 1, as upstream
  does. It exited 2.
- When `git clone` fails, `git lfs clone` says "`git clone` failed: exit status
  N", as upstream does.
- `git lfs status` ends with a blank line, as upstream's does.
- `git lfs locks --verify --limit <n>` prints at most n locks, as upstream
  does. It printed all of them.
- `git lfs lock .` and `git lfs unlock` with a directory use upstream's
  messages, "cannot lock directory" and "Unable to determine path", also as the
  `--json` reason.
- A push that leaves out missing or corrupt objects lists them under upstream's
  "Git LFS upload failed:" heading, with its hints when the push is rejected.
  The heading lacked "Git", and there were no hints.
- `git lfs merge-driver` with an empty `--ancestor`, `--current`, `--other` or
  `--output` says the four are needed, as upstream does. It failed with "No
  such file or directory".
- `git lfs migrate import` without `--include` tracks a converted dotfile, such
  as `.env`, by its extension, and a file without a dot by its own path, as
  upstream does. It converted them without tracking them.
- `git lfs migrate import --above` escapes glob characters and `#` in the paths
  it tracks with a backslash, as upstream does.
- `git lfs migrate export` fails when an object can't be found or downloaded,
  as upstream does. It left the pointer in the rewritten history.
- `git lfs migrate import --no-rewrite` refuses a path outside the repository
  before converting anything. It converted the file there, then failed. Its
  errors use upstream's wording.
- `core.sharedRepository` set to `yes`, `on` or `t` makes objects
  group-writable, as `true` does, and an octal mode with bits above `0777` is
  used for its permission bits, as upstream reads them. Both used the umask.
- A `.gitattributes` pattern with a backslash that escapes nothing, such as a
  trailing one, no longer makes Git LFS ignore the whole file. Upstream reads
  such a backslash as a slash.
- A pointer extension that exits non-zero is reported as "exited with code N".
  The message showed `Some(N)`.
- The hint to turn on lock verification no longer ends with a space.
- An `lfs.extension.<name>` setting whose name has a dot is ignored, as
  upstream does. Its name went into pointers, which then couldn't be read.  A
  setting other than `clean`, `smudge` and `priority` names the extension for
  `git lfs ext list`, as upstream.
- `git lfs env` shows an endpoint it can't resolve, such as one for
  `ssh:///repo`, as `<unknown>`, as upstream does. It left the line out.
- An `http.extraHeader` whose name or value can't be sent, such as `Bad Name:
  v`, fails batch and lock requests, as upstream does. It was left out of them,
  though uploads and downloads failed.
- `LFS_DEBUG_HTTP` shows Basic credentials in the `GIT_CURL_VERBOSE` dump of
  batch and lock requests too, and only when it's `true`, `1`, `on`, `yes` or
  `t`, as upstream reads it. `LFS_DEBUG_HTTP=no` showed them.
- `git lfs lock` on a file someone has locked says `server unable to create
  lock: <message>`, as upstream does.
- `git lfs locks --id` over pure SSH lists only that lock. Scutiger's server
  ignores the ID and returns every lock.
- Errors from a pure SSH server use upstream's wording, such as `batch
  response: status 500 from server (...)` and `got status 404 when fetching OID
  ...`.
- Batch, lock, download and verify requests follow up to ten redirects.  They
  failed after two, where upstream follows any number.
- `git lfs track` with no patterns lists what upstream lists: a line that sets
  another filter, such as `filter=git-crypt`, as excluded, and a lockable line
  under the tracked patterns. A line or macro whose last filter isn't `lfs` is
  excluded, where it was listed as tracked. It prints nothing when there are no
  patterns, and both headings otherwise.
- `git lfs lock` and `git lfs unlock` accept an absolute path that reaches the
  repository through a symlink, such as `/var` on macOS, which is
  `/private/var`. They refused it as outside the repository.

### Security

- Updated dependencies with security advisories: rustls, rustls-webpki,
  webpki-roots, h2, url and cookie. Among them, a server certificate issued
  by a distrusted intermediate could be accepted.

## [0.15.0] - 2026-12-04

Large repositories are faster. A clone downloads its LFS objects in batches
rather than one at a time, `git lfs migrate` keeps large files on disk rather
than in memory, the hooks that make lockable files read-only only look at what
a commit or checkout changed, and commands start fewer Git processes.

The rest of the release closes differences from upstream that servers and
scripts can see: which settings apply to a URL, which ref a push names, and
the exit code and message of an error.

### Added

- `GIT_TRACE` set to an absolute path writes the trace to that file, and set
  to a number of 3 or more, to that file descriptor, like upstream and Git.
  Before, the trace always went to stderr.

### Changed

- The post-commit hook, and the post-checkout hook after a branch checkout,
  only check the files that changed when they make lockable files
  read-only, like upstream. Before, they checked every file in the
  repository, which was slow in a large one. A lockable file you made
  writable yourself now stays so until a commit or checkout changes it.
- `git lfs migrate` keeps each file larger than 1 MiB in a temporary file
  under `.git/lfs/tmp` while it rewrites history, rather than in memory.
  Before, it held every file a commit added in memory at once, so a commit
  with gigabytes of large files needed gigabytes of memory. Git's own `git
  fast-export`, which migrate runs, still reads one file at a time whole.
- A clone or checkout downloads the missing LFS objects together, in
  batches of `lfs.transfer.batchSize`, like upstream. Before, each object
  was downloaded on its own, with a batch request of its own, which made a
  clone of many LFS files slow. Git's filter protocol lets `git lfs
  filter-process` delay those files and fill them in at the end.
- Commands start fewer Git processes again, because the repository's
  directories, current branch and remotes are looked up once per command. A
  `git lfs locks` that started about 20 now starts 6.

### Fixed

- With `credential.useHttpPath`, a credential helper gets a remote path
  whose percent escapes decode to bytes that aren't UTF-8 as those bytes,
  as Git sends it, so it finds the credentials Git stored. Before, the
  bytes were replaced.
- A pointer extension gets a file name that isn't UTF-8 as it is, in place
  of `%f`, like upstream. Before, the bytes that aren't UTF-8 were replaced.
  A checkout also delays such a file and downloads its object with the
  others.
- `git push` works with a branch whose name isn't UTF-8, and `git lfs
  push`, `fetch`, and `pull` accept such a ref as an argument or on stdin,
  like upstream. Before, the pre-push hook failed and the commands refused
  the argument.
- `git lfs migrate` leaves out the commits of each remote's tags as well
  as its branches, like upstream, so it doesn't rewrite a commit you pushed
  only with a tag. With `--skip-fetch`, as in upstream, only the
  remote-tracking branches count.
- `git lfs track` prints `Tracking "<pattern>"` for a pattern it then
  refuses because it matches a file such as `.gitattributes`, and prints the
  refusal after the `Tracking` lines, like upstream. A pattern that's already
  tracked is reported as such, without a refusal.
- When a batch request fails partway through `git lfs push` or a `git push`,
  the progress line counts the objects uploaded before it, like upstream.
  Before, it showed none.
- URL-scoped settings, such as `http.<url>.sslVerify`, `lfs.<url>.access`
  and `credential.<url>.helper`, match URLs as upstream and Git do. A `*` in
  the host matches one part of a host name, as in `https://*.example.com`,
  and a default port such as `:443` counts as no port. The path matches by
  whole segments and with its case. The most exact host wins, then the
  longest path, then a URL with a username. Before, a setting applied when
  its URL was a prefix of the request's, compared without case.
  `lfs.<url>.sshtransfer` was only read for the exact endpoint URL, and
  `credential.useHttpPath` and `credential.protectProtocol` only without a
  URL.
- `git lfs push` with several refs or `--all`, and a `git push` of several
  refs, upload each ref's objects with that ref's name in the batch and lock
  requests, like upstream. Before, every request named the current branch,
  so a server that checks the ref could refuse objects or check the wrong
  locks.
- A command whose output is cut short, as in `git lfs env | head -1`, ends
  quietly with SIGPIPE, like Git and upstream. Before, it panicked and exited
  101. A write that fails for another reason, such as a full disk, is
  ignored, as upstream ignores it.
- An error exits 2 and prints its message alone, like upstream. Before, an
  error without a case of its own exited 1, with a `git-lfs:` prefix. This
  includes errors from `git lfs migrate`, whose message for a ref that can't
  be resolved now starts with `Git`, as upstream's does.
- `git lfs push` without refs, or with `--object-id` and no object IDs, exits
  1 with its message on stdout, like upstream. So do `git lfs pre-push`,
  `post-checkout` and `post-merge` run with the wrong number of arguments,
  now with upstream's message. `git lfs pre-push` without a remote exited
  127 before. `git lfs post-commit` ignores arguments, as upstream does.
- `git lfs lock` without a path, `git lfs untrack` without a pattern, and
  `git lfs migrate` without a command exit 0, like upstream. `lock` does
  nothing, `untrack` prints its usage line, and `migrate` its help. They
  exited 127, or 1 for `untrack`, before.
- Pure SSH transfers retry failures as upstream does: a failed `get-object`,
  and a `put-object` answered with 403 or 429. Other errors, such as a failed
  `verify-object`, a reply that can't be parsed, or a broken SSH protocol
  exchange, fail the object at once. Before, they were retried up to
  `lfs.transfer.maxRetries` times.
- A Git config that Git can't read, such as one with a syntax error, is
  reported as ``Error reading `git config`: ...``, like upstream. Before, it
  read as empty without a word. A command that then can't ask Git for the
  current branch, the remotes or `HEAD` fails, where it used to act as if
  there were none.
- A file named by `http.sslCert`, `http.sslKey` or `http.sslCAInfo` that
  can't be read, or has no certificate or key in it, fails the request, with
  a message such as `Error decoding PEM block from "<path>"`. This is what Git
  does, and what upstream does for the client certificate. Before, only `git
  lfs fetch` failed, and the other commands warned and went on without the
  client certificate, or checked the server against the system's CAs. Only
  requests to a URL that the setting applies to are affected, and
  `http.sslVerify=false` still turns the CA file off.
- `GIT_TRACE`, `GIT_CURL_VERBOSE` and `GIT_TRANSFER_TRACE` set to `false`,
  `no` or `off` print nothing, like when set to `0`. Before, `GIT_TRACE=false`
  silenced some trace lines and not others.
- `git lfs migrate import`, `push`, `fsck`, `prune`, `ls-files`, `dedup` and
  the merge driver give the objects and directories they create the mode that
  `core.sharedRepository` asks for. Before, only the filters, `fetch`, `pull`
  and `checkout` did.
- `git lfs checkout` decides whether Git LFS is installed from
  `filter.lfs.clean`, like `git lfs pull` and upstream. It looked at
  `filter.lfs.smudge` before.
- After `git lfs checkout` or `git lfs pull` writes a file whose name has a
  newline or a quote in it, Git no longer shows the file as modified.
- `git lfs push --stdin` and `git lfs fetch --stdin` report a line that isn't
  UTF-8 as an invalid ref. They used to ignore that line and every line
  after it.
- `git lfs track` lists a quoted pattern in `.gitattributes`, such as
  `"a b.dat"`, as the pattern it is. It was cut at the first space.

## [0.14.0] - 2026-12-03

Fixes a number of ways to lose work: `git lfs prune` deleting the objects of
staged files when an index is damaged, a push succeeding without an object the
server left out of its answer, and `git lfs migrate` dropping lines of
`.gitattributes` and commit signatures. File names, arguments and
`.gitattributes` lines that aren't UTF-8 now work throughout. Commands also
start far fewer Git processes.

### Added

- `lfs.useragent` and the `GIT_LFS_USER_AGENT` environment variable set the
  `User-Agent` header of every request, for a server or proxy that only lets
  some client names through. The environment variable wins. Git's own
  `http.userAgent` doesn't apply to Git LFS.

### Changed

- Commands start far fewer Git processes, because Git's config is read once
  per command and no longer once per setting. A `git lfs push` that started
  about 150 now starts about 20.

### Fixed

- `git lfs ext` and `git lfs env` no longer list an extension that
  `.lfsconfig` names only by its `clean` or `smudge` command, which is
  ignored there.
- A `.lfsconfig` with a syntax error no longer hides Git's own config. Every
  command reports it with ``Error reading `git config`:`` and goes on with the
  settings from Git's config. Before, some commands failed and others carried
  on without saying anything.
- `git lfs migrate import` and `migrate export` keep the lines of the top-level
  `.gitattributes` when another file has the same content, such as a
  `.gitattributes` in a subdirectory. Before, the rewritten file had only the
  new LFS lines.
- `git lfs prune` stops with Git's error when it can't read a worktree's index,
  list the worktrees, or list the refs. Before, it carried on as if there were
  nothing to keep there, so with a damaged index it deleted the objects of
  staged files.
- An object that the server leaves out of its answer to a batch request counts
  as failed, with `The server did not answer for this object.` Before, it was
  taken as done, so a push could succeed without the object on the server.
- `git lfs track` and `untrack` keep the mode of `.gitattributes`, and create
  it with the mode of any new file. Before, the file ended up readable by its
  owner only. A `.gitattributes` that is a symbolic link is written through,
  like upstream, not replaced by a file.
- `git lfs track` and `untrack` write back lines of `.gitattributes` that
  aren't UTF-8 as they were. Before, the bytes that aren't UTF-8 were replaced.
- `git lfs locks --ref` keeps its saved results inside `.git/lfs/cache`.
  Before, a ref with `..` or an absolute path made it write a file elsewhere.
- An object taken from a Git alternate on another filesystem is copied through
  a temporary file, so an interrupted copy doesn't leave part of an object in
  the store.
- `git lfs checkout` leaves a pointer file alone when its object isn't local,
  like upstream. Before, it rewrote the file without its extension lines, and
  stopped with `Permission denied` when the file was read-only.
- `git lfs migrate export` deletes only the local objects that `git lfs prune`
  would, like upstream. Before, it also deleted the objects of stashed changes
  and of other worktrees.
- `git lfs migrate --object-map` creates its file before it rewrites anything,
  and refuses a file that's already there, like upstream. Before, a path that
  couldn't be written was only noticed after the history had changed, and an
  existing file was written over.
- `git lfs migrate` reports a branch or tag that it couldn't move to its
  rewritten commit. Before, that was silent.
- `git lfs migrate import --fixup` decides for each path, like upstream.
  Before, two files with the same content were both converted or both left
  alone, whichever the first one's attributes said.
- `git lfs migrate import --no-rewrite` checks every path before it converts
  any, like upstream. Before, a path that couldn't be converted left the files
  named before it as pointers in the working tree, uncommitted.
- `git lfs migrate` keeps the signatures of signed commits, like upstream, so a
  signed commit with nothing to convert comes out unchanged. The signature of a
  commit that is rewritten no longer verifies. Before, every signature in the
  rewritten history was dropped, which changed every commit after the first
  signed one. This needs a Git whose `git fast-export` has `--signed-commits`.
- A file whose name isn't UTF-8 no longer stops the commands that look through
  the repository, such as `git lfs ls-files`, `status`, `fsck`, `push`,
  `fetch`, `pull`, and `prune`. Before, one such name anywhere in the history
  made them fail.
- An argument or an environment variable that isn't UTF-8 no longer crashes
  `git lfs`. Before, any command with such an argument panicked, and so did
  `git lfs env` with such a `GIT_` variable.
- Requests have a `User-Agent` header, such as `git-lfs-rs/0.14.0 (linux
  x86_64)`. Before, none was sent.
- `git lfs lock` reads a gzipped response from the server. Before, it failed
  with a parse error.
- When `.netrc` has several logins for a host, the username in the remote's URL
  picks the entry. Before, the first entry for the host was used.
- A setting for a URL that is set twice, such as `lfs.<url>.access` or
  `http.<url>.sslCAInfo`, takes its last value, as in Git. Before, it took the
  first.
- `lfs.<url>.access` in `.lfsconfig` applies to every URL under `<url>`, and to
  requests as well as to `git lfs env`. Before, only `git lfs env` read it, and
  only for the exact URL.
- A setting with several values is replaced or removed as a whole. Before, `git
  lfs uninstall` left a `filter.lfs.*` setting that was set twice and reported
  success, and `git lfs update` left such an `lfs.<url>.access` after saying it
  had changed it.
- `git lfs fetch` accepts an `http.sslKey` path that starts with `~`. Before,
  it failed with "Error decoding PEM block". The check now also covers
  `http.<url>.sslKey`, and only runs when a certificate is set as well.
- When the post-checkout, post-commit or post-merge hook can't set the mode of
  lockable files, it prints a warning. Before, it failed, and so did the `git
  checkout` or `git merge` that ran it.
- A directory that can't be read is skipped when looking for `.gitattributes`
  files. Before, commands such as `git lfs track` failed with "Permission
  denied".
- `git lfs unlock <path>` works over pure SSH. Before, it failed with "unknown
  command", and only `git lfs unlock --id` worked.
- Over pure SSH, the connection is kept when the server refuses an object.
  Before, it was closed and a new one opened for the next object. With shared
  connections that could close the one the others were using.
- A resumed download starts again when the server's reply doesn't begin where
  the partial file ends. Before, the reply was appended anyway, and the
  download failed as corrupt.
- A custom transfer adapter may write bytes that aren't UTF-8 to stderr.
  Before, nothing it wrote from then on was read or traced.
- An object the server lists twice in one batch response is transferred once.
  Before, two transfers of it ran at the same time and wrote to the same
  partial file.
- A transfer that fails for a local reason that won't change, such as a missing
  file, a full disk or no permission, fails at once. Before, it was retried
  with a growing delay like a network error.
- A custom transfer adapter's processes are started once for a command.
  Before, they were stopped and started again for every batch of 100 objects.
- `git lfs install` and `git lfs update` treat an existing hook that isn't
  UTF-8 like any other hook of yours: they report it, and `--force` replaces
  it. Before, they failed with "stream did not contain valid UTF-8".
- In a linked worktree or a submodule, `git lfs track` run in a subdirectory
  finds a pattern that the root `.gitattributes` already has for it. Before, it
  added the pattern again in the subdirectory.
- `git lfs migrate` accepts a branch argument that is also the name of a file
  or of a tag. Before, the first failed as ambiguous, and the second wrote the
  rewritten ref to a file outside `refs/`. As in Git, a name that is both a tag
  and a branch means the tag.
- `git lfs migrate --everything` leaves out a tag that points at a tree or a
  blob. Before, it failed with "can't resolve ref".
- In a SHA-256 repository, `git lfs status` and `git lfs ls-files` work before
  the first commit. Before, `status` failed and `ls-files` listed nothing.
- When the server refuses an `Authorization` header set with
  `http.extraHeader`, the request fails with that 401. Before, the credential
  helpers were asked, and the retry carried two `Authorization` headers.
- `git lfs migrate export` no longer crashes on a pointer that claims a huge
  size. Before, it tried to set aside that much memory.
- Large files are no longer read into memory whole by `git lfs pull` and `git
  lfs checkout` when they look at files in the way, by `git lfs status` and
  `git lfs pointer --file` when they hash a file, or when the index is scanned
  for pointers.
- `git lfs migrate import --fixup` leaves commits that are already on a remote
  alone, and honors `--include-ref` and `--exclude-ref`, like a plain import.
  Before, it rewrote the whole history of the branch. It also moves the other
  branches and tags that point at a rewritten commit.
- `git lfs migrate import` and `export` move an annotated tag to the rewritten
  commit when the tag isn't among the refs being migrated, such as with a
  branch argument. Before, the tag kept pointing at the old commit.
- `git lfs migrate` leaves the existing lines of `.gitattributes` as they are.
  Before, it wrote the file with LF line endings and a final newline, and
  replaced bytes that aren't UTF-8. Lines it adds now end the way the file's
  own lines do.
- The `lfs.<url>.locksverify` key that a push suggests, or sets for a server
  without locking, no longer includes a username and password from the LFS
  URL.
- Settings for a URL, such as `lfs.<url>.locksverify` and `http.<url>.*`, now
  apply when the LFS URL has a username and the key has none, as in Git.
- `git lfs fetch --stdin` and `git lfs push --stdin` stop with exit code 2
  when given arguments after the remote. Before, they printed that the
  arguments were ignored and went on. Other mistakes on the `git lfs push`
  command line, such as a remote that doesn't exist, now exit 2 as well.
- `git lfs status --porcelain --json` prints the porcelain format. Before, it
  printed JSON.
- `git lfs lock`, `unlock`, `locks` and `push` send the server the ref that a
  `git push` of the current branch would update, by `push.default`. Before,
  they always sent the branch it merges from, which is wrong with
  `push.default` set to `current`, and when pushing to another remote than the
  one the branch pulls from.
- `git lfs push <remote> <branch>` sends the server the ref of the branch
  being pushed. Before, it sent the current branch's.
- Only the `http.<url>.extraHeader` key whose URL matches a request best adds
  its headers, and `http.extraHeader` only when no URL matches. Before, every
  matching key added its headers, so a header set for one host couldn't
  replace the one set for all.
- When `git-lfs-authenticate` gives both `expires_in` and `expires_at`,
  `expires_in` decides when to ask again, as the API says. Before, the earlier
  of the two did, so a server whose clock was behind was asked again for every
  request.
- A `Retry-After` header that gives a date is honored. Before, only a number
  of seconds was, and a date fell back to the usual backoff.
- `git lfs track` and `git lfs untrack` print `Not in a Git repository.`
  outside a repository and `This operation must be run in a work tree.` in a
  bare repository or inside the Git directory, on stdout, like the other
  commands. Before, both cases printed `fatal: not in a git repository` on
  stderr.
- `git lfs lock` without a path prints its usage and exits 127, like other
  command lines that can't be parsed. Before, it exited 1.
- `git lfs migrate import` and `git lfs migrate info` no longer accept
  `--remote`, which did nothing there. Only `git lfs migrate export` has it.
- `git lfs migrate` outside a repository prints `Not in a Git repository.` and
  exits 2. Before, `git lfs migrate info` printed nothing and exited 0, and
  the others printed Git's error and exited 1.
- `git lfs clone` reports a hook that it can't install, such as one from a
  template that isn't ours, and exits 2 with the clone made. Before, it said
  nothing and left the clone without that hook.
- A file named by `http.sslCAInfo`, `http.sslCert` or `http.sslKey` that can't
  be read, or has no certificate in it, gets a warning. Before, it was left
  out without a word, and the request failed later with a certificate error.
- When a file can't be cleaned or smudged, as with an object that can't be
  read or stored, the reason is printed. Before, Git only said that the filter
  failed.

## [0.13.0] - 2026-12-02

Brings behavior closer to upstream in many small ways: exit codes, the default
remote, credential handling, and the output of `env`, `fetch`, `track`, and
`status`. Also fixes `git lfs migrate` leaving a branch cut short when a
rewrite fails.

### Fixed

- `git lfs migrate` leaves every branch where it was when the rewrite fails.
  Before, a failure partway through could leave a branch at the last commit
  that got through, with the later commits only reachable from the reflog.
- `git lfs migrate` works on histories with names that aren't UTF-8. Author
  and committer names, file names, and tag names keep their bytes. Before, one
  such name stopped the rewrite.
- `git lfs migrate` keeps a commit's `encoding` header and its message as
  written, so a commit with nothing to convert comes out unchanged. Before,
  the message was converted to UTF-8 and the header dropped.
- `git lfs migrate` rewrites a signed tag with its message and signature kept,
  like upstream. Before, it stopped at the first one.
- A file whose name isn't UTF-8, such as one in Latin-1, can be added and
  checked out. Before, Git's filter stopped with `invalid utf-8 sequence` and
  the `git add` or checkout failed.
- `git lfs track` escapes a backslash and a `#` anywhere in a pattern, like
  upstream. Before, `git lfs track 'a\b.bin'` wrote a line that matched
  `ab.bin` instead.
- `git lfs track` skips a pattern that matches a forbidden file such as
  `.gitattributes`, and tracks the others, like upstream. It only fails if that
  leaves nothing new to track. Before, one such pattern stopped them all.
- `git lfs track` marks read-only files as modified too, such as lockable ones,
  so Git converts them. Before, they were silently left out. If a file can't be
  marked, it says so and exits 2, like upstream.
- `GIT_LFS_TRACK_NO_INSTALL_HOOKS` is read as a boolean, like upstream, so `0`
  or `false` leaves the hooks on. Before, any value turned them off.
- `git lfs status` in a subdirectory shows paths relative to it, like upstream:
  `a.dat`, not `../../sub/dir/a.dat`.
- Sizes are printed like upstream's, in powers of 1000 and rounded: `2.5 KB`
  and `12 KB`. Before, `git lfs ls-files --size`, `prune`, and `migrate` used
  powers of 1024 with two decimals, and the progress lines wrote `kB`.
- `git lfs migrate --above` and `migrate info --unit` read units like upstream:
  `kb`, `mb`, and so on as powers of 1000, and `kib`, `mib`, and so on as
  powers of 1024. Before, `1kb` meant 1024 bytes, `1kib` was an error, and so
  `--above` used a different threshold than upstream. A bare `k`, `m`, or `g`
  is now an error, as in upstream.
- Without a remote on the command line, the remote that the current branch
  tracks is used, then `remote.lfsdefault`, then the only remote or `origin`,
  like upstream. Before, it was always `origin` or the only remote, so a branch
  that tracks another remote fetched its objects from the wrong server. `git
  lfs env` shows `Endpoint=` only when that remote is `origin`, and
  `AccessUpload` is the push remote's.
- `git lfs fetch --recent` without a remote looks at the recent branches of the
  default remote only, like upstream. Before, it looked at every remote's.
- A setting for a repository's URL, such as
  `lfs.https://example.com/org/repo.access`, also applies to its LFS endpoint,
  `https://example.com/org/repo.git/info/lfs`, like upstream.
- The URL of the last `git fetch` is used as a last resort only when it's on
  the first line of `FETCH_HEAD` and is made of letters, digits, and `/.-:_`,
  like upstream.
- Once a server is known to want a username and password, they are sent
  with the first request of each command, like upstream. Before, every
  command first made a request without them and got a 401.
- Credentials are asked for with the URL of the default remote when no remote
  is named, as Git itself asks, like upstream. Before, the query had the LFS
  endpoint's URL, so with `credential.useHttpPath` a helper kept a second
  entry.
- A username in a remote's URL, as in `https://alice@example.com/repo`, is sent
  with the credential query, to get that user's password, and an askpass
  program is asked for the password only, like upstream. Before, the first
  request went out with that username and an empty password.
- `warning: current Git remote contains credentials` is printed when a URL has
  a password, like upstream.
- `git lfs migrate` fetches the remotes before it leaves out what they already
  have, like upstream. `--skip-fetch` turns that off. Before, it never fetched,
  so the flag did nothing. In a bare repository, nothing is left out.
- `git lfs migrate import --no-rewrite` commits only the files it converts.
  Before, anything else that was staged went into the commit.
- An askpass program may answer with an empty username or password, like
  upstream. A token as the username often has no password. Before, the
  credentials were dropped.
- A credential helper that fails isn't asked again in the same run, and when
  `git credential approve` fails, the credentials aren't kept for the rest of
  the run either, like upstream. `credential fill error` is only printed with
  `GIT_TRACE`.
- `git lfs push --object-id` finds an object that is only in a Git alternate,
  as a push of a branch already did.
- `lfs.storage` is supported: it names the directory for LFS objects and
  temporary files, in place of `.git/lfs`. A relative path is taken from the
  Git directory. Before, the setting was ignored.
- `git lfs env` prints what upstream does, in the same order:
  - `AccessDownload`, `AccessUpload`, and the `auth=` of an endpoint show
    `lfs.<url>.access` also when the URL has a username, and in lower case.
    Before, the two access lines always said `none`.
  - `LocalReferenceDirs` lists the LFS objects of repositories in Git's
    alternates file. Before, it was always empty.
  - The `FetchExclude`, `FetchInclude`, and `Extension[N]` lines are printed
    when those are configured.
  - The blank lines before the `GIT_` variables and the filter settings are
    gone, and `LfsStorageDir` comes after `PruneRemoteName`.
- `git lfs fetch --all` fetches every object, whatever `lfs.fetchinclude` and
  `lfs.fetchexclude` say, like upstream, and says that it ignores them. Before,
  it left out the objects they exclude.
- `git lfs fetch` says on stderr what it fetches, like upstream: `Fetching
  reference refs/heads/main` for each ref, `Fetching all references...` with
  `--all`, and the recent branches and days that `--recent` covers.
- `git lfs pointer` prints SHA-256 blob IDs in a SHA-256 repository, as `git
  hash-object` does there. Before, they were SHA-1.
- The `creds: filling with GIT_ASKPASS` lines are only printed with
  `GIT_TRACE`, like upstream.
- `git lfs uninstall` also removes hooks that an older version of Git LFS
  installed. Before, it left them unless they matched the current hook.
- A command line that can't be parsed, such as an unknown command or flag,
  exits 127, like upstream. Before, it exited 2.
- `git lfs fetch` refuses `--all` with `--recent`, `--include`, or `--exclude`,
  and `--json` with `--prune`, like upstream. Before, it accepted them.
- `git lfs fetch` exits 2 when objects fail to download or an argument is
  wrong, like upstream. Before, it exited 1. `git lfs logs show` does the same
  for a log that doesn't exist.
- `git lfs status` in a bare repository exits 128, like upstream. Before, it
  exited 1.
- SSH remote URLs are read the way Git reads them. An IPv6 address works, as in
  `ssh://git@[::1]:22/repo` and `git@[::1]:repo`, and so does a port in the
  scp-like form, `[git@host:2222]:repo`, and a colon without a port,
  `ssh://host:/repo`. Before, these gave a broken host or LFS endpoint.
- A netrc entry matches an IPv6 host, as `machine ::1` for
  `http://[::1]:8080/`. Before, no entry could.
- Commands that read objects through `git cat-file` or scan history with `git
  log`, such as `git lfs status`, `fsck`, `prune`, and `fetch --recent`, no
  longer hang when Git writes a lot to stderr. When Git fails there, the error
  now says what Git said.
- `git lfs filter-process` no longer holds each file in memory, so `git add` on
  a large file takes a few megabytes. Before, it took about three times the
  file's size. `git lfs smudge` no longer does either, for a file that isn't a
  pointer.
- `git lfs` without a command exits 0 after printing the help, like upstream.
  Before, it exited 1.
- A credential request whose URL has a line feed, a null byte, or, with
  `credential.protectProtocol` on, a carriage return, is refused before Git
  runs, like upstream. Before, Git got the request cut off at that value, so a
  credential helper could still be asked, and even prompt, for the host's
  credentials, and its output could get mixed into git-lfs's.

## [0.12.1] - 2026-11-30

Fixes discrepancies with upstream that were found in the process of porting
most of the test suite to Rust.

### Fixed

- Messages from Git credential helpers are shown, like upstream. Before, they
  were hidden, and a command that started the `git credential-cache` daemon
  could wait for it to exit.
- `git lfs env` lists only `basic` as the download and upload transfer methods
  when `lfs.basictransfersonly` is set, like upstream. Transfers already used
  only `basic`.
- `git lfs env` shows the configured values of the `lfs.fetchrecent*` and
  `lfs.prune*` settings, like upstream. Before, it always showed their
  defaults. Fetch and prune themselves already used the settings.
- `git lfs migrate import --above` escapes a backslash in a file's path in the
  `.gitattributes` line it writes for that file, like upstream.  Before, the
  line matched a different file, so the converted file wasn't tracked.
- `git lfs migrate import` and `migrate export` escape the `--include` and
  `--exclude` patterns they write to `.gitattributes`, like upstream: a
  backslash is doubled and a `#` gets a backslash. Before, export didn't escape
  them at all, so a pattern with a space wrote a broken line, and import wrote
  a backslash as is, which matched a different file.
- `git lfs migrate export` leaves commits already on a remote alone, like
  upstream and like `migrate import`. Before, it rewrote them too. As with
  import, `--everything`, `--include-ref`, and `--exclude-ref` turn this off.
- `git lfs migrate export` writes the `.gitattributes` line for an `--exclude`
  pattern with `-text`, like upstream.
- `git lfs migrate import --fixup` and `migrate info --fixup` let a directory's
  `.gitattributes` take precedence over the root's, like upstream, also when
  the directory's name sorts before `.gitattributes`, such as `-dir`. Before,
  the root's won for such a directory.
- The `--include` and `--exclude` patterns of `git lfs migrate` match like
  `.gitattributes` patterns, as upstream. `a.txt` matches a file of that name
  in any directory, and `/a.txt` only the one at the root. Before, `a.txt`
  matched only at the root, and `/a.txt` matched nothing, though `migrate
  import` still tracked it.
- The `--include` and `--exclude` patterns of `git lfs migrate` ignore case
  when `core.ignorecase` is set, like upstream.
- `git lfs migrate info --top` accepts zero or a negative number and then shows
  nothing, like upstream. Before, a negative number was an error.
- `git lfs clean`, `smudge`, and `filter-process` refuse stdin that's a
  terminal or other character device, like upstream, saying they should be run
  by Git. Before, run by hand, they waited for input, or for `/dev/null`
  cleaned an empty file, and installed the hooks either way.
- `git lfs pointer --stdin` refuses stdin that's a character device, such as
  `/dev/null`, like upstream, with upstream's message. Before, it only refused
  a terminal, and printed an empty pointer section for the rest.
- `lfs.<url>.locksverify` applies to every LFS endpoint under the URL, such as
  `lfs.https://example.com.locksverify` for all of a server's repositories,
  like upstream. Before, the URL had to be the exact endpoint.
- `git lfs prune` and `git lfs fetch --prune` exit 2, like upstream, when they
  stop because objects to prune are missing on the remote. Before, they exited
  1.
- `git lfs fetch --refetch` skips empty files, as upstream does. Before, it
  tried to download an object for them and exited 1.
- `http.sslCAInfo` is read as a list of trusted CAs, as upstream. Before, only
  a server certificate that was itself in the file was accepted, so a server
  with a certificate issued by one of the file's CAs was rejected.

## [0.12.0] - 2026-11-25

### Added

- `GIT_SSL_NO_VERIFY` turns off certificate verification for every host, like
  `http.sslVerify=false`, and takes precedence over it.
- `git lfs locks --cached` lists the locks from the last search without filters
  or a limit, instead of asking the server. Each such search saves its results,
  separately with and without `--verify`.
- `lfs.ssh.retries` sets how many times a failed `git-lfs-authenticate` is
  retried, 5 by default, like upstream. A server without the command isn't
  retried.
- `git lfs install --manual` prints what to add to each hook instead of
  installing the hooks, like `git lfs update --manual`.

### Changed

- `git lfs install` and `git lfs update` reject `--force` with `--manual` and
  exit 2, like upstream. `update` used to ignore `--force`.
- `git lfs update`, and `git lfs install` in a repository, rewrite old
  `lfs.<url>.access` settings in the local config, like upstream: `private`
  becomes `basic`, and values other than `basic` are removed.

### Fixed

- A failed transfer is retried with a new batch request, like upstream, so it
  gets fresh URLs from the server. An action that is about to expire is renewed
  the same way, where the object used to fail.
- `git lfs migrate import` no longer fails when a commit has an empty
  `.gitattributes` and nothing is added to it, such as with `--above` when no
  file is large enough.
- `git lfs fsck` without a ref also checks the objects of pointers staged in
  the index, like upstream.
- `git lfs pull` checks out the files whose objects did download when others
  fail, then exits with an error, like upstream. It used to check out nothing.
- A failed `git-lfs-authenticate` is reported as such, not as a "malformed
  response body".
- `git lfs locks --verify` updates the local record of our locks from the
  server, like upstream, so `git lfs locks --local` and the hooks see locks
  taken from another clone and stop seeing ones removed elsewhere.
- `git lfs status` no longer lists a file as not staged when only its
  timestamps or permissions changed. It refreshes the index first, like
  upstream.

## [0.11.0] - 2026-11-23

### Changed

- `git lfs uninstall` prints upstream's messages: "Hooks for this repository
  have been removed." when it removes the hooks, and nothing about the
  configuration with `--local` or `--worktree`. It used to say "Local Git LFS
  configuration has been removed.", and said "Global" for `--system` where
  upstream says "System".

### Fixed

- `git lfs migrate export` downloads the objects it needs that aren't local,
  from `--remote` or the default remote, as upstream does. Before, their files
  were left as pointers.
- `git lfs migrate import --fixup` converts files added after the commit that
  adds `.gitattributes`, and keeps symlinks. Before, those files were missed,
  and a history with a symlink failed with "mark not declared".
- `git lfs migrate info --fixup` checks every commit in the range with its own
  attributes, plus `info/attributes` and the global attributes file, as
  upstream does. Before, it looked only at the first ref's tip.
- The post-checkout, post-commit, and post-merge hooks, and `git lfs track
  --lockable`, take your locks from the local record that `git lfs lock` keeps,
  as upstream does, instead of asking the server each time. So they no longer
  contact the server, and no longer make every lockable file read-only with
  `lfs.<url>.sshtransfer=always`. The server is asked only when the record
  can't be read.
- Pure SSH connections are closed with the shared multiplexing connection last,
  as in upstream, so the others can still quit cleanly through it.
- When a pure SSH connection can't be set up, the error includes what ssh
  printed, such as "Permission denied (publickey).", after "Failed to connect
  to remote SSH server:", as in upstream. ssh's messages are read as they come,
  so an ssh that prints a lot no longer hangs the transfer.
- With pure SSH transfers, a connection that failed partway through a transfer
  or lock command is closed instead of reused, so it no longer breaks the next
  command.
- `GIT_ASKPASS`, `core.askPass`, and `SSH_ASKPASS` are run as one program path,
  as by Git and upstream, so a path with spaces works. Before, the value was
  split on whitespace.
- `%f` in an extension command is one argument, so a path with spaces reaches
  the extension whole, as in upstream.
- Smudging through extensions writes nothing unless every extension's output
  matches the pointer. Before, the last extension's output was written before
  it was checked.
- Cleaning through extensions stores nothing when an extension fails.  Before,
  the last extension's output was stored before its exit status was checked.
- `.git/info/attributes` wins over every `.gitattributes`, as in Git, for
  deciding which files are lockable, tracked, or locked. Before, it lost to
  them. In a linked worktree, the main repository's `info/attributes` is read,
  where before none was.
- `git lfs clone` from a local path downloads the LFS objects. Before, the
  transfer always failed with "expected value at line 1 column 1".
- `git lfs clone --bare` and `--no-checkout` fetch the current ref's objects
  without checking them out, and `--bare` installs the hooks, as in upstream.
  Before, they downloaded nothing.
- `git lfs clone` exits 2 when `git lfs pull` fails in a submodule, as in
  upstream. Before, it exited 0.
- `git lfs clone -bmain` no longer reads the `n` in `main` as `--no-checkout`.
  Bundled short options are read as Git does.
- `git lfs uninstall` removes the hooks even when a filter setting can't be
  unset, and prints that as a warning, as in upstream. Before, it stopped at
  the first setting and left the hooks in place.
- `git lfs fetch --prune` prunes even when there's nothing to download, does a
  dry run of the prune with `--dry-run`, and fails when the prune fails, as in
  upstream. Before, it skipped the prune in the first two cases and ignored its
  errors.
- `git lfs prune` exits 2 with "Prune failed, see errors above" when it can't
  delete an object, as in upstream, after listing each file it couldn't remove.
  Before, it exited 0.
- `lfs.skipdownloaderrors` and `GIT_LFS_SKIP_DOWNLOAD_ERRORS` work with the
  filter process that `git clone` and `git checkout` use, as in upstream.  A
  failed download leaves the pointer in the file and the checkout goes on.
  Before, only `git lfs smudge` read them.
- `git lfs checkout` no longer stops when a file's object isn't local and its
  directory doesn't exist. It writes the pointer, says "Skipped checkout for
  ..., content not local. Use fetch to download." like upstream, and checks out
  the other files.

## [0.10.0] - 2026-11-23

### Security

- The `http.<url>.*` TLS settings (`sslVerify`, `sslCAInfo`, `sslCert`,
  `sslKey`) and `http.<url>.cookieFile` are looked up for each request's URL,
  like upstream. Before, the LFS endpoint's settings were used for storage
  hosts too, so `sslVerify=false` for the endpoint also turned off certificate
  checks for downloads and uploads on other hosts.

### Added

- Client certificate keys encrypted with a passphrase work, in OpenSSL's legacy
  PEM format with `Proc-Type: 4,ENCRYPTED`. The passphrase comes from the
  credential helpers, which are asked with `protocol=cert` and the path in
  `http.sslKey`, like upstream.
- SSH clients other than OpenSSH work, as in upstream. The variant comes from
  `GIT_SSH_VARIANT` or `ssh.variant` (`ssh`, `simple`, `plink`, `putty`,
  `tortoiseplink`, or `auto`), or is guessed from the program name, so `plink`
  and `TortoisePlink` are detected. PuTTY gets `-P` for the port, TortoisePlink
  also gets `-batch`, and only OpenSSH shares connections or gets `--` before a
  host starting with `-`. Other variants get that host with the dashes
  stripped.
- `lfs.defaulttokenttl` gives a lifetime in seconds to a `git-lfs-authenticate`
  response that has no expiry, as in upstream, for servers that enforce one
  without sending it.
- `lfs.ssh.automultiplex` turns off sharing one SSH connection between pure SSH
  transfers.

### Fixed

- An `expires_in` of 0 from `git-lfs-authenticate` means no expiry, as in
  upstream, so the response is reused. Before, it counted as already expired,
  and ssh ran before every request.
- An `Authorization` header from `git-lfs-authenticate` is the only credential
  sent with a request, as in upstream. Before, a 401 made the credential
  helpers fill in credentials too, and both headers were sent, until the
  attempts ran out.
- With `lfs.locksverify=true`, any failed lock check stops the push, as in
  upstream, including a connection error, an SSH error, or an unexpected
  status. Before, only a 5xx, 401, or 403 did. A 404, like a 501, means the
  server has no locking API, so it sets `lfs.<url>.locksverify` to false and
  the push goes ahead. Without the setting, a failed check says how to turn it
  off.
- `git lfs locks --verify` can't be combined with `--local`, `--path`, or
  `--id`, as in upstream.
- Network errors say what went wrong, such as an untrusted certificate or a
  refused connection. Before, they only said "error sending request for url
  (...)".
- Boolean environment variables and settings are read like upstream: `true`,
  `1`, `on`, `yes`, and `t` are true, `false`, `0`, `off`, `no`, and `f` are
  false, and empty means the default. Before, `GIT_LFS_SKIP_PUSH=false` skipped
  the push and `GIT_LFS_SKIP_SMUDGE=no` skipped smudging, and some settings
  didn't accept every spelling. As in upstream, any other value is false.
- `lfs.forceprogress` is read, like `GIT_LFS_FORCE_PROGRESS`.
- `http.sslCert` and `http.sslKey` send a client certificate without
  `http.sslCAInfo`, and with `http.sslVerify=false`. Before, they were ignored
  unless `http.sslCAInfo` was set.
- `git lfs migrate` works with an annotated tag that points at another tag, and
  the outer tag points at the rewritten inner one. It failed before rewriting
  anything. `migrate` now needs Git 2.24 or later.
- A leading `~` in `http.sslCert`, `http.sslKey`, and `http.cookieFile` is
  expanded to the home directory.
- An attributes file with a pattern upstream can't parse, such as `[[:space]]`
  with an unclosed character class, is ignored as a whole, like upstream. With
  `GIT_TRACE`, a line says which pattern and why.

## [0.9.0] - 2026-11-23

### Security

- `.lfsconfig` values containing a newline can no longer add other settings,
  such as `lfs.url`. A cloned repository could use this to change where LFS
  objects are sent.
- Batch, lock, download, and verify requests follow redirects with upstream's
  rules: credentials aren't sent on after a redirect to another origin,
  including from HTTP to HTTPS on the same host and port, and redirects from
  HTTPS to HTTP are refused. Uploads already worked this way.
- An SSH host starting with `-`, such as `-oProxyCommand=...` in an `ssh://`
  URL, is no longer read by ssh as an option when running
  `git-lfs-authenticate`.
- `.lfsconfig` can only set `access` keys under `lfs.`, such as
  `lfs.<url>.access`, as in upstream. Other keys ending in `.access` are
  ignored with a warning.
- Objects in a batch response that weren't requested are skipped with "The
  server returned an unknown OID.", like upstream. A server could otherwise get
  any local object whose OID it knew uploaded to it.

### Added

- `lfs.tusTransfers` offers the server resumable uploads with the tus.io
  protocol. An interrupted upload resumes where the server stopped.
- `GIT_LFS_PROGRESS` names a file that uploads, downloads, checkouts, and the
  clean and smudge filters append progress lines to, in upstream's format.
- Downloads ask for gzip-compressed responses, as upstream does. Set
  `lfs.transfer.httpDownloadEncoding`, or
  `lfs.transfer.<url>.httpDownloadEncoding`, to `zstd` to ask for zstd instead.
  Batch API requests also accept gzip.
- `lfs.remote.autodetect` downloads objects for a checkout from the remote
  whose branch contains the commit being checked out, and
  `lfs.remote.searchall` tries every remote when a download fails. They help
  when commits come from more than one remote, such as a fork.
- Custom transfer adapters, set up with `lfs.customtransfer.<name>.path`,
  `args`, `concurrent`, and `direction`. They're offered to the server in each
  batch request, and used when the server picks one.  `lfs.basictransfersonly`
  offers only `basic`.
- Remotes with a `file://` URL or a local path work for fetching and pushing
  LFS objects, through the built-in `lfs-standalone-file` adapter and the new
  `git lfs standalone-file` command.
- `lfs.standaloneTransferAgent` and `lfs.<url>.standaloneTransferAgent` name a
  custom adapter that moves objects without an LFS server. No batch request or
  lock check is sent.
- `git lfs ls-files` takes `--include` and `--exclude` patterns, and a second
  ref: `git lfs ls-files <a> <b>` lists the LFS files changed in the commits
  after `<a>` up to `<b>`. Its usage errors now go to standard error and exit
  2, as in upstream.
- `git lfs dedup` replaces LFS files in the working tree with copy-on-write
  clones of their stored objects, on file systems that support it, such as
  Btrfs, XFS, APFS, and ReFS. `--test` only checks for support.
- `git lfs completion bash|fish|zsh` prints a shell completion script for `git
  lfs` and `git-lfs`. It completes commands, options, and the values some
  options take. Scripts installed from upstream Git LFS work too.
- Pushes use `lfs.pushurl`, `remote.<name>.lfspushurl`, and
  `remote.<name>.pushurl` when set, and `url.<base>.pushInsteadOf` aliases.
- The lock commands, and lock verification on push, use the push remote
  (`branch.<name>.pushRemote`, `remote.lfspushdefault`, or
  `remote.pushDefault`) and its push URL, like upstream.
- `core.sshCommand` is read when neither `GIT_SSH_COMMAND` nor `GIT_SSH` is
  set.
- `lfs.transfer.maxRetryTime` limits how long a `Retry-After` delay is waited
  for, 300 seconds by default. A server asking for longer fails the transfer
  instead.
- When an SSH server has no `git-lfs-authenticate`, requests go to the HTTPS
  endpoint guessed from the SSH URL, as the server discovery spec says, instead
  of failing.
- `lfs.transfer.maxRetries` and `lfs.transfer.maxRetryDelay` set the number of
  retries and the longest delay between them. The defaults are upstream's: 8
  retries, with a delay starting at 250 milliseconds and doubling up to 10
  seconds. It used to start at 100 milliseconds and go up to 30 seconds.

### Changed

- `git lfs migrate import` and `export` ask before overwriting uncommitted
  changes, like upstream, instead of refusing. `--yes` (now also `-y`) skips
  the question, and `export` now honors it too.
- A failed object is reported as `[<oid>] <error>`, like upstream.
- `GIT_TRACE` output has upstream's `HTTP: <method> <url>` line for each
  request and `HTTP: <status>` line for each response.
- `exec:` lines in `GIT_TRACE` output quote each argument, like upstream, so
  they show exactly what was run.
- `GIT_SSH_COMMAND` and `core.sshCommand` run with `sh -c`, like Git and
  upstream, so they can hold quoted arguments. `GIT_SSH` is run as one path, so
  it can contain spaces. Both were split on whitespace before.
- The path of an `ssh://` URL is percent-decoded, like upstream, so
  `ssh://host/my%20repo` refers to `/my repo`.
- Error messages match upstream's wording: a corrupt download says how many
  bytes were written, a batch response that isn't valid JSON says "Unable to
  parse HTTP response for POST <url>", and failed `fetch` and `pull` runs name
  the endpoint, as in "Failed to fetch some objects from '<url>'".
- A failed smudge download prints upstream's "Error downloading object" line
  with the cause. The `smudge` command then writes the pointer and exits 2,
  like upstream, and with `lfs.skipDownloadErrors` it exits 0.  Under `git
  checkout` and `git pull`, Git only reported "smudge filter lfs failed"
  before.
- `GIT_TRACE` output has upstream's `tq: starting transfer adapter` line.
- A batch request that fails to connect is sent again at once, up to
  `lfs.transfer.maxRetries` times, like upstream, instead of being retried with
  backoff. Over SSH this no longer runs `git-lfs-authenticate` again for each
  attempt.

### Fixed

- Uploads, downloads, and verify requests that get a 401 are sent again with
  credentials, as upstream does. They come from the LFS or remote URL when it's
  on the same host, or else from the credential helpers.  `lfs.<url>.access` is
  then set to `basic` for the storage URL, so later runs send credentials up
  front.
- With `GIT_LFS_FORCE_PROGRESS`, transfers print their meter's starting line
  too, and `git lfs fetch` prints its line when the batch request fails, as
  upstream does.
- `git lfs fsck` checks the objects in the ref's tree, not in its whole
  history, as in upstream. `git lfs fsck a..b` still checks the commits in the
  range.
- Pushing to a local path fails when an object is missing locally, and respects
  `--dry-run`, as for other remotes.
- `git lfs ls-files` no longer lists empty files, as in upstream.
- `git lfs track` prints `Touching` lines only with `--verbose` or `--dry-run`,
  as upstream does.
- `git lfs track` and `untrack` pick the line ending for `.gitattributes` like
  upstream: the file's own, if it already has `filter` or `lockable` lines,
  then CRLF if `core.autocrlf` is true, then the platform's. On Windows, that's
  now CRLF by default.
- `git lfs migrate import` and `export` handle the same file content at two
  paths when only one of them matches `--include` and `--exclude`. Before, the
  first path decided for both. With `--above`, each path gets its own
  `.gitattributes` line.
- `git lfs env` warns when an `lfs.*` setting is set more than once with
  different values, as upstream does.
- With `http.cookieFile` set to an empty file, cookies that the server sets are
  kept and sent back, as upstream does. Before, they were dropped.
- An `href` from `git-lfs-authenticate` containing a control character, such as
  a newline, is rejected like upstream. It used to be silently stripped.
- `push` prints its progress line even when the whole upload fails, and the
  percentage in progress lines is padded to three characters, like upstream.
- `GIT_CURL_VERBOSE` output no longer shows a `Content-Length` for uploads the
  server asked to be chunked. None was sent.
- A push over pure SSH uses one SSH session for lock verification and uploads,
  like upstream, instead of opening a second one.

## [0.8.0] - 2026-11-21

### Security

- With `http.sslCAInfo` set, the server must prove it holds the private key of
  the certificate in that file. Before, any server presenting a copy of the
  certificate was accepted.
- SSH remotes quote the repository path for the server's shell, as upstream
  does. Before, a path containing shell syntax, which a cloned repository's
  `.lfsconfig` can set through `lfs.url`, could run commands on the server.
- When an upload is redirected to another host, the upload's credentials are no
  longer sent there, and redirects from HTTPS to HTTP are refused, as in
  upstream.
- `http.<url>.extraHeader` values are only sent to URLs they match. Before,
  headers scoped to the LFS server were also sent to the storage hosts that
  uploads and downloads go to.
- An `http.sslVerify` value that isn't a boolean, such as a typo, no longer
  turns off certificate verification. A warning names the value. Upstream turns
  verification off in this case.
- Passwords in remote URLs no longer appear in error messages or in `git lfs
  env`.
- `GIT_CURL_VERBOSE` output masks Basic credentials in all headers, including
  those from `http.extraHeader` and transfer actions, as upstream does. Set
  `LFS_DEBUG_HTTP` to show them.
- Pure-SSH downloads are written to a temporary file instead of memory. A
  server announcing a huge object size could crash the client.

### Added

- Pure-SSH transfers. For SSH remotes whose server provides `git-lfs-transfer`,
  uploads, downloads, and locking all run over SSH, with no HTTPS endpoint
  needed. Configure with `lfs.<url>.sshtransfer` (see Changed below).
- Credential helpers can return credentials with an auth type, such as Bearer
  tokens, and can run multistage authentication handshakes.
- The server's WWW-Authenticate headers are passed on to credential helpers.
  Set `credential.skipwwwauth` to turn this off.
- When the server rejects credentials, git-lfs asks for new ones, so the next
  helper gets a turn. After three attempts it fails with *too many
  authentication attempts*.
- `lfs.concurrentTransfers` now limits the number of parallel transfers.
- `lfs.transfer.maxverifies` sets how often a failed verify request is retried
  (default and minimum 3).
- Uploads follow HTTP redirects.
- `git lfs track` sets `lfs.repositoryformatversion` to 0 if it's unset, and
  refuses to run if it's set to anything else.
- `GIT_CURL_VERBOSE` output includes the Authorization header (masked), so you
  can confirm credentials were sent.

### Changed

- Building from source needs Rust 1.95 or newer.
- SSH remotes now try pure-SSH transfers first, and fall back to
  `git-lfs-authenticate` and HTTPS if the server doesn't support them. This
  matches upstream. Set `lfs.<url>.sshtransfer` to `never` for the old
  behavior, or to `always` to disable the fallback.
- Approved and rejected credentials now go only to the first credential helper
  that handles them, not to every helper, matching upstream.

### Fixed

- `git lfs migrate import` no longer converts `.gitattributes` files in
  subdirectories into LFS pointers.
- `git lfs migrate --everything` no longer rewrites the stash or notes, bisect,
  and replace refs, matching upstream.
- `git lfs migrate import` keeps non-ASCII file names. Before, a file like
  `café.bin` was renamed to `caf\303\251.bin` in the rewritten history.
- `git lfs migrate import --fixup` and `--no-rewrite` refuse to run with
  uncommitted changes unless `--yes` is given, like the other modes and
  upstream. `--fixup` used to discard them.
- Hooks go where Git runs them when `core.hooksPath` is set in the global or
  system config. Before, they went to `.git/hooks`, so the pre-push hook never
  ran and pushes left LFS objects behind. A relative `core.hooksPath` in a bare
  repository is resolved inside the repository, as Git does.
- `git lfs prune` refuses to run when a worktree is on a branch with no
  commits. Before, `--force` deleted the objects of staged files.
- `git lfs prune` no longer applies `lfs.fetchinclude`, which made it delete
  objects that the current checkout needs. As in upstream, only
  `lfs.fetchexclude` affects what it keeps.
- `git lfs prune --verify-remote` checks the remote set by
  `lfs.pruneremotetocheck`, as its documentation says, instead of the default
  remote.
- `git lfs prune` no longer tries to delete the null device when the store
  holds a file named after the empty object.
- `git lfs fetch` with refs lists objects in the same order on every run.

## [0.7.0] - 2026-05-13

### Added

- `git lfs merge-driver`, a Git merge driver for LFS files. It merges the file
  contents and stores the result as a new pointer.
- `git lfs logs`, for viewing and clearing crash logs.
- `git lfs clone --recursive` pulls LFS content in submodules too.
- Objects in the LFS store respect `core.sharedRepository`.
- `http.cookieFile` is honored, for servers and proxies that require a session
  cookie.
- Expired upload and download links are reported as expired, instead of being
  sent to the server.
- `url.<base>.pushInsteadOf` applies to upload URLs when
  `lfs.transfer.enablehrefrewrite` is set.
- `git lfs ls-files --deleted` lists files deleted in earlier commits.

### Fixed

- `git lfs ls-files` lists staged files that aren't committed yet, and works
  from subdirectories.
- `git lfs ls-files --all` with a ref argument fails with an error instead of
  ignoring the ref.
- `git lfs ls-files --json` output matches upstream's formatting.
- `git lfs smudge` honors `lfs.fetchinclude` and `lfs.fetchexclude`.
- `git lfs track` understands attribute macros such as `[attr]lfs`.
- `git lfs track` no longer rejects patterns like `**/*` in a fresh repository.
- `git lfs push --all` counts objects the server already has as done, so
  progress reaches 100%.
- `git lfs push` exits with code 2 when an upload fails, matching upstream.
- Stale temporary files under `.git/lfs/tmp` are cleaned up.
- A negative object size from the server is reported as *invalid size*.
- A credential trace line no longer appears unless `GIT_TRACE` is set.

## [0.6.0] - 2026-05-13

### Added

- SSH remotes authenticate through `git-lfs-authenticate` on the server.
- Credentials come from `.netrc`, from `GIT_ASKPASS`, `core.askpass`, or
  `SSH_ASKPASS`, and from the remote URL itself (`https://user:pass@host`).
- `credential.useHttpPath` and `credential.protectProtocol` are honored.
- `http.extraHeader` adds headers to LFS requests.
- Interrupted downloads resume where they stopped, if the server supports it.
- Batch requests and transfers are retried up to 8 times on rate limits and
  server errors, as in upstream, and a server's Retry-After header is honored.
- Uploads set a Content-Type based on the file contents. Set `lfs.contenttype`
  to false to always send `application/octet-stream`.
- `git lfs fetch --recent` also fetches recently changed refs and files,
  controlled by the `lfs.fetchrecent*` settings.
- `git lfs prune --verify-remote` only deletes objects the server still has.
  `--verify-unreachable` and `--when-unverified` control what happens to the
  rest.
- `git lfs pointer --file` applies configured LFS extensions. Use
  `--no-extensions` to skip them.
- `git lfs ext list` takes extension names to filter the list.

### Changed

- `git lfs prune` keeps objects needed by recent refs and commits, unpushed
  commits, stashes, the index, and other worktrees, matching upstream.
  `--force` and `--recent` relax these rules.
- `git lfs fetch <ref>` fetches only the files at that ref, not its history.
  Use `--all` or `--recent` for older versions.
- Error messages for authentication and fetch failures match upstream, and
  include the server's own message when it sends one.

### Fixed

- `git lfs prune`, `git lfs install`, and `git lfs env` work correctly from a
  linked worktree.
- A missing or failing askpass program no longer stops the configured
  credential helper from being tried.
- Credentials are requested again after a 403, not only after a 401.

### Documentation

- Every man page has been reviewed, and most gained examples. The
  `git-lfs-prune` and `git-lfs-fetch` man pages explain the retention and
  recent-files settings.
- The `git-lfs-config(5)` man page is a full reference of the supported
  settings.
- Installation instructions for Homebrew, apt, dnf, and `cargo install`.
- Numbered lists in man pages render correctly.

## [0.5.0] - 2026-05-03

### Added

- Release packages: binaries for Linux, macOS, and Windows (x86_64 and
  aarch64), DEB and RPM packages, and a source tarball with man pages.  The
  Linux packages are named `git-lfs-rs`, so they don't conflict with
  upstream's, but still install the `git lfs` command.
- Upstream's short flags, such as `-a` for `--all` and `-d` for `--dry-run`, on
  `fetch`, `push`, `track`, `install`, `uninstall`, `update`, `pre-push`, and
  `filter-process`.

### Changed

- Release binaries are smaller and faster.

### Fixed

- `git lfs smudge` honors `lfs.skipdownloaderrors` and
  `GIT_LFS_SKIP_DOWNLOAD_ERRORS`, and leaves the pointer in place when a
  download fails.
- `git lfs migrate info --unit` works, and accepts units without a number
  (`--unit=kb`).
- Batch responses from older servers that use `_links` instead of `actions` are
  understood.
- `git lfs ls-files` outside a repository fails with *Not in a Git repository*,
  like the other commands.
- `git lfs ls-files -- --all` suggests `--all --` instead of looking for a ref
  named `--all`.
- `git lfs ls-files --debug` output matches upstream.

### Documentation

- Man pages and `--help` text for every command follow upstream's descriptions,
  and many gained examples. The `migrate` subcommands have their own pages.
- Every man page says where to report bugs, so reports reach this project
  rather than upstream.
- `--help` output no longer shows Markdown backticks.

## [0.4.0] - 2026-05-02

### Added

- `git lfs update` installs or upgrades the Git hooks, honoring
  `core.hooksPath`. `--manual` prints instructions instead, and `--force`
  overwrites hooks you've edited.
- `git lfs install` and `git lfs uninstall` accept `--system`, `--worktree`,
  and `--file`. `git lfs uninstall hooks` removes only the hooks.
- `git lfs track --no-modify-attrs` tracks files without editing
  `.gitattributes`.
- `git lfs locks --local` lists your own locks without contacting the server.
- `git lfs fsck` accepts a commit range (`a..b`).
- LFS extensions run when files are checked out, by smudge, `git lfs pull`, and
  `git lfs checkout`.
- Client certificates, with `http.sslCert` and `http.sslKey`.
- `lfs.transfer.batchSize` is honored.
- Pushing to a remote that is a local path copies LFS objects directly.
- Without a configured remote, the LFS endpoint is taken from the last `git
  fetch`, so `git archive` works after fetching from a URL.
- After a successful Basic authentication, `lfs.<url>.access` is saved, so
  later runs send credentials straight away.
- `GIT_CURL_VERBOSE` shows batch request bodies.

### Changed

- `git lfs pull`, `git lfs fetch`, and `git lfs checkout` find LFS files
  through the index, so they respect sparse checkouts and work in bare
  repositories.
- `git lfs install` upgrades filter settings and hooks written by older
  versions, and reports conflicting hooks before changing any of them.
  `--force` also repairs duplicated filter settings.
- Leftover temporary files are cleaned up when any command starts.
- Larger objects are transferred first, as in upstream.

### Fixed

- `git lfs push` reports corrupt local objects separately from missing ones,
  and still uploads the rest.
- `git lfs push` no longer counts empty files as LFS objects.
- `git lfs push origin <ref>` works when a file has the same name as the ref.
- The pre-push hook works after a force-push that replaced commits you no
  longer have.
- The pre-push hook checks locks on lockable files that aren't LFS files.
- The pre-push hook uploads objects the server has lost, even when your
  remote-tracking ref says it has them.
- `git lfs pull` and `git lfs fetch` print nothing when there's nothing to
  fetch.
- `git lfs filter-process` honors `lfs.fetchinclude` and `lfs.fetchexclude`,
  and warns about files that should have been pointers but weren't.
- `lfs.fetchinclude` and `lfs.fetchexclude` patterns starting with `/` match
  directories.
- `git clone --reference` keeps LFS objects shared with the reference
  repository.
- `git lfs checkout --to` with `--base`, `--ours`, or `--theirs` works from a
  subdirectory.
- `git lfs track` and `git lfs untrack` honor `GIT_WORK_TREE`.
- `git lfs track` with a pattern starting with `/` marks matching files as
  modified.
- `git lfs untrack` matches patterns containing escaped characters or a leading
  `./`.
- `git lfs fsck` honors negated attribute macros such as `!lfs`, and works with
  an empty working tree when `GIT_DIR` is set.
- `git lfs lock` records the path as typed, without resolving symlinks.
- `git lfs migrate import --fixup` reads `.git/info/attributes` and
  `core.attributesFile`.
- `git lfs install` expands `~/` in `core.hooksPath`, and reports failed Git
  config changes. `git lfs uninstall` warns about them and carries on.
- `git lfs install --local`, `git lfs uninstall --local`, and `git lfs untrack`
  fail with *Not in a Git repository* outside a repository.
- An upload that gets HTTP 503 fails with *LFS is temporarily unavailable*.
- Batch responses that ask for a hash algorithm other than SHA-256 are
  rejected.

## [0.3.0] - 2026-05-01

### Added

- `git lfs migrate export` converts LFS files in history back to regular Git
  files.
- `git lfs migrate import --fixup` converts files that `.gitattributes` says
  should be LFS files but were committed without LFS.
- `git lfs migrate import --yes` skips the prompt about a dirty working tree.
- LFS extensions run when files are added. `git lfs ext` lists the configured
  extensions.
- `git lfs track --filename` treats the pattern as a literal file name.
- `git lfs checkout --to` with `--ours`, `--theirs`, or `--base` writes one
  side of a conflicted file to a path.
- `http.sslcainfo` can pin a CA certificate.
- `url.<base>.insteadOf` applies to the LFS endpoint, and to transfer URLs when
  `lfs.transfer.enablehrefrewrite` is set.
- Clones made with `git clone --shared` reuse the source's LFS objects instead
  of downloading them.

### Changed

- `git lfs env` prints the same settings as upstream.
- `git lfs status` matches upstream more closely, including renames, paths
  relative to the current directory, and bare repositories.
- `git lfs pull` and `git lfs checkout` handle conflicts and bare repositories,
  and `git lfs pull` honors `GIT_LFS_SKIP_SMUDGE`.
- `git lfs fetch --include` matches any path that refers to the same object.
- `.lfsconfig` is read from the index or HEAD when it's missing from the
  working tree. Settings that aren't safe to take from a repository are
  ignored, with a warning.
- Git config `include` directives are followed.

### Fixed

- `git lfs fetch --refetch` replaces corrupt local copies.
- `git lfs fsck` validates refs, and skips symlinks with `--pointers`.
- `git lfs track` honors `core.attributesFile`.
- The pre-push hook accepts a local path as the remote.

### Documentation

- A documentation website with installation instructions, the protocol
  specifications, and a command reference.

## [0.2.0] - 2026-04-29

Initial release: a Rust port of [Git LFS](https://github.com/git-lfs/git-lfs),
compatible with the upstream Go binary at the CLI and protocol level for the
commands below. About 58% of upstream's shell tests pass.

### Commands

- Filters and setup: `clean`, `smudge`, `filter-process`, `install`,
  `uninstall`.
- Transfers: `fetch`, `pull`, `push`, `pre-push`, and the deprecated `clone`.
- Working tree: `checkout`, `status`, `track`, `untrack`, `ls-files`.
- Locking: `lock`, `unlock`, and `locks`, with lock verification on push.
- Migration: `migrate info` and `migrate import`.
- Hooks: `pre-push`, `post-checkout`, `post-commit`, and `post-merge`,
  installed automatically by commands that need them.
- Other: `env`, `version`, `pointer`, `fsck`, `prune`.

### Networking

- HTTPS with rustls, so no system OpenSSL is needed.
- Credentials from `git credential`, cached for the session.
- The LFS endpoint is found the same way as upstream, from `GIT_LFS_URL`,
  `lfs.url`, `remote.<name>.lfsurl`, or the remote's URL.
- Parallel uploads and downloads.

[Unreleased]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.18.0...HEAD
[0.18.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.17.0...v0.18.0
[0.17.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.16.0...v0.17.0
[0.16.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.15.0...v0.16.0
[0.15.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.14.0...v0.15.0
[0.14.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.13.0...v0.14.0
[0.13.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.12.1...v0.13.0
[0.12.1]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.12.0...v0.12.1
[0.12.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.11.0...v0.12.0
[0.11.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.10.0...v0.11.0
[0.10.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.9.0...v0.10.0
[0.9.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.8.0...v0.9.0
[0.8.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.7.0...v0.8.0
[0.7.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.6.0...v0.7.0
[0.6.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.5.0...v0.6.0
[0.5.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.4.0...v0.5.0
[0.4.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.3.0...v0.4.0
[0.3.0]: https://gitlab.com/rustutils/git-lfs-rs/-/compare/v0.2.0...v0.3.0
[0.2.0]: https://gitlab.com/rustutils/git-lfs-rs/-/tags/v0.2.0
