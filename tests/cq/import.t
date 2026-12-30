Initialize an existing bare metarepo. The seed commit has an empty tree; the
content/ and meta/ roots do not need placeholders.

  $ export TESTTMP=${PWD}
  $ git init -q --bare meta
  $ josh-cq --data-dir meta init
  Initialized metarepo
  $ git --git-dir=meta ls-tree master

Create two independent projects, with multiple commits in the web project.

  $ git init -q web
  $ cd web
  $ echo 'web v1' > web.txt
  $ git add web.txt
  $ git commit -q -m 'web v1'
  $ echo 'web v2' > web.txt
  $ echo 'shared' > shared.txt
  $ git add .
  $ git commit -q -m 'web v2'
  $ WEB_TIP=$(git rev-parse master)
  $ cd ${TESTTMP}

  $ git init -q core
  $ cd core
  $ echo 'core v1' > core.txt
  $ git add core.txt
  $ git commit -q -m 'core v1'
  $ CORE_TIP=$(git rev-parse master)
  $ cd ${TESTTMP}

Add unrelated content and queue metadata to the initialized metarepo.

  $ git clone -q meta bootstrap
  $ cd bootstrap
  $ mkdir -p content/docs meta/queue
  $ echo 'unrelated' > content/docs/readme.txt
  $ echo 'queue state' > meta/queue/state.txt
  $ git add .
  $ git commit -q -m 'unrelated metarepo state'
  $ git push -q origin master
  $ BOOTSTRAP_TIP=$(git rev-parse master)
  $ cd ${TESTTMP}/meta

Initialization must not replace an existing master.

  $ RUST_LIB_BACKTRACE=0 josh-cq init
  Error: Metarepo master already exists
  [1]
  $ test "$(git rev-parse master)" = "${BOOTSTRAP_TIP}" && echo master-unchanged
  master-unchanged

Import the first project using only its stored link configuration.

  $ export JOSH_EXPERIMENTAL_FEATURES=1
  $ josh link add ${TESTTMP}/web :/apps/web --id web --forge test | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Added link 'web': ${TESTTMP}/web refs/heads/master :/apps/web
  $ josh link import web
  Imported link 'web' into content/apps/web

The import is an unrelated-history merge with the old metarepo tip first and
the prefixed project tip second. The complete source history is retained.

  $ test "$(git rev-parse master^1)" = "${BOOTSTRAP_TIP}" && echo first-parent-is-bootstrap
  first-parent-is-bootstrap
  $ test "$(josh-filter :/content:/apps/web master^2)" = "${WEB_TIP}" && echo second-parent-is-web-import
  second-parent-is-web-import
  $ git show master^2^:content/apps/web/web.txt
  web v1
  $ git show master:content/apps/web/web.txt
  web v2
  $ git show master:content/apps/web/shared.txt
  shared
  $ git show master:content/docs/readme.txt
  unrelated
  $ git show master:meta/queue/state.txt
  queue state
  $ test "$(git -C ${TESTTMP}/web rev-parse master)" = "${WEB_TIP}" && echo source-unchanged
  source-unchanged

Projecting through content/ and then the stored subdirectory filter recovers
the exact source commit, not merely an equivalent tree.

  $ test "$(josh-filter :/content:/apps/web master)" = "${WEB_TIP}" && echo web-roundtrip
  web-roundtrip

Import a second project at another nested destination.

  $ FIRST_IMPORT=$(git rev-parse master)
  $ josh link add ${TESTTMP}/core :/libs/core --id core --forge test | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Added link 'core': ${TESTTMP}/core refs/heads/master :/libs/core
  $ josh link import core
  Imported link 'core' into content/libs/core
  $ test "$(git rev-parse master^1)" = "${FIRST_IMPORT}" && echo first-parent-is-first-import
  first-parent-is-first-import
  $ test "$(josh-filter :/content:/libs/core master^2)" = "${CORE_TIP}" && echo second-parent-is-core-import
  second-parent-is-core-import
  $ git show master:content/libs/core/core.txt
  core v1

Both projections still reproduce their source tips after the second merge,
and unrelated metarepo paths remain intact.

  $ test "$(josh-filter :/content:/apps/web master)" = "${WEB_TIP}" && echo web-roundtrip-after-core
  web-roundtrip-after-core
  $ test "$(josh-filter :/content:/libs/core master)" = "${CORE_TIP}" && echo core-roundtrip
  core-roundtrip
  $ git show master:content/docs/readme.txt
  unrelated
  $ git show master:meta/queue/state.txt
  queue state

A repeated import is rejected without moving master.

  $ BEFORE_REPEAT=$(git rev-parse master)
  $ josh link import web
  Error: Destination 'content/apps/web' for link 'web' is already populated
  Destination 'content/apps/web' for link 'web' is already populated
  [1]
  $ test "$(git rev-parse master)" = "${BEFORE_REPEAT}" && echo repeat-left-master-unchanged
  repeat-left-master-unchanged

Only a simple subdirectory filter has an unambiguous import destination.

  $ josh link add ${TESTTMP}/web :/ --id unsupported --forge test | sed "s|${TESTTMP}|\${TESTTMP}|g"
  Added link 'unsupported': ${TESTTMP}/web refs/heads/master :/
  $ josh link import unsupported
  Error: Link 'unsupported' must use a simple subdirectory filter (for example :/apps/web)
  Link 'unsupported' must use a simple subdirectory filter (for example :/apps/web)
  [1]
  $ test "$(git rev-parse master)" = "${BEFORE_REPEAT}" && echo unsupported-left-master-unchanged
  unsupported-left-master-unchanged

A subdirectory mount cannot escape content/ or move a checked-out branch.

  $ josh link add ${TESTTMP}/web :/../meta --id outside > /dev/null
  $ josh link import outside
  Error: Link 'outside' must use a simple subdirectory filter (for example :/apps/web)
  Link 'outside' must use a simple subdirectory filter (for example :/apps/web)
  [1]
  $ test "$(git rev-parse master)" = "${BEFORE_REPEAT}"
  $ cd ${TESTTMP}/bootstrap
  $ RUST_LIB_BACKTRACE=0 josh-cq init
  Error: Metarepo must be bare
  [1]
  $ josh link import web
  Error: Metarepo must be bare
  Metarepo must be bare
  [1]
