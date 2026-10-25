# josh CLI

The `josh` command is the primary tool for working with filtered git repositories.
It provides projection-aware equivalents of the common git operations.

## Installation

```shell
cargo install josh-cli --locked --git https://github.com/josh-project/josh.git
```

## Shell completion

`josh` and `josh-filter` provide dynamic completion for commands, options, filter
expressions, repository paths, and Git refs. Register both binaries in the shell's
startup file.

For Zsh:

```zsh
source <(COMPLETE=zsh josh)
source <(COMPLETE=zsh josh-filter)
```

Zsh treats `!` as history expansion. When entering a Starlark filter prefix
manually, escape it as `:\!`; completion preserves the escape while matching
repository `.star` files.

For Bash, use the same commands with `bash` in place of `zsh`. For Fish:

```fish
COMPLETE=fish josh | source
COMPLETE=fish josh-filter | source
```

For Elvish:

```elvish
eval (E:COMPLETE=elvish josh | slurp)
eval (E:COMPLETE=elvish josh-filter | slurp)
```

For PowerShell:

```powershell
$env:COMPLETE = "powershell"; josh | Out-String | Invoke-Expression; Remove-Item Env:\COMPLETE
$env:COMPLETE = "powershell"; josh-filter | Out-String | Invoke-Expression; Remove-Item Env:\COMPLETE
```

Repository-aware completion reads local refs and trees. It does not contact remotes.

---

## josh clone

Clone a repository, optionally applying a filter projection.

```
josh clone <url> <filter> <out> [options]
```

| Argument | Description |
|----------|-------------|
| `<url>`  | Remote repository URL (HTTPS, SSH, or local path) |
| `<filter>` | [Filter spec](./filters.md) to apply (e.g. `:/docs`, `:workspace=workspaces/myproject`) |
| `<out>`  | Local directory to clone into |

**Options:**

| Flag | Description |
|------|-------------|
| `-b`, `--branch <ref>` | Branch or ref to clone (default: `HEAD`) |
| `--forge <name>` | Forge integration to use (e.g. `github`) |
| `--no-forge` | Disable forge integration |

**Examples:**

```shell
# Clone only the docs/ subdirectory
josh clone https://github.com/josh-project/josh.git :/docs ./josh-docs

# Clone a workspace projection
josh clone https://github.com/myorg/monorepo.git :workspace=workspaces/frontend ./frontend

# Clone the full repository (no filter)
josh clone https://github.com/josh-project/josh.git :/ ./josh
```

---

## josh fetch

Fetch from a remote and update the filtered local refs. Equivalent to `git fetch` but
filter-aware.

```
josh fetch [options]
```

**Options:**

| Flag | Description |
|------|-------------|
| `-r`, `--remote <name>` | Remote name or URL to fetch from (default: `origin`) |
| `-R`, `--ref <ref>` | Ref to fetch (default: `HEAD`) |

---

## josh push

Push commits back to the upstream repository. Josh reverses the filter and reconstructs
the correct upstream commits, so your changes land in the right place in the monorepo.

```
josh push [<remote>] [<refspecs>...] [options]
```

| Argument | Description |
|----------|-------------|
| `<remote>` | Remote name to push to (default: `origin`) |
| `<refspecs>` | Refs to push (default: current branch) |

**Options:**

| Flag | Description |
|------|-------------|
| `-f`, `--force` | Force-push (non-fast-forward) |
| `--atomic` | Atomic push (all-or-nothing) |
| `--dry-run` | Show what would be pushed without actually pushing |

---

## josh changes publish

Push each commit as an independent, minimal diff (stacked changes workflow). Each commit
with a [Change ID](../guide/stacked-changes.md) is pushed to its own ref and, when
[forge integration](./forge.md) is configured, gets its own pull request.

The push uses `git push --porcelain` and prints a curated summary instead of git's
per-ref noise: a single `published N changes (M new)` line for the stacked-changes
refs, with the internal `@base/…`/`@heads/…` refs hidden. Git's stderr (progress,
rejection details) is still forwarded verbatim. When a pull request is created or
updated and stderr is a terminal, the `PR #N` reference is printed as a clickable
hyperlink (OSC 8; supported by iTerm2, kitty, WezTerm and others).

```
josh changes publish [<remote>] [<refspecs>...] [options]
```

| Argument | Description |
|----------|-------------|
| `<remote>` | Remote name to push to (default: `origin`) |
| `<refspecs>` | Refs to push (default: current branch) |

**Options:**

| Flag | Description |
|------|-------------|
| `-f`, `--force` | Force-push (non-fast-forward) |
| `--atomic` | Atomic push (all-or-nothing) |
| `--dry-run` | Show what would be pushed without actually pushing |

---

## josh changes pull

Fetch and integrate changes from a remote (stacked changes workflow). Like `git pull
--rebase --autostash`, but filter-aware and change-aware.

The fetch uses `git fetch --porcelain` (requires git >= 2.41) and prints a curated
summary instead of git's per-ref noise: one line per updated branch, plus a change
count for stacked-changes refs (`@changes/…`). A republished change only counts as
updated when its content actually changed — compared via a patch-id of its diff,
modelled on `git patch-id --verbatim` — so restacking without edits does not inflate
the count.

Integration is rebase-style and linear-only:

- If the local branch can be fast-forwarded, it is fast-forwarded.
- Local commits whose `Change-Id` trailer already appears in the updated upstream
  history (e.g. landed by a merge queue) are skipped; the remaining changes are
  restacked (cherry-picked) on top of the upstream tip.
- Uncommitted changes are stashed before integrating and re-applied afterwards
  (autostash).
- Anything more complex — merge commits in the local stack, diverged commits
  without a `Change-Id`, or restack conflicts — fails with an error and leaves the
  branch untouched.

```
josh changes pull [options]
```

**Options:**

| Flag | Description |
|------|-------------|
| `-r`, `--remote <name>` | Remote name or URL to pull from (default: `origin`) |
| `-R`, `--ref <ref>` | Ref to pull (default: `HEAD`) |

---

## josh remote

Manage josh-aware remotes.

> **Note**: `josh remote add` can be used in any existing git repository, not only ones
> originally cloned with `josh clone`. This is the standard way to add josh filtering to
> a repository you already have checked out.

### josh remote add

Add a remote with an associated filter projection.

```
josh remote add <name> <url> <filter> [options]
```

| Argument | Description |
|----------|-------------|
| `<name>` | Remote name |
| `<url>`  | Remote repository URL |
| `<filter>` | [Filter spec](./filters.md) to associate with this remote |

**Options:**

| Flag | Description |
|------|-------------|
| `--forge <name>` | Forge integration (e.g. `github`) |
| `--no-forge` | Disable forge integration |

**Example:**

```shell
# Add a second remote scoped to the backend/ subdirectory
josh remote add backend https://github.com/myorg/monorepo.git :/services/backend
```

The filter may carry semantic meta args, e.g.
`:~(history="keep-trivial-merges")[:/services/backend]`; they are applied whenever the
remote's filter is used (fetch, push, cache). The meta keys `url`, `fetch` and `forge` are
reserved: the remote config stores its transport settings under these keys, so
`josh remote add` rejects a filter that sets one of them.

---

## josh filter

Re-apply the filter for an existing remote to update the local filtered refs. Useful
after manually modifying the filter configuration without fetching.

```
josh filter <remote>
```

| Argument | Description |
|----------|-------------|
| `<remote>` | Remote name whose filter should be re-applied |

---

## josh auth

Manage authentication credentials for forge integrations. Forge integration is optional
and used for automatic pull request management — see
[Forge integration](./forge.md) for details.

```
josh auth login <forge>
josh auth logout <forge>
```

The only currently supported forge is `github`. See
[Forge integration](./forge.md) for full documentation.

---

## josh cache

Manage the distributed filter cache. The distributed cache stores filter results inside
a ref in the git repository, allowing a warm cache to be shared between machines via
ordinary git push/fetch.

The cache subcommand requires a josh remote to be configured (see `josh remote add`).

### josh cache build

Apply the configured filter to all already-fetched refs and populate the local distributed
cache with the results.

```
josh cache build [remote]
```

| Argument | Description |
|----------|-------------|
| `[remote]` | Remote name to build cache for (default: `origin`) |

Run this before `josh cache push` to ensure the cache is up to date.

### josh cache push

Push the local distributed cache and the filtered refs to the backing remote, so that
other machines can fetch them.

```
josh cache push [remote]
```

| Argument | Description |
|----------|-------------|
| `[remote]` | Remote name to push cache to (default: `origin`) |

### josh cache fetch

Fetch the distributed cache and filtered refs from the remote, warming the local cache
without re-computing filters from scratch.

```
josh cache fetch [remote]
```

| Argument | Description |
|----------|-------------|
| `[remote]` | Remote name to fetch cache from (default: `origin`) |

**Typical workflow:**

```shell
# On the machine that computes the cache (e.g. CI):
josh cache build
josh cache push

# On another machine (e.g. a developer workstation):
josh cache fetch
# subsequent josh fetch / clone operations use the pre-built cache
```

> **Note:** The distributed cache is currently only available through the `josh` CLI.
> It is not yet supported by `josh-proxy`.

---

## josh compose

> **Experimental:** requires `JOSH_EXPERIMENTAL_FEATURES=1`.

Compose prepares filtered workspaces in isolated containers. See
[josh compose](../contributing/josh-compose.md) for workspace definitions and cache behavior.

### josh compose run

Run the selected graph, reusing successful configured results. A command after `--` always executes
in the selected workspace without replacing its configured result or output artifact.

```text
josh compose run [OPTIONS] [FILTER] [-- COMMAND...]
```

### josh compose shell

Prepare the selected workspace and open an interactive `/bin/sh`. A command after `--` replaces the
shell. Interactive execution uses scratch output and does not update the configured result.

```text
josh compose shell [OPTIONS] [FILTER] [-- COMMAND...]
```

`-r REVISION`/`--revision REVISION` selects the Git input and defaults to `.` (the working tree);
`+` selects the index. `FILTER` defaults to `:+compose`.

Common options:

| Flag | Description |
|------|-------------|
| `--backend BACKEND` | Select `podman` or `docker` |
| `-r, --revision REVISION` | Select the Git input; defaults to `.` |
| `--arg NAME=VALUE` | Bind a named revision argument; repeatable |

```shell
# Run the default workspace defined by compose.josh
josh compose run

# Execute a side-effecting command without replacing the configured result
josh compose run :+ws/action -- ./perform-action

# Inspect the prepared environment interactively
josh compose shell :+ws/build-rust
```

### josh compose clean

Remove cached output artifacts, images, and result metadata. `--all` also removes persistent cache
volumes.

```text
josh compose clean [--all] [--backend BACKEND]
```

### josh compose graph

Print the complete workspace plan as D2 source without executing containers.

```text
josh compose graph [OPTIONS] [FILTER]
```

`--revision` and `FILTER` have the same meaning and defaults as the execution commands.

```shell
josh compose graph -r HEAD :+ws/test > graph.d2
```

---


## josh-filter (standalone binary)

`josh-filter` is a lower-level command that rewrites git history using Josh filter specs.
It is intended for scripting and one-off history rewriting tasks rather than day-to-day
development workflows.

**Input:** by default, the second positional argument selects one revision to filter and
`--update` names its destination. The input defaults to `HEAD` but can be any of:

- `.` - the working tree (including uncommitted changes)
- `+` - the index (staged changes only)
- A full or abbreviated commit SHA
- A ref name (e.g. `main`, `refs/heads/feature`)

With `--revspec <source>:<destination>`, `josh-filter` instead filters every ref matched by
the Git-style refspec and writes each result to its mapped destination. Wildcard refspecs
and repeated `--revspec` options are supported.

**Output:** single-revision mode prints the filtered commit SHA. Refspec mode prints one
`<SHA> <destination-ref>` line per updated ref. Progress is rendered on stderr when it is
connected to a terminal, leaving stdout suitable for scripts.

**Basic usage:**

```shell
# Filter HEAD through :/docs and write result to FILTERED_HEAD
josh-filter :/docs

# Filter the working tree and print the resulting SHA
josh-filter :/docs .

# Filter a specific commit SHA
josh-filter :/docs abc1234 --update refs/my/filtered

# Filter every local branch into refs/filtered/heads/
josh-filter :/docs --revspec 'refs/heads/*:refs/filtered/heads/*'

# Format source without resolving revision expressions or opening a repository
josh-filter -p ':$.={#baseline|#^}:/src:/nested'

# Format a workspace file in place
josh-filter --fmt --file workspace.josh
```

`-p` retains an outer `:[...]` when needed to compose the printed filter with another
filter. `--fmt` formats top-level entries directly: with `--file`, it rewrites that
file in place without printing; with an argument, it prints the formatted source.
`-p` prints without modifying the input file. These output modes are mutually exclusive.

**Options:**

| Flag | Description |
|------|-------------|
| `--update <ref>` | Ref to update with the filtered result (default: `FILTERED_HEAD`) |
| `--revspec <source>:<destination>` | Filter all matching refs into mapped destination refs; may be repeated |
| `--file <path>` | Read filter spec from a file; with `--fmt`, format it in place |
| `--squash-pattern <pattern>` | Squash commits matching the pattern |
| `--squash-file <path>` | Read squash patterns from a file |
| `--single` | Produce a single squashed commit |
| `-d` | Discovery mode: populate cache with probable filters |
| `-t` | Output Chrome tracing data |
| `-p` | Simplify and print with an outer compose when needed, preserving comments and unresolved revision expressions; then exit |
| `--fmt` | Simplify and format without an outer compose, preserving comments and unresolved revision expressions; rewrite `--file` in place or print argument input, then exit |
| `-i` | Print the filter ID (and exit) |
| `-s` | Print cache statistics |
| `-n` | Skip loading the cache |
| `--distributed-cache` | Enable the distributed cache backend |
| `--progress <auto\|always\|never>` | Control progress rendering on stderr (default: `auto`) |
| `--reverse` | Reverse-apply the filter (unapply): reconstruct upstream commits from filtered ones |
| `--check-roundtrip` | When used with `--reverse`, verify that applying the filter to the reverse result reproduces the original commit. Exits with code 1 if the check fails. |
