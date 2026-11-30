The merge-twice reverse-push path must apply a modify/delete resolution recorded by a filtered pull
merge, including when the upstream modification lands through a rollup-shaped merge.

  $ export TESTTMP=${PWD}
  $ git init -q -b master repo
  $ cd repo
  $ git config user.name Josh
  $ git config user.email josh@example.com

Create a full upstream repository and a standalone subtree history, then land the standalone tip at a
migration boundary.

  $ echo outside > outside
  $ git add outside
  $ git commit -q -m upstream-base
  $ git checkout -q --orphan standalone_base
  $ git rm -q -rf .
  $ echo base > file
  $ git add file
  $ git commit -q -m standalone-base
  $ SUBTREE_TIP=$(git rev-parse HEAD)
  $ git checkout -q master
  $ git merge standalone_base --allow-unrelated-histories --no-commit >/dev/null
  Automatic merge went well; stopped before committing as requested
  $ mkdir sub
  $ git mv file sub/file
  $ git commit -q -m subtree-landing
  $ LANDING=$(git rev-parse HEAD)
  $ FILTER=":~(history=\"keep-trivial-merges,no-splice\")[:rev(<=$SUBTREE_TIP:prefix=sub,<=$LANDING:SQUASH)]:/sub"
  $ josh-filter "$FILTER" master --update refs/heads/standalone >/dev/null

Anchor the standalone history to an upstream commit after the migration, as a preceding filtered
pull would.

  $ git checkout -q master
  $ echo prior > sub/prior
  $ git add sub/prior
  $ git commit -q -m "prior filtered upstream change"
  $ josh-filter "$FILTER" master --update refs/heads/prior_incoming >/dev/null
  $ git checkout -q standalone
  $ git merge -q --no-ff refs/heads/prior_incoming -m "prior filtered pull"

Delete the file in the standalone repository and prepare another pull.
  $ git rm -q file
  $ git commit -q -m "delete filtered file"
  $ echo previous > version
  $ git add version
  $ git commit -q -m "prepare filtered pull"

Upstream modifies the same file on a side branch which lands through a rollup-shaped merge. Advance
upstream outside the filter after filtering so the filtered parent is not the reverse-push target.

  $ git checkout -q -b upstream_change master
  $ echo modified > sub/file
  $ echo side > outside_side
  $ git add sub/file outside_side
  $ git commit -q -m "modify filtered file"
  $ git checkout -q master
  $ echo upstream > outside_upstream
  $ git add outside_upstream
  $ git commit -q -m "upstream first-parent change"
  $ git merge -q --no-ff upstream_change -m rollup
  $ josh-filter "$FILTER" master --update refs/heads/incoming >/dev/null
  $ echo target > sub/target
  $ git add sub/target
  $ git commit -q -m "later filtered upstream change"
  $ echo later > outside
  $ git add outside
  $ git commit -q -m "outside-only upstream change"
  $ josh-filter "$FILTER" master --update refs/heads/current_incoming >/dev/null

Resolve the first pull conflict as a deletion. Pull the current upstream state and resolve the same
conflict as a deletion again, then add a standalone change to push.

  $ git checkout -q standalone
  $ git merge refs/heads/incoming --no-ff -m "filtered pull" >/dev/null 2>&1
  [1]
  $ git rm -q file
  $ git commit -q --no-edit
  $ git merge refs/heads/current_incoming --no-ff -m "current filtered pull" >/dev/null 2>&1
  $ echo pushed > new
  $ git add new
  $ git commit -q -m "standalone change"
  $ git update-ref refs/heads/standalone HEAD

  $ josh-filter "$FILTER" master --update refs/heads/standalone --reverse --check-roundtrip >/dev/null
  $ git ls-tree -r --name-only master
  outside
  outside_side
  outside_upstream
  sub/new
  sub/prior
  sub/target
  sub/version
