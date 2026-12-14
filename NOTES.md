# Notes

Known gaps, deferred work, and open questions, for maintainers. What has
shipped is in `CHANGELOG.md`, and the last full run of the shell tests is in
`tests/SCOREBOARD.md`.

## Path to 1.0

1.0 means full parity with upstream Git LFS:

- Every upstream shell test has a passing test in `cli/tests/cli/`. Done,
  except the PATHEXT test in `t-path`, which only applies on Windows.
- Complete documentation, `--help` output, and man pages.
- Binary releases for Linux, macOS, and Windows (done since 0.5).
- An audit of our own code's style and design.
- A comparison against upstream, to find differences the tests don't catch.

The library crates keep sharing the binary's version number. Their public
APIs get a pass before 1.0, so they can stay stable after it.

## Upstream

Upstream's Go code (<https://github.com/git-lfs/git-lfs>) is the reference
when the docs are ambiguous. Useful places to look:

- `commands/`: one file per command.
- `lfs/`: pointers, filters, and the scanner.
- `tq/`: the transfer queue and adapters.
- `lfsapi/` and `lfshttp/`: the batch API client and HTTP handling.
- `creds/`: credential helpers.
- `ssh/`: `git-lfs-authenticate` and the pure-SSH protocol.
- `git/`: config, refs, attributes, and the filter protocol.

### What we vendored

- `docs/api/`, `docs/spec.md`, `docs/custom-transfers.md`,
  `docs/extensions.md`: the protocol and format specs.
- `docs/proposals/ssh_adapter.md`: the pure-SSH protocol. Upstream still
  calls it a proposal, but it's the only spec for the protocol that upstream
  and scutiger implement. The rest of `docs/proposals/` is historical, so we
  left it out.
- `tests/`: the shell tests, their fixtures, and the Go helpers they use.

We left out upstream's how-to guides and man pages, since we write our own.

The vendored files come from upstream's `v3.8.1` (`a662a6db`). To update,
diff upstream's `docs/` and `t/` between `v3.8.1` and the new release, and
bring over what changed. The JSON schemas in `docs/api/schemas/` are
symlinks upstream, into `tq/schemas/` and `locking/schemas/`.

Local changes to the vendored tests, which an update must keep:

- `tests/testenv.sh`: paths under `tests/` instead of `t/`, `export
  GIT_TERMINAL_PROMPT`, and `sha256sum` on Linux when `shasum` is missing.
- `tests/testhelpers.sh`: `setup_pure_ssh` uses `tests/scutiger/bin`.
- `tests/t-fetch.sh`, "fetch --json with remote and branches": the b-a
  fallback compares `fetch.json`, not `fetch-dry-run.json`. Upstream's
  version checks the wrong file. Not yet reported.
- `tests/cmd/lfstest-getlimit.go`: defines two constants itself instead of
  importing upstream's internal packages.
- `tests/cmd/`: `lfstest-customadapter`, `lfstest-standalonecustomadapter`,
  and `lfstest-testutils` are ported to Rust. `lfstest-gitserver` is ported
  too, as the `tests/server/` crate. Its server certificate is a leaf issued
  by a CA, not a self-signed CA like upstream's, because rustls rejects a
  CA as a server certificate.

## Known gaps

- **NTLM and Negotiate authentication**, and acting on `LFS-Authenticate`
  access modes. Wait for someone who needs it.
- **`gitoxide-only` can't do everything.** The gitoxide backend still
  hands index updates, fetch and clone to `git`, and ref updates where a
  reference-transaction hook would run, so with
  `lfs.gitBackend=gitoxide-only` those fail. Each is a `self.git(...)` call
  in `git/src/backend/gitoxide/mod.rs`, which names what it does.
- **SOCKS proxies.** Upstream accepts a `socks5://` or `socks5h://` proxy
  in `http.proxy` or the environment. Ours fails the request. It needs
  reqwest's `socks` feature.

Tests that won't pass:

- `t-usage` expects upstream's usage line. Our help output comes from
  clap, so this test stays failing on purpose.

## Known bugs

Found during the docs review and the v3.8.1 test update, not fixed yet.
Where an upstream test fails because of a bug, the entry names it.
"Confirmed" means reproduced with a test or the built binary. The others
come from reading the code.

### Minor differences from upstream

- **The record of the user's locks is `.git/lfs/cache/locks.json`.**
  Upstream keeps it in `.git/lfs/lockcache.db`, in Go's own encoding. When
  that file exists, the first command that reads the record rebuilds ours
  from the server and deletes upstream's, so a clone has one record. If
  the server can't be reached, upstream's file is kept and a warning says
  so. Upstream finds no record after a switch back, and its hooks make
  locked files read-only until `git lfs locks --verify`.
- `git lfs migrate` prints only the last of upstream's progress lines for
  each step, such as `Rewriting commits: 100% (1/1), done.` Upstream also
  updates them while a step runs, on a terminal or with
  `GIT_LFS_FORCE_PROGRESS`, and then lists each ref it moved. `git lfs
  migrate export` prunes as upstream's does, but doesn't print the verbose
  output of `git lfs prune` that upstream's prints on stdout.
- The commit `git lfs migrate import --no-rewrite` makes for a file whose
  name isn't UTF-8 has the name's bytes read as Latin-1 in its default
  message, such as `ÿb.txt` for `\xffb.txt`. `git commit` converts a
  message that isn't UTF-8 that way. Upstream writes the commit itself,
  with the bytes.

## Deliberate differences from upstream

- **Git 2.34 or later is required**, and only `git lfs install` checks.
  Upstream requires Git 2.0, checks in ten commands, and has separate code
  paths for behavior that changed in Git versions up to 2.42. We use the
  newer behavior only, and CI tests against Git 2.34.

- **`git lfs migrate` leaves out the commits the remotes' tags point at,
  as the remote lists them.** Upstream leaves out the local tags of the
  same names. If a tag was moved locally after it was pushed, upstream
  skips the unpushed commits it now reaches and leaves them unconverted.
- **The post-commit hook makes the lockable files of a first commit
  read-only.** Upstream's hook compares the commit with its parent, and
  a commit without one leaves them writable.
- **A relative `GIT_LFS_PROGRESS` path is reported, and the filters carry
  on without the progress log.** Upstream's `git lfs smudge` then writes
  nothing and exits 0, which leaves the file empty.
- **A command that takes no arguments refuses extra ones**, with a usage
  error and exit code 127. Upstream ignores them for most commands, so
  `git lfs status x` exits 0 there, and checks them for a few, such as
  `prune`. Likewise `git lfs uninstall` refuses a mode other than `hooks`,
  where upstream ignores it and removes the global config.
- **`git lfs fetch --all --json` prints only the JSON on stdout.** Upstream
  prints `N objects found, done.` before it, so the output isn't JSON.
  `fetch_all_json_prints_only_json` fails against upstream.
- **`git lfs update` removes an unknown `lfs.<url>.access` that is set
  twice.** Upstream leaves both values. `update_lfs_url_access_set_twice`
  fails against upstream.
- **Outside a repository, `git lfs logs`, `merge-driver` and
  `standalone-file` stop** with `Not in a Git repository.`, as `dedup`
  does. Upstream runs them, and its `git lfs logs clear` then deletes
  `lfs/logs` under the current directory.
- **Crash logs are written for panics and unexpected errors**, such as a
  server error, a Git command that was killed, or an I/O error from the
  disk. Upstream decides at each place a command can fail, so it writes one
  for an invalid ref given to `git lfs fetch`, but not when the server
  answers `git lfs locks --verify` with a 500, which it reports as `EOF`.
  `logs_written_for_a_server_error` fails against upstream. A log lists the
  `GIT_` variables but not `git lfs env`'s settings or the IP addresses.
- **Ctrl-C stops the transfers before exiting.** A custom adapter gets
  `terminate`, and the command waits up to 10 seconds for them, or until a
  second Ctrl-C. Upstream exits at once, without telling the adapter.
  `interrupt_terminates_custom_adapter` fails against upstream.
- **`git lfs track` refuses `--lockable` with `--not-lockable`.** Upstream
  applies `--lockable`.
- **`git lfs fsck` accepts a symmetric range**, such as `a...b`, as Git
  reads it. Upstream can't resolve it.
- **`git lfs track` follows a macro that names another macro**, as Git
  applies it, so `[attr]big lfs` after `[attr]lfs filter=lfs` makes a
  `*.bin big` line tracked. Upstream doesn't list such a line.
- **An extension without a command for a filter is skipped by it**, such
  as one named only by a key like `lfs.extension.foo.other`. Upstream runs
  the empty command, and `git lfs clean` fails.
- **`git lfs clean` fails for an extension whose name a pointer can't
  record**, such as one with a space. Upstream writes a pointer that
  doesn't parse. The same goes for an eleventh extension that changes the
  content, which upstream numbers 10.
- **`git lfs clean` runs three or more extensions.** Upstream fails with
  `extension '<name>' failed with:` and no reason, as of `v3.8.1`.
- **A pointer's size can be up to 2^64 - 1.** Upstream reads it as a
  signed 64-bit integer.
- **`git lfs ext list <name>` prints the name of an extension that isn't
  configured**, with empty settings. Upstream prints an empty name.
- **Attributes in `.gitattributes` may be separated by tabs**, as in Git.
  Upstream splits lines on spaces only, so `git lfs track` doesn't list
  a line like `*.bin<TAB>filter=lfs`, although Git applies the filter.
- **`git lfs migrate import --no-rewrite` keeps other staged changes
  staged.** Upstream leaves them out of the new commit too, but then
  discards them, along with new files that were staged.
- **`git lfs migrate` keeps the bytes of the `.gitattributes` lines that
  stay**, and ends the lines it adds the way the file's lines end.
  Upstream rewrites the file with LF endings and a final newline, and
  drops a line that repeats an earlier one.
- **Objects in a Git alternate are pushed**, with a branch and with `git
  lfs push --object-id`. Upstream reports them as missing, although it
  reads them from there for a checkout.
- **A `.lfsconfig` that can't be parsed is left out**, with the error, and
  Git's own config still applies. Upstream then reads no config at all, so
  a setting like `lfs.url` in `.git/config` is lost too.
- **`git lfs env` hides passwords in endpoint URLs.** Upstream prints
  them, and the output of `git lfs env` is often pasted into bug reports.
- **Progress goes to stderr**, as Git's own does: the `Downloading`,
  `Checking out` and `Uploading LFS objects` lines of `fetch`, `pull`,
  `checkout`, `prune` and `push`, and so does the list of objects a push
  leaves out. Upstream writes them to stdout. That keeps stdout for
  output a script reads.
- **An `http.sslVerify` that isn't a boolean leaves verification on**,
  with a warning. Upstream reads a value it doesn't know, such as `ture`,
  as false, and turns verification off.
- **An encrypted `http.sslKey` fails the request when the credential
  helpers have no passphrase for it.** Upstream crashes.
- **An `http.sslCAInfo` file that can't be read fails the request**, as
  in Git. Upstream ignores the setting then, and checks the server
  against the system's CAs. A client certificate or key that can't be
  used fails the request in both.
- **`git lfs fsck` skips the objects that `lfs.fetchinclude` leaves out**,
  as well as those that `lfs.fetchexclude` names. Upstream only applies
  `lfs.fetchexclude`, so with `lfs.fetchinclude` set it reports every
  object that was never fetched as missing.
- **The `lfs.<url>.locksverify` key that a push suggests or writes has no
  username or password.** Upstream uses the endpoint URL as it is, so a
  password in it is printed and written to the config a second time.
- **Batch requests answered with 408 or 5xx are retried** with backoff,
  like object transfers. Upstream only retries a 429 and fails at once on a
  5xx from the batch API, although it retries a 5xx from storage. A 502 or
  503 from a proxy is often gone in seconds.
- **With `lfs.sshtransfer=always`, a failed pure SSH connection is
  reported**, such as a missing `git-lfs-transfer`. Upstream reports that
  `git-lfs-authenticate` has been disabled by request, which doesn't say
  what went wrong.
- **`git lfs locks --id` over pure SSH lists only that lock.** Scutiger's
  `git-lfs-transfer` ignores the `id` argument, and upstream lists every
  lock it returns.
- **A request follows at most ten redirects**, then fails with `too many
  redirects`. Upstream means to stop after two, but its check never trips,
  so it follows a redirect loop forever.
- **Retries after the first wait a random part of the backoff**, between
  half and all of it. Upstream waits the whole backoff every time, so
  clients that failed together retry together.
- **`lfs.locksverify` accepts `yes` and `on`.** Upstream reads it with Go's
  `strconv.ParseBool`, which treats them as false, unlike its other
  booleans.
- **SSH URLs with an IPv6 address work**, such as `ssh://git@[::1]:22/repo`
  and `git@[::1]:repo`, and so does `ssh://host:/repo`. Hosts are read as
  Git reads them. Upstream gives these URLs no endpoint, though Git clones
  from them. The `SSH=` line of `git lfs env` shows the address in square
  brackets.
- **netrc entries match an IPv6 host without its brackets**, with or
  without a port: `machine ::1` for `http://[::1]/` and
  `http://[::1]:8080/`. Upstream only removes the brackets when the URL
  has a port.
- **A username in the remote's URL, without a password, is passed to the
  credential helpers**, which pick the netrc entry for it. Upstream's first
  request carries Basic auth with that username and an empty password,
  which Go's HTTP client adds for any URL with a username. If the server
  answers with 403, not 401, upstream never asks the helpers. The test
  server does this for `netrctest`, so
  `credentials_from_netrc_for_the_username_in_the_url` fails against
  upstream.
- **An error for credentials that weren't found says why, when a helper
  failed**, such as for a carriage return in the URL's path, with the hint
  to set `credential.protectProtocol=false`. Upstream says only that the
  credentials weren't found, and shows the reason under `GIT_TRACE`.
- **The `User-Agent` is `git-lfs-rs/<version>`**, not upstream's
  `git-lfs/<version>`, so a server can tell the two clients apart. A
  server that only accepts `git-lfs/` needs fixing on its side. Until it
  is, `lfs.useragent` or `GIT_LFS_USER_AGENT` sets the header. Upstream
  has no such setting.
- **`git lfs track` creates `.gitattributes` with the mode of any new
  file**, 0644 with the usual umask. Upstream asks for 0660, which gives
  0640.
- **`git lfs prune` stops when it can't read an index**, of the main
  worktree or a linked one. Upstream carries on as if nothing were staged
  and deletes the objects of staged files.
- **`git lfs migrate import` and `export` refuse a detached HEAD** unless
  a branch is named or `--everything` is given. Upstream rewrites HEAD's
  history but leaves HEAD on the old commits, and moves every local branch
  whose tip it rewrote. `git lfs migrate info` reports on HEAD in both.
- **`git lfs status` on a detached HEAD prints `HEAD detached at <commit>`**,
  as `git status` does. Upstream prints `On branch HEAD`.
- **`git lfs status` finds the working tree file of a name Git quotes**,
  such as `"\377a.dat"` for `\xffa.dat`. Upstream looks for a file with
  the quoted name, so it shows the file as deleted. Below the root, ours
  makes the path relative before quoting it, as `git status` does, where
  upstream joins `../` to the quoted name.
- **On a detached HEAD, lock requests carry no ref.** The locking API's
  ref is a fully qualified ref on the server, and HEAD has none. Upstream
  sends `HEAD`.
- **An invalid pattern fails `fetch`, `pull`, `checkout` and `ls-files`**,
  such as `[abc` in `-I`, `-X` or a `checkout` argument, so a typo isn't
  taken as a pattern that matches nothing. Upstream matches nothing and
  exits 0.
- **`git lfs checkout` with a path outside the repository fails**, such as
  `../x`, for the same reason. Upstream matches nothing and exits 0.
- **`git lfs checkout` path arguments are anchored where they're given.**
  `git lfs checkout .` in `a` checks out only `a`, and `sub/` at the root
  what's in `sub`. Upstream turns the first into `a/`, which also matches
  `top/a`, and the second into `sub//`, which matches nothing.
  `checkout_dot_in_a_subdirectory_means_only_it` fails against upstream.
- **`git lfs checkout --to` downloads the object of the stage it writes**
  when it isn't local, as the smudge filter would. Upstream fails, so
  during a merge the other branch's object has to be fetched first.
- **A corrupt object fails a push even with `lfs.allowincompletepush`**,
  which only lets objects missing locally through. Upstream leaves corrupt
  objects out too and pushes the commits, so the remote has commits whose
  objects no one can download.
- **`git lfs merge-driver` fails when it can't download an input's
  object**, and leaves the output alone. Upstream ignores the error and
  merges as if that input were empty, so its result has the object's
  content missing or in conflict.

## Deferred improvements

- **Retries.** Every HTTP error except decode errors is retried.
- **Post-quantum key exchange.** rustls deprecates its ring provider since
  0.23.48, because ring has no post-quantum key exchange. The client and the
  test server use it. reqwest 0.13 defaults to aws-lc-rs, and we build it
  without a provider and install ring at startup. Moving to aws-lc-rs adds
  a C library to the build of every release target.
