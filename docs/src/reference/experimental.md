# Experimental features

Experimental features are opt-in and must be enabled at runtime by setting the
environment variable `JOSH_EXPERIMENTAL_FEATURES=1`. Their behaviour or syntax
may change in future releases.

## Import a linked repository

To bring an existing project into a bare metarepo with its history intact,
register the project as a link and import it once:

```sh
git init --bare meta
josh-cq --data-dir meta init
cd meta
export JOSH_EXPERIMENTAL_FEATURES=1
josh link add "$WEB_URL" :/apps/web --id web
josh link import web
```

`josh-cq init` creates `master` and refuses to replace an existing branch.
`josh link import` merges the linked branch into `master` under
`content/apps/web/`, leaving the source repository unchanged. The link must
select a single subdirectory, and the destination must be unused. Filtering
`master` with `:/content:/apps/web` recovers the original project history.

## Submodule links

`josh remote add NAME URL --submodules` reads every submodule configured in
the current commit's `.gitmodules`, creates the links, and adds a combined Josh
remote in one operation. Run it while the submodule paths are still gitlinks.
The command:

- derives an embedded `:#path` filter for every configured submodule;
- resolves relative submodule URLs against the superproject `URL`;
- fetches each pinned submodule commit into the superproject object database
  and retains it under `refs/josh/submodules/`;
- creates a link whose filter is `:/path:export`.

When `josh changes publish` runs from a combined history, the export link
removes the synthetic superproject merge and publishes a change ref that
descends from the original submodule history. Updating the superproject's
gitlink remains a separate change.

## Filters

### Object reference **`:&path`**
Reads the git object at `path` (a file or directory) and replaces it with a gitlink carrying
the object's ID. Although gitlinks normally identify submodule commits, this filter may store a
blob or tree ID in one so the reference does not require a separate pointer blob.

If `path` does not exist in the input tree, the filter is a no-op.

Example: `:&sub1` on a commit where `sub1` is a directory produces a gitlink `sub1` whose object
ID is the ID of that directory tree.

### Object dereference **`:#path`**
Reads the object ID stored directly in the gitlink at `path` and replaces the gitlink with the
object it identifies. Blob and tree IDs restore the corresponding file or directory written by
`:&path`. A commit ID is treated as a submodule reference: the commit's tree is restored at
`path`, and pointer updates merge the referenced commit history into the filtered history.
Changes made after a `:#path` submodule was inlined can be extracted with
`:/path:export`. The exported history is a fast-forward of the referenced
submodule commit and can be pushed upstream. Updating the superproject gitlink is a separate change.

If `path` does not exist the filter is a no-op. If the entry is not a gitlink or the referenced
object is not present in the repository, an error is returned.

Example: given a gitlink `sub1` carrying the ID of a directory tree or commit, `:#sub1` replaces
that gitlink with the actual directory tree at `sub1`.

### Object dereference into subdirectory **`:#/path`**
Dereferences the gitlink stored at `path` and then extracts the resulting object directly at the
repository root, discarding the `path` prefix. This is the typical way to restore content that
was previously stored with `:&path`.

Expands to `:#path:/path`. The canonical printed form is the expanded syntax.

Example: `:#/sub1` on a tree where `sub1` is a gitlink to a directory returns that directory's
contents at the root, as if `sub1` never existed.

### Tree ID capture **`:#path[filter]`**
Applies `filter` to the current tree and writes a gitlink carrying the resulting tree's object ID
at `path`. The filter itself does not appear in the output — only the reference it produces.

This lets you record a stable, content-addressed reference to a subtree alongside other entries.

Example: `:#version[:/sub1]` writes the ID of the `sub1` directory tree into the gitlink `version`.

### Starlark filter **`:!path/to/script[context filter]`**
Evaluates a [Starlark](https://github.com/bazelbuild/starlark) script stored in the repository
and uses the filter it produces. The script file is loaded from `path` with a `.star` extension
appended automatically.

The optional `[context filter]` scopes the tree that is visible to the script: the context
filter is applied to the input tree first, and the result is what the script sees as `tree`. The
context filter does not affect the filter that the script returns — it only controls what the
script can read.

The script file itself is always included in the output tree alongside whatever the script's
filter selects.

**Script contract**

The script must assign a `Filter` value to the variable named `filter`. At the start of
execution `filter` is pre-set to a no-op filter, so a minimal script that selects nothing can
simply leave it unchanged, or assign a new value:

```python
filter = filter.subdir("src")
```

**Global variables available in the script**

| Variable | Type     | Description |
|----------|----------|-------------|
| `filter` | `Filter` | Starts as a no-op filter. Assign your result here. |
| `tree`   | `Tree`   | The commit tree (or the context-filtered tree if a context filter was given). |

**Global functions**

| Function | Description |
|----------|-------------|
| `compose([f1, f2, ...])` | Overlay multiple filters, same semantics as `:[f1,f2,...]`. |

**`Filter` methods**

All methods return a new `Filter` and can be chained.

| Method | Description |
|--------|-------------|
| `filter.subdir(path)` | Select a subdirectory and make it the root. |
| `filter.prefix(path)` | Place the tree under a subdirectory prefix. |
| `filter.file(path)` | Select a single file, keeping its path. |
| `filter.rename(dst, src)` | Select `src` and place it at `dst`. |
| `filter.pattern(pattern)` | Select files/directories matching a glob pattern (`*` allowed). |
| `filter.chain(other)` | Apply `other` after this filter. |
| `filter.nop()` | No-op; passes the tree through unchanged. |
| `filter.empty()` | Produce an empty tree. |
| `filter.linear()` | Linearise history (drop merge parents). |
| `filter.workspace(path)` | Apply the workspace filter rooted at `path`. |
| `filter.stored(path)` | Apply the stored filter at `path.josh`. |
| `filter.starlark(path, context_filter)` | Apply another Starlark filter with an optional context filter. |
| `filter.author(name, email)` | Override the commit author. |
| `filter.committer(name, email)` | Override the committer. |
| `filter.message(template)` | Rewrite commit messages using a template. |
| `filter.unsign()` | Strip GPG signatures from commits. |
| `filter.prune_trivial_merge()` | Remove merge commits whose tree equals their first parent. |
| `filter.hook(hook)` | Apply a hook filter. |
| `filter.with_meta(key, value)` | Attach metadata to the filter. |
| `filter.is_nop()` | Returns `True` if the filter is a no-op. |
| `filter.peel()` | Strip metadata from the filter. |

**`Tree` methods**

The `tree` object provides read-only access to the commit tree visible to the script.

| Method | Description |
|--------|-------------|
| `tree.file(path)` | Returns the text content of the file at `path`, or an empty string if absent or binary. |
| `tree.files(path)` | Returns a list of file paths that are direct children of `path`. |
| `tree.dirs(path)` | Returns a list of directory paths that are direct children of `path`. |
| `tree.tree(path)` | Returns a `Tree` object rooted at `path`. |

**Example**

A script that dynamically includes every top-level subdirectory as a prefixed subtree:

```python
# st/config.star
parts = [filter.subdir(d).prefix(d) for d in tree.dirs("")]
filter = compose(parts)
```

Applied with `:!st/config`.
