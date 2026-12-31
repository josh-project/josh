Workspace pushes preserve the definition's bytes and file mode instead of formatting it.

  $ git init -q real_repo
  $ cd real_repo
  $ mkdir -p sub1 sub2 ws
  $ echo original > sub1/file
  $ echo hidden > sub1/hidden
  $ echo other > sub2/file
  $ printf '# keep these comments\n# and spacing\n\nb = :/sub2\na=:/sub1' > ws/workspace.josh
  $ git add .
  $ git commit -qm initial
  $ josh-filter :workspace=ws master --update refs/heads/filtered >/dev/null
  $ git checkout -q filtered
  $ definition=$(git rev-parse HEAD:workspace.josh)
  $ echo edited > a/file
  $ git commit -qam 'edit mapped file'
  $ josh-filter :workspace=ws master --update refs/heads/filtered --reverse --check-roundtrip >/dev/null
  $ test "$(git rev-parse master:ws/workspace.josh)" = "$definition"
  $ git show master:sub1/file
  edited
  $ git diff --name-only master^ master
  sub1/file

Edits to comments, spacing, mapping order, and the executable bit survive unchanged too.

  $ printf '# revised comment\n\na  =  :/sub1\n\nb=:/sub2' > workspace.josh
  $ chmod +x workspace.josh
  $ git add workspace.josh
  $ git commit -qm 'edit workspace source'
  $ definition=$(git rev-parse HEAD:workspace.josh)
  $ josh-filter :workspace=ws master --update refs/heads/filtered --reverse --check-roundtrip >/dev/null
  $ test "$(git rev-parse master:ws/workspace.josh)" = "$definition"
  $ git ls-tree master ws/workspace.josh | cut -d' ' -f1
  100755
  $ josh-filter :workspace=ws master --update refs/heads/refiltered >/dev/null
  $ test "$(git rev-parse filtered^{tree})" = "$(git rev-parse refiltered^{tree})"

Revision expressions remain dynamic source, not a resolved object ID written back on push.

  $ export JOSH_EXPERIMENTAL_FEATURES=1
  $ git checkout -q master
  $ printf '# dynamic selector\n\na = :/sub1:exclude[:$.={#}:/sub1::hidden]' > ws/workspace.josh
  $ git commit -qam 'use revision expression'
  $ josh-filter :workspace=ws master --update refs/heads/contextual >/dev/null
  $ git checkout -q contextual
  $ test ! -e a/hidden
  $ definition=$(git rev-parse HEAD:workspace.josh)
  $ echo contextual > a/file
  $ git commit -qam 'edit contextual workspace'
  $ josh-filter :workspace=ws master --update refs/heads/contextual --reverse --check-roundtrip >/dev/null
  $ test "$(git rev-parse master:ws/workspace.josh)" = "$definition"
  $ git show master:sub1/file
  contextual
  $ git show master:sub1/hidden
  hidden
  $ git diff --name-only master^ master
  sub1/file
  $ josh-filter :workspace=ws master --update refs/heads/refiltered >/dev/null
  $ test "$(git rev-parse contextual^{tree})" = "$(git rev-parse refiltered^{tree})"
