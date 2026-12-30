  $ export TESTTMP=${PWD}
  $ export JOSH_STORE=${TESTTMP}/central

  $ git init -q upstream
  $ mkdir upstream/sub
  $ echo contents > upstream/file
  $ echo projected > upstream/sub/file
  $ git -C upstream add .
  $ git -C upstream commit -q -m initial
  $ legacy_config() { git -C "$1" config josh-remote.origin.url "$2"; git -C "$1" config josh-remote.origin.filter ":/"; git -C "$1" config josh-remote.origin.fetch "+refs/heads/*:refs/josh/remotes/origin/*"; }
  $ git clone -q upstream legacy
  $ legacy_config legacy "file://${TESTTMP}/upstream"

Migration attaches the existing checkout to JOSH_STORE, preserving local-only
history, reflogs, the dirty index and working files, and unrelated configuration.

  $ echo local > legacy/local
  $ git -C legacy add local
  $ git -C legacy commit -q -m local-only
  $ git -C legacy branch local-only
  $ git -C legacy tag -a local-tag -m local-tag
  $ echo abandoned > legacy/abandoned
  $ git -C legacy add abandoned
  $ git -C legacy commit -q -m reflog-only
  $ abandoned=$(git -C legacy rev-parse HEAD)
  $ git -C legacy reset -q --hard HEAD~1
  $ echo stashed > legacy/stashed
  $ git -C legacy add stashed
  $ git -C legacy stash push -q -m local-stash
  $ echo staged > legacy/file
  $ git -C legacy add file
  $ echo unstaged >> legacy/file
  $ echo untracked > legacy/untracked
  $ git -C legacy config custom.preserved yes
  $ printf '#!/bin/sh\nexit 0\n' > legacy/.git/hooks/pre-commit
  $ chmod +x legacy/.git/hooks/pre-commit
  $ cp legacy/.git/hooks/pre-commit hook.before
  $ cp legacy/.git/config config.before
  $ cp legacy/.git/logs/HEAD head-log.before
  $ cp legacy/.git/logs/refs/heads/master branch-log.before
  $ git -C legacy for-each-ref --format='%(refname) %(objectname)' refs/heads refs/tags refs/stash > refs.before
  $ git -C legacy status --porcelain > status.before
  $ cp legacy/.git/index index.before
  $ cd legacy
  $ josh migrate 2>/dev/null | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Migrated worktree at ${TESTTMP}/legacy
  $ test -d .git
  $ test ! -e .josh
  $ test ! -e worktree
  $ git config josh.store | sed "s|${TESTTMP}|\${TESTTMP}|g"
  ${TESTTMP}/central
  $ git config branch.master.remote
  upstream
  $ test "$(git rev-parse '@{upstream}')" = "$(git -C ../upstream rev-parse HEAD)"
  $ git show HEAD:local
  local
  $ git show refs/stash:stashed
  stashed
  $ git show ${abandoned}:abandoned
  abandoned
  $ git for-each-ref --format='%(refname) %(objectname)' refs/heads refs/tags refs/stash > ../refs.after
  $ cmp ../refs.before ../refs.after
  $ cmp ../index.before .git/index
  $ cmp ../head-log.before .git/logs/HEAD
  $ cmp ../branch-log.before .git/logs/refs/heads/master
  $ git status --porcelain > ../status.after
  $ cmp ../status.before ../status.after
  $ cat file untracked
  staged
  unstaged
  untracked
  $ git config custom.preserved
  yes
  $ cmp ../hook.before .git/hooks/pre-commit
  $ test -x .git/hooks/pre-commit
  $ cmp ../config.before .git/josh/migration-backup/config
  $ git --git-dir=${JOSH_STORE}/.josh show refs/josh/super:store/remotes/upstream/url | sed "s|${TESTTMP}|\${TESTTMP}|g"
  file://${TESTTMP}/upstream (no-eol)
  $ josh worktree list | sed "s|${TESTTMP}|\${TESTTMP}|g"
  ${TESTTMP}/legacy	*	:/upstream (glob)

Plain Git push writes only to the store, not to the upstream repository.

  $ git push -q upstream HEAD:refs/heads/store-only
  $ test "$(git ls-remote upstream refs/heads/store-only | cut -f1)" = "$(git rev-parse HEAD)"
  $ git -C ../upstream show-ref --verify --quiet refs/heads/store-only
  [1]

Already migrated checkouts are rejected without replacing the original backup.

  $ cp .git/config ../migrated-config.before
  $ josh migrate >/dev/null 2>&1 && echo accepted || echo rejected
  rejected
  $ cmp ../migrated-config.before .git/config
  $ cmp ../config.before .git/josh/migration-backup/config
  $ cd ${TESTTMP}

An existing compatible mount is reused. Other worktrees retain their checkout,
configuration, local history and index.

  $ josh clone "file://${TESTTMP}/upstream" neighbor >/dev/null 2>&1
  $ echo neighbor > neighbor/neighbor
  $ git -C neighbor add neighbor
  $ git -C neighbor commit -q -m neighbor-only
  $ echo dirty >> neighbor/file
  $ cp neighbor/.git/config neighbor-config.before
  $ cp neighbor/.git/index neighbor-index.before
  $ neighbor_head=$(git -C neighbor rev-parse HEAD)
  $ git clone -q upstream reused
  $ legacy_config reused "file://${TESTTMP}/upstream"
  $ josh migrate reused --mount upstream 2>/dev/null | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Migrated worktree at ${TESTTMP}/reused
  $ git --git-dir=${JOSH_STORE}/.josh ls-tree --name-only refs/josh/super:store/remotes
  upstream
  $ test "$(git -C neighbor rev-parse HEAD)" = "${neighbor_head}"
  $ cmp neighbor-config.before neighbor/.git/config
  $ cmp neighbor-index.before neighbor/.git/index
  $ cat neighbor/file
  contents
  dirty
  $ git -C neighbor show HEAD:neighbor
  neighbor
  $ git -C reused show HEAD:file
  contents
  $ git -C reused config josh.store | sed "s|${TESTTMP}|\${TESTTMP}|g"
  ${TESTTMP}/central

Explicit --store overrides JOSH_STORE; --mount and a legacy sidecar preserve a
projected checkout rather than checking out the upstream root.

  $ git clone -q upstream projected
  $ (cd projected && josh-filter -s :/sub master --update refs/heads/master >/dev/null)
  $ git -C projected reset -q --hard master
  $ mkdir -p projected/.git/josh/remotes
  $ printf '%s\n' ':~(' "    fetch=\"+refs/heads/*:refs/josh/remotes/origin/*\"" "    url=\"file://${TESTTMP}/upstream\"" ')[' '    :/sub' ']' > projected/.git/josh/remotes/origin.josh
  $ cp projected/.git/josh/remotes/origin.josh sidecar.before
  $ cp projected/.git/config projected-config.before
  $ projected_head=$(git -C projected rev-parse HEAD)
  $ josh --store explicit migrate projected --mount team/project 2>/dev/null | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Migrated worktree at ${TESTTMP}/projected
  $ git -C projected config josh.store | sed "s|${TESTTMP}|\${TESTTMP}|g"
  ${TESTTMP}/explicit
  $ test "$(git -C projected rev-parse HEAD)" = "${projected_head}"
  $ cat projected/file
  projected
  $ test ! -e projected/sub
  $ test ! -e projected/.git/josh/remotes
  $ cmp sidecar.before projected/.git/josh/migration-backup/remotes/origin.josh
  $ cmp projected-config.before projected/.git/josh/migration-backup/config
  $ josh --store explicit worktree list | sed "s|${TESTTMP}|\${TESTTMP}|g"
  ${TESTTMP}/projected	*	:/team/project/sub (glob)
  $ remote_key=$(git --git-dir=explicit/.josh ls-tree --name-only refs/josh/super:store/remotes)
  $ git --git-dir=explicit/.josh show "refs/josh/super:store/remotes/${remote_key}/url" | sed "s|${TESTTMP}|\${TESTTMP}|g"
  file://${TESTTMP}/upstream (no-eol)
  $ git --git-dir=explicit/.josh show "refs/josh/super:store/remotes/${remote_key}/mount"
  team/project (no-eol)
  $ git --git-dir=${JOSH_STORE}/.josh ls-tree --name-only refs/josh/super:store/remotes
  upstream

An incompatible existing mount is rejected before touching the legacy checkout
or changing the store's configured remote.

  $ git clone -q upstream different-upstream
  $ git clone -q different-upstream collision
  $ legacy_config collision "file://${TESTTMP}/different-upstream"
  $ cp collision/.git/config collision-config.before
  $ collision_head=$(git -C collision rev-parse HEAD)
  $ store_head=$(git --git-dir=${JOSH_STORE}/.josh rev-parse refs/josh/super)
  $ josh migrate collision --mount upstream >/dev/null 2>&1 && echo accepted || echo rejected
  rejected
  $ cmp collision-config.before collision/.git/config
  $ test "$(git -C collision rev-parse HEAD)" = "${collision_head}"
  $ test "$(git --git-dir=${JOSH_STORE}/.josh rev-parse refs/josh/super)" = "${store_head}"
  $ test ! -e collision/.git/josh/migration-backup
  $ cat collision/file
  contents

Fetch failure leaves the source configuration, refs, objects and working tree
usable; the same invocation succeeds once the upstream becomes available.

  $ git clone -q upstream retry
  $ legacy_config retry "file://${TESTTMP}/temporarily-missing"
  $ echo retry-local > retry/retry-local
  $ git -C retry add retry-local
  $ git -C retry commit -q -m retry-local
  $ cp retry/.git/config retry-config.before
  $ cp retry/.git/index retry-index.before
  $ cp retry/.git/logs/HEAD retry-log.before
  $ git -C retry show-ref > retry-refs.before
  $ josh --store retry-store migrate retry >/dev/null 2>&1 && echo accepted || echo rejected
  rejected
  $ cmp retry-config.before retry/.git/config
  $ cmp retry-index.before retry/.git/index
  $ cmp retry-log.before retry/.git/logs/HEAD
  $ git -C retry show-ref > retry-refs.after
  $ cmp retry-refs.before retry-refs.after
  $ git -C retry show HEAD:retry-local
  retry-local
  $ cat retry/retry-local
  retry-local
  $ test ! -e retry/.git/josh/migration-backup
  $ git clone -q upstream temporarily-missing
  $ josh --store retry-store migrate retry 2>/dev/null | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Migrated worktree at ${TESTTMP}/retry
  $ cmp retry-config.before retry/.git/josh/migration-backup/config
  $ git -C retry show HEAD:retry-local
  retry-local
  $ git -C retry config josh.store | sed "s|${TESTTMP}|\${TESTTMP}|g"
  ${TESTTMP}/retry-store

Git linked worktrees and their shared repository are rejected without changing
either checkout or the shared configuration and refs.

  $ git clone -q upstream shared
  $ legacy_config shared "file://${TESTTMP}/upstream"
  $ git -C shared worktree add -q -b linked-branch ../linked
  $ cp shared/.git/config shared-config.before
  $ cp shared/.git/index shared-index.before
  $ cp linked/.git linked-gitfile.before
  $ git -C shared show-ref > shared-refs.before
  $ linked_head=$(git -C linked rev-parse HEAD)
  $ josh migrate linked >/dev/null 2>&1 && echo accepted || echo rejected
  rejected
  $ josh migrate shared >/dev/null 2>&1 && echo accepted || echo rejected
  rejected
  $ cmp shared-config.before shared/.git/config
  $ cmp shared-index.before shared/.git/index
  $ cmp linked-gitfile.before linked/.git
  $ git -C shared show-ref > shared-refs.after
  $ cmp shared-refs.before shared-refs.after
  $ test "$(git -C linked rev-parse HEAD)" = "${linked_head}"
  $ cat shared/file linked/file
  contents
  contents
  $ test ! -e shared/.git/josh/migration-backup

A locked Git configuration prevents attachment without modifying the source;
removing the lock makes the same migration retryable.

  $ git clone -q upstream locked
  $ legacy_config locked "file://${TESTTMP}/upstream"
  $ echo locked-local > locked/locked-local
  $ git -C locked add locked-local
  $ git -C locked commit -q -m locked-local
  $ cp locked/.git/config locked-config.before
  $ cp locked/.git/index locked-index.before
  $ cp locked/.git/logs/HEAD locked-log.before
  $ git -C locked show-ref > locked-refs.before
  $ echo held > locked/.git/config.lock
  $ josh migrate locked >/dev/null 2>&1 && echo accepted || echo rejected
  rejected
  $ cmp locked-config.before locked/.git/config
  $ cmp locked-index.before locked/.git/index
  $ cmp locked-log.before locked/.git/logs/HEAD
  $ git -C locked show-ref > locked-refs.after
  $ cmp locked-refs.before locked-refs.after
  $ cat locked/.git/config.lock locked/locked-local
  held
  locked-local
  $ git -C locked show HEAD:locked-local
  locked-local
  $ rm locked/.git/config.lock
  $ josh migrate locked 2>/dev/null | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Migrated worktree at ${TESTTMP}/locked
  $ cmp locked-config.before locked/.git/josh/migration-backup/config
  $ git -C locked show HEAD:locked-local
  locked-local
