  $ export TESTTMP=${PWD}
  $ export JOSH_EXPERIMENTAL_FEATURES=1

Create a remote compose result ref.

  $ git init -q --bare remote
  $ git init -q seed
  $ cd seed
  $ echo result > result
  $ git add result
  $ git commit -q -m "seed compose result"
  $ git push -q ${TESTTMP}/remote HEAD:refs/josh/compose
  $ remote_oid=$(git rev-parse HEAD)

Pulling compose metadata must persist the ref for later CLI invocations.

  $ git init -q ${TESTTMP}/local
  $ cd ${TESTTMP}/local
  $ git for-each-ref --format='%(refname)' refs/josh/compose
  $ josh compose pull --remote ${TESTTMP}/remote 2>/dev/null
  $ test "$(git rev-parse refs/josh/compose)" = "${remote_oid}"
  $ git cat-file -t refs/josh/compose
  commit

Compose graphing must discard objects created while applying the workspace filter.

  $ git init -q ${TESTTMP}/filtered
  $ cd ${TESTTMP}/filtered
  $ mkdir -p image-context images
  $ echo 'FROM scratch' > image-context/Dockerfile
  $ echo ':$label="friendly image"' > images/test.josh
  $ echo 'context = :/image-context' >> images/test.josh
  $ echo ':$label="ephemeral-workspace"' > compose.josh
  $ echo ':#image[:+images/test]' >> compose.josh
  $ echo ':$output="none"' >> compose.josh
  $ echo 'worktree = :/image-context' >> compose.josh
  $ git add compose.josh image-context images
  $ git commit -q -m "add compose workspace"
  $ workspace=$(josh compose list-jobs --all --revision HEAD)

Abbreviated commit SHAs must select the same compose input.

  $ short=$(git rev-parse --short HEAD)
  $ test "$(josh compose list-jobs --all -r "${short}")" = "${workspace}"
  $ josh compose graph -r HEAD | sed -E 's/[0-9a-f]{40}/OID/g'
  direction: down
  image_OID: "image friendly image"
  job_OID: "ephemeral-workspace"
  image_OID -> job_OID: "image"
  $ test -n "${workspace}"
  $ git cat-file -e "${workspace}" 2>/dev/null
  [1]

Compose run status lines use the image label rather than its content hash.

  $ mkdir bin
  $ printf '%s\n' '#!/bin/sh' 'if [ "$1" = image ]; then exit 1; fi' 'if [ "$1" = build ]; then cat >/dev/null; fi' 'exit 0' > bin/docker
  $ chmod +x bin/docker
  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker -r HEAD 2>&1 | sed -E 's/[0-9a-f]{40}/OID/g'
  [ephemeral-workspace] Running (OID)
  [image:friendly image] Building...
  [image:friendly image] Built successfully
  [ephemeral-workspace] SUCCESS

Cached stdout is replayed only for the requested workspace, not its dependencies.

  $ git init -q ${TESTTMP}/cache-output
  $ cd ${TESTTMP}/cache-output
  $ mkdir -p bin image-context images jobs worktree
  $ echo 'FROM scratch' > image-context/Dockerfile
  $ echo contents > worktree/file
  $ cat > images/test.josh <<'EOF'
  > :$label="cache output"
  > context = :/image-context
  > EOF
  $ cat > jobs/dependency.josh <<'EOF'
  > :$label="dependency"
  > :$output="none"
  > :#image[:+images/test]
  > :$cmd="dependency stdout"
  > worktree = :/worktree
  > EOF
  $ cat > compose.josh <<'EOF'
  > :$label="requested"
  > :$output="none"
  > :#image[:+images/test]
  > :$cmd="requested stdout"
  > inputs = :[
  >     :#dependency[:+jobs/dependency]
  > ]
  > worktree = :/worktree
  > EOF
  $ git add .
  $ git commit -q -m "add cached output workspaces"
  $ cat > bin/docker <<'EOF'
  > #!/bin/sh
  > if [ "$1" = image ]; then test -e image-built; exit $?; fi
  > if [ "$1" = build ]; then cat >/dev/null; touch image-built; exit 0; fi
  > if [ "$1" = run ]; then
  >     for arg do command=$arg; done
  >     case "$command" in *stdout) printf '%s\n' "$command";; esac
  > fi
  > exit 0
  > EOF
  $ chmod +x bin/docker
  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker -r HEAD 2>&1 | sed -E 's/[0-9a-f]{40}/OID/g'
  [dependency] Running (OID)
  [image:cache output] Building...
  [image:cache output] Built successfully
  dependency stdout
  [dependency] SUCCESS
  [requested] Running (OID)
  [image:cache output] Already built
  requested stdout
  [requested] SUCCESS
  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker -r HEAD 2>&1 | sed -E 's/[0-9a-f]{40}/OID/g'
  [requested] Using cached output (OID)
  requested stdout

Command overrides and shells are ephemeral and do not replace the configured cached result.

  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker :+compose -r HEAD -- echo 'override stdout' 2>&1 | sed -E 's/[0-9a-f]{40}/OID/g'
  [dependency] Using cached output (OID)
  [requested] Running (OID)
  [image:cache output] Already built
  override stdout
  [requested] SUCCESS
  $ PATH="${PWD}/bin:${PATH}" josh compose shell --backend docker :+compose -r HEAD -- echo 'shell stdout' 2>&1 | sed -E 's/[0-9a-f]{40}/OID/g'
  [dependency] Using cached output (OID)
  [requested] Running (OID)
  [image:cache output] Already built
  shell stdout
  [requested] SUCCESS
  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker -r HEAD 2>&1 | sed -E 's/[0-9a-f]{40}/OID/g'
  [requested] Using cached output (OID)
  requested stdout
  $ sed 's/requested stdout/updated requested stdout/' compose.josh > compose.josh.new
  $ mv compose.josh.new compose.josh
  $ git add compose.josh
  $ git commit -q -m "update requested workspace"
  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker -r HEAD 2>&1 | sed -E 's/[0-9a-f]{40}/OID/g'
  [dependency] Using cached output (OID)
  [requested] Running (OID)
  [image:cache output] Already built
  updated requested stdout
  [requested] SUCCESS

Revision object expressions resolve across every compose planning command. Named revision options can
follow the positional filter.

  $ git init -q ${TESTTMP}/revisions
  $ cd ${TESTTMP}/revisions
  $ mkdir -p ws
  $ cat > ws/context.josh <<'EOF'
  > :$label="revision job"
  > :$output="none"
  > worktree = :[
  >     :$.={#baseline|#^}
  > ]
  > EOF
  $ echo parent > selected
  $ git add .
  $ git commit -q -m "parent"
  $ parent=$(git rev-parse HEAD)
  $ echo current > selected
  $ git commit -q -am "current"
  $ current=$(git rev-parse HEAD)
  $ git checkout -q -b explicit "${parent}"
  $ echo explicit > selected
  $ git commit -q -am "explicit"
  $ explicit=$(git rev-parse HEAD)
  $ git checkout -q master
  $ filter=:+ws/context
  $ default_job=$(josh compose list-jobs --all "${filter}" --revision "${current}")
  $ explicit_job=$(josh compose list-jobs --all --arg baseline="${explicit}" --revision "${current}" "${filter}")
  $ test -n "${default_job}"
  $ test -n "${explicit_job}"
  $ test "${default_job}" != "${explicit_job}"
  $ default_graph=$(josh compose graph "${filter}" --revision "${current}")
  $ explicit_graph=$(josh compose graph --arg baseline="${explicit}" --revision "${current}" "${filter}")
  $ case "${default_graph}" in *"job_${default_job}"*) true;; *) false;; esac
  $ case "${explicit_graph}" in *"job_${explicit_job}"*) true;; *) false;; esac
  $ test -z "$(josh compose list-images --all "${filter}" --revision "${current}")"
  $ test -z "$(josh compose list-images --all --arg baseline="${explicit}" --revision "${current}" "${filter}")"
  $ mkdir bin
  $ printf '%s\n' '#!/bin/sh' 'if [ "$1" = image ]; then exit 1; fi' 'if [ "$1" = build ]; then cat >/dev/null; fi' 'exit 0' > bin/docker
  $ chmod +x bin/docker
  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker --revision "${current}" "${filter}" >/dev/null
  [revision job] Running (aa92c051291e109700d69ab90869ccadfd476f6c)
  [revision job] Done (orchestrator)

  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker --arg baseline="${explicit}" --revision "${current}" "${filter}" >/dev/null
  [revision job] Running (972881bf274d3c5b76e9db11bb692ef996b88299)
  [revision job] Done (orchestrator)

the synthetic snapshot commit exists only in the transaction object store.

  $ echo working > selected
  $ working_default=$(josh compose list-jobs --all --revision . "${filter}")
  $ working_explicit=$(josh compose list-jobs --all --arg baseline=HEAD --revision . "${filter}")
  $ test "${working_default}" = "${working_explicit}"
  $ git add selected
  $ index_default=$(josh compose list-jobs --all --revision + "${filter}")
  $ index_explicit=$(josh compose list-jobs --all --arg baseline=HEAD --revision + "${filter}")
  $ test "${index_default}" = "${index_explicit}"
  $ git reset -q --hard

the parent fallback.

  $ git merge -q --no-ff -s ours explicit -m "merge"
  $ merge=$(git rev-parse HEAD)
  $ merge_default=$(josh compose list-jobs --all --revision "${merge}" "${filter}")
  $ merge_explicit=$(josh compose list-jobs --all --arg baseline="${current}" --revision "${merge}" "${filter}")
  $ test "${merge_default}" = "${merge_explicit}"
  $ root=$(printf 'root\n' | git commit-tree "${parent}^{tree}")
  $ josh compose list-jobs --all --revision "${root}" "${filter}" 2>warning
  4b825dc642cb6eb9a060e54bf8d69288fbee4904
  $ grep -o 'whole view is empty' warning
  whole view is empty
  $ grep -o 'has no parent 1' warning
  has no parent 1
  $ josh compose graph --revision "${root}" "${filter}" 2>warning
  direction: down
  job_4b825dc642cb6eb9a060e54bf8d69288fbee4904: "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
  $ grep -o 'whole view is empty' warning
  whole view is empty
  $ josh compose list-images --all --revision "${root}" "${filter}" 2>warning
  $ grep -o 'whole view is empty' warning
  whole view is empty
  $ PATH="${PWD}/bin:${PATH}" josh compose run --backend docker --revision "${root}" "${filter}" >output 2>warning
  $ grep -o 'whole view is empty' warning
  whole view is empty
  $ grep -o 'Done (orchestrator)' warning
  Done (orchestrator)

  $ josh compose list-jobs --all --arg baseline="${explicit}" --revision "${root}" "${filter}" >/dev/null

workspace identity between invocations.

  $ git branch -f moving "${parent}"
  $ moving_parent=$(josh compose list-jobs --all --arg baseline=moving --revision "${merge}" "${filter}")
  $ git branch -f moving "${explicit}"
  $ moving_explicit=$(josh compose list-jobs --all --arg baseline=moving --revision "${merge}" "${filter}")
  $ test "${moving_parent}" != "${moving_explicit}"
  $ josh compose list-jobs --all --arg baseline=missing --revision "${merge}" "${filter}" >/dev/null 2>&1
  [1]

  $ josh compose list-jobs --all --arg baseline="${parent}..${merge}" --revision "${merge}" "${filter}" >/dev/null 2>&1
  [1]

  $ josh compose list-jobs --all --arg baseline="${parent}" --arg baseline="${explicit}" --revision "${merge}" "${filter}" >/dev/null 2>&1
  [1]

  $ josh compose list-jobs --all --arg input=HEAD --revision "${merge}" "${filter}" >/dev/null 2>&1
  [2]

Revision branches use the original input, including worktree and index snapshots.

  $ revision_filter=':rev(=={@}::selected,_:empty)'
  $ for input in "${parent}" "${current}" "${merge}" . +; do
  >   expected=$(josh compose list-jobs --all --revision "$input" ::selected)
  >   actual=$(josh compose list-jobs --all --revision "$input" "$revision_filter")
  >   test "$actual" = "$expected" || exit 1
  > done
  $ expected=$(josh compose list-jobs --all --revision "${explicit}" ::selected)
  $ actual=$(josh compose list-jobs --all --arg target="${merge}" --revision "${explicit}" ':rev(=={@target^2}::selected,_:empty)')
  $ test "$actual" = "$expected"
  $ actual=$(josh compose list-jobs --all --arg target="${merge}" --revision "${current}" ':rev(<{@target}::selected,_:empty)')
  $ expected=$(josh compose list-jobs --all --revision "${current}" ::selected)
  $ test "$actual" = "$expected"
