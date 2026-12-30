  $ export TESTTMP=${PWD}

Create two unrelated native repositories and give the first one a branch that
will later be deleted.

  $ git init -q one
  $ mkdir -p one/app
  $ echo one > one/app/file.txt
  $ git -C one add .
  $ git -C one commit -q -m one
  $ git -C one branch gone

  $ git init -q two
  $ mkdir -p two/lib

  $ echo two > two/lib/file.txt
  $ git -C two add .
  $ git -C two commit -q -m two
  $ git -C two checkout -q -b feature/topic
  $ echo topic > two/lib/topic.txt
  $ git -C two add .
  $ git -C two commit -q -m topic
  $ git -C two checkout -q master

A store without remotes creates a valid empty checkout on Git's default local
branch, with no upstream. Local commits and uncommitted content can precede
remote configuration.

  $ josh --store store init >/dev/null
  $ cd store
  $ initial_store_head=$(git --git-dir=.josh rev-parse HEAD)
  $ git config --global init.defaultBranch local-default
  $ josh worktree add empty 2>/dev/null >/dev/null
  $ git config --global init.defaultBranch master
  $ git -C empty symbolic-ref --short HEAD
  local-default
  $ git -C empty rev-parse --verify 'HEAD^{commit}' >/dev/null
  $ git -C empty ls-tree --name-only HEAD
  $ git -C empty config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]
  $ echo local > empty/local.txt
  $ git -C empty add local.txt
  $ git -C empty commit -q -m local
  $ local_head=$(git -C empty rev-parse HEAD)
  $ echo uncommitted >> empty/local.txt

A filter can also produce an empty checkout before its mount exists, and -b
selects a local branch without implying tracking.

  $ josh worktree add pending :/two/lib -b pending 2>/dev/null >/dev/null
  $ git -C pending symbolic-ref --short HEAD
  pending
  $ git -C pending rev-parse --verify 'HEAD^{commit}' >/dev/null
  $ git -C pending ls-tree --name-only HEAD
  $ git -C pending config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]
  $ pending_head=$(git -C pending rev-parse HEAD)

Adding remotes configures and fetches existing worktrees without replacing
their branch, HEAD, or local content.

  $ josh remote add one ../one 2>/dev/null
  $ josh remote add broken file://${TESTTMP}/missing >/dev/null 2>&1
  [1]
  $ test ! -e .josh/josh/remotes/broken.josh
  $ (cd .josh && git-tree-pretty refs/josh/super:store/remotes) | grep -c broken || true
  0
  $ josh remote add two ../two 2>/dev/null
  $ test "$(git -C empty rev-parse HEAD)" = "${local_head}"
  $ git -C empty symbolic-ref --short HEAD
  local-default
  $ git -C empty show HEAD:local.txt
  local
  $ cat empty/local.txt
  local
  uncommitted
  $ git -C empty status --short
   M local.txt
  $ git -C empty remote
  one
  two
  $ git -C empty show one/master:one/app/file.txt
  one
  $ git -C empty show two/master:two/lib/file.txt
  two
  $ git -C empty config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]
  $ test "$(git -C pending rev-parse HEAD)" = "${pending_head}"
  $ git -C pending symbolic-ref --short HEAD
  pending
  $ git -C pending ls-tree --name-only HEAD
  $ git -C pending show two/master:file.txt
  two
  $ git -C pending config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]

Default HEAD composes all remote HEAD mounts, but not private store metadata.
It does not select an arbitrary remote or configure an upstream.

  $ josh worktree add composed 2>/dev/null >/dev/null
  $ (cd composed && git-tree-pretty HEAD)
  .
  ├── one/
  │   └── app/
  │       └── file.txt
  │           ┆  one
  └── two/
      └── lib/
          └── file.txt
              ┆  two
  $ git -C composed status --short --branch
  ## master
  $ git -C composed config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]
  $ test ! -e composed/store
  $ test ! -e composed/remotes
  $ test ! -e composed/changes
  $ josh worktree add super-view --ref refs/josh/super 2>/dev/null >/dev/null
  $ test "$(git -C super-view rev-parse 'HEAD^{tree}')" = "$(git -C composed rev-parse 'HEAD^{tree}')"
  $ git -C super-view config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]

A scoped default checkout selects the requested mount, not the first remote.
Its content retains native ancestry without acquiring remote tracking.

  $ josh worktree add two-default :/two 2>/dev/null >/dev/null
  $ git -C two-default merge-base --is-ancestor two/master HEAD
  $ (cd two-default && git-tree-pretty HEAD)
  .
  └── lib/
      └── file.txt
          ┆  two
  $ git -C two-default status --short --branch
  ## master
  $ git -C two-default config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]

A saved superhistory revision uses its own remote configuration, not today's
mounts or the private metadata tree. The initial revision remains empty.

  $ josh worktree add historical --ref "${initial_store_head}" 2>/dev/null >/dev/null
  $ git -C historical rev-parse --verify 'HEAD^{commit}' >/dev/null
  $ git -C historical ls-tree --name-only HEAD
  $ git -C historical config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]

Store-local content refs are filtered directly, without remote fallback or
tracking. An invalid ref fails before creating a checkout directory.

  $ native_head=$(git --git-dir=.josh rev-parse refs/josh/remotes/two/heads/master)
  $ git --git-dir=.josh update-ref refs/heads/local "${native_head}"
  $ josh worktree add local-view :/lib --ref refs/heads/local 2>/dev/null >/dev/null
  $ (cd local-view && git-tree-pretty HEAD)
  .
  └── file.txt
      ┆  two
  $ git -C local-view config --get-regexp '^branch\..*\.(remote|merge)$'
  [1]
  $ josh worktree add invalid --ref refs/heads/missing >/dev/null 2>&1
  [1]
  $ test ! -e invalid

Worktrees used for parked-ref sharing explicitly select their remote ancestry.

  $ josh worktree add one-a :/one/app --ref refs/remotes/one/HEAD 2>/dev/null >/dev/null
  $ josh worktree add one-b :/one/app --ref refs/remotes/one/master 2>/dev/null >/dev/null
  $ git -C one-a status --short --branch
  ## master...one/master

An explicit remote-tracking ref selects that remote, including its upstream
configuration, even when another remote sorts first.

  $ josh worktree add two-view :/two --ref refs/remotes/two/master -b selected 2>/dev/null >/dev/null
  $ git -C two-view status --short --branch
  ## selected...two/master
  $ (cd two-view && git-tree-pretty HEAD)
  .
  └── lib/
      └── file.txt
          ┆  two
  $ josh worktree add topic-view :/two --ref refs/remotes/two/feature/topic 2>/dev/null >/dev/null
  $ git -C topic-view status --short --branch
  ## feature/topic...two/feature/topic
  $ git -C topic-view show HEAD:lib/topic.txt
  topic

The synthetic superhistory records projections and active worktree mappings
without exposing its private ref tree in a worktree.

  $ (cd .josh && git-tree-pretty refs/josh/super:store) | grep -c projections/
  1
  $ (cd .josh && git-tree-pretty refs/josh/super:store/worktrees) | grep -c one-a/
  1
  $ test ! -e one-a/changes

Two worktrees using one projection share parked refs but keep their local branches
independent.

  $ git -C one-a checkout -q -b fix
  $ echo parked > one-a/file.txt
  $ git -C one-a add file.txt
  $ git -C one-a commit -q -m parked
  $ git -C one-a push -q one fix
  $ git -C one-b fetch -q one 2>/dev/null
  $ git -C one-b show one/fix:file.txt
  parked
  $ git -C one-b branch --list fix
  $ git -C one-b checkout -q -b fix one/master
  $ test "$(git -C one-a rev-parse fix)" != "$(git -C one-b rev-parse fix)"

Deleting an upstream branch prunes the native backing ref, every materialized
projection, and registered worktrees.

  $ git -C ../one show-ref --verify --quiet refs/heads/gone
  $ git -C ../one branch -D gone >/dev/null
  $ josh fetch --remote one 2>/dev/null
  $ git -C one-a show-ref --verify --quiet refs/remotes/one/gone
  [1]
  $ git --git-dir=.josh show-ref --verify --quiet refs/josh/remotes/one/heads/gone
  [1]

The protocol adapter accepts only a configured store/projection/remote identity.

  $ josh serve-worktree --namespace missing/one upload-pack "${TESTTMP}/store/.josh" </dev/null 2>&1 | sed -n '1p'
  Error: Unknown worktree namespace 'missing/one'
  $ josh serve-worktree --namespace root/missing upload-pack "${TESTTMP}/store/.josh" </dev/null 2>&1 | sed -n '1p'
  Error: Unknown worktree namespace 'root/missing'
  $ josh serve-worktree --namespace root/one upload-pack "${TESTTMP}/one" </dev/null 2>&1 | sed -n '1s|.*one.*|Error: repository is not a josh store|p'
  Error: repository is not a josh store

A full worktree can combine disjoint mounts. Relaying to one upstream removes
the other mount, so peer content cannot leak.

  $ josh worktree add full --ref refs/remotes/one/master 2>/dev/null >/dev/null
  $ git -C full merge -q --allow-unrelated-histories -m combined two/master
  $ echo combined > full/one/app/file.txt
  $ git -C full add one/app/file.txt
  $ git -C full commit -q -m combined-change -m 'Change-Id: Irfc'
  $ cd full
  $ josh push one HEAD:refs/heads/combined --base master >/dev/null 2>&1
  $ cd ..
  $ git -C ../one show combined:app/file.txt
  combined
  $ git -C ../one cat-file -e combined:two
  fatal: path 'two' does not exist in 'combined'
  [128]

Publishing records the upstream revision in the authoritative superhistory.
Shared change refs are retained there as gitlinks; the independent retention ref
protects revisions without making upstream history a superhistory parent.

  $ cd full
  $ git config user.email "josh@example.com"
  $ git config user.name "Josh Test"
  $ josh changes comment Irfc -m "shared comment" >/dev/null
  $ (cd ../.josh && git-tree-pretty refs/josh/super:change-refs/local/master) | grep -c message
  1
  $ josh changes publish one HEAD:refs/heads/review --base master >/dev/null 2>&1
  $ cd ..
  $ test "$(git --git-dir=.josh show refs/josh/super:changes/Irfc/projections/one/refs/heads/review/commit | wc -c | tr -d ' ')" -ge 40
  $ (cd .josh && git-tree-pretty refs/josh/super:change-refs/local/master) | grep -c message
  1
  $ git --git-dir=.josh show -s --format=%P refs/josh/super | wc -w | tr -d ' '
  1
  $ git --git-dir=.josh show -s --format=%P refs/josh/retention/one/changes/review | wc -w | tr -d ' '
  1
  $ anchor=$(git --git-dir=.josh show -s --format=%P refs/josh/retention/one/changes/review)
  $ git --git-dir=.josh show -s --format=%P "${anchor}" | wc -w | tr -d ' '
  1

Amending the same logical change advances both histories while the retention
first-parent chain keeps the prior upstream revision reachable.

  $ old_revision=$(git --git-dir=.josh show refs/josh/super:changes/Irfc/projections/one/refs/heads/review/commit)
  $ old_retention=$(git --git-dir=.josh rev-parse refs/josh/retention/one/changes/review)
  $ echo amended > full/one/app/file.txt
  $ git -C full add one/app/file.txt
  $ git -C full commit -q --amend -m combined-change -m 'Change-Id: Irfc'
  $ cd full
  $ josh changes publish one HEAD:refs/heads/review --base master >/dev/null 2>&1
  $ cd ..
  $ new_revision=$(git --git-dir=.josh show refs/josh/super:changes/Irfc/projections/one/refs/heads/review/commit)
  $ test "${old_revision}" != "${new_revision}"
  $ git --git-dir=.josh merge-base --is-ancestor "${old_retention}" refs/josh/retention/one/changes/review
  $ git --git-dir=.josh cat-file -e "${old_revision}^{commit}"

Removal refuses dirty worktrees, updates the registry in the superhistory, and
drops a projection only after its last worktree is gone.

  $ echo dirty > one-a/dirty.txt
  $ josh worktree remove one-a 2>&1 | sed -n '1p'
  Error: Worktree * has uncommitted changes; use --force (glob)
  $ josh worktree remove one-a --force
  $ (cd .josh && git-tree-pretty refs/josh/super:store/worktrees) | grep -c one-a/ || true
  0
  $ (cd .josh && git-tree-pretty refs/josh/super:store) | grep -c ':/one/app'
  1
  $ josh worktree remove one-b --force
  $ (cd .josh && git-tree-pretty refs/josh/super:store) | grep -c ':/one/app' || true
  0
  $ git --git-dir=.josh cat-file -e refs/josh/super:changes/Irfc/projections/one/refs/heads/review/commit
