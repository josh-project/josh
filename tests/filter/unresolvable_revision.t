Unresolvable definitions empty the whole view and warn at the selected input, including cache hits.

  $ export JOSH_EXPERIMENTAL_FEATURES=1
  $ git init -q repo
  $ cd repo
  $ mkdir defs
  $ printf ':$.={#^}\n' > defs/parent.josh
  $ echo visible > kept
  $ git add .
  $ git commit -qm root
  $ josh-filter ':exclude[:+defs/parent]' HEAD >result 2>warning
  $ cat result
  0000000000000000000000000000000000000000
  $ grep -o 'whole view is empty' warning
  whole view is empty
  $ grep -o 'defs/parent.josh' warning
  defs/parent.josh
  $ grep -o 'has no parent 1' warning
  has no parent 1
  $ josh-filter ':exclude[:+defs/parent]' HEAD >result 2>warning
  $ grep -o 'whole view is empty' warning
  whole view is empty

The existing GraphQL warning surface retains the resolution diagnostic.

  $ josh-filter ':exclude[:+defs/parent]' HEAD --graphql '{rev(at:"HEAD",filter:":exclude[:+defs/parent]"){warnings{message}}}' >query 2>warning
  $ grep -o 'whole view is empty' query
  whole view is empty
  $ grep -o 'has no parent 1' query
  has no parent 1

A resolving tip keeps its output and does not warn about an unresolvable ancestor.

  $ git commit -qm child --allow-empty
  $ josh-filter ':[::kept,:+defs/parent]' HEAD >result 2>warning
  $ test ! -s warning
  $ git show FILTERED_HEAD:kept
  visible
