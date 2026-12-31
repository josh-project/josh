  $ export TESTTMP=${PWD}
  $ if [ -n "${CARGO_TARGET_DIR+x}" ]; then
  >     export TARGET_DIR=${CARGO_TARGET_DIR}
  > else
  >     export TARGET_DIR=${TESTDIR}/../../target
  > fi
  $ export "PATH=${TARGET_DIR}/debug:${PATH}"

  $ cd ${TESTTMP}
  $ git init -q real_repo 1> /dev/null
  $ cd real_repo

  $ mkdir sub1
  $ echo contents1 > sub1/file1
  $ git add sub1
  $ git commit -m "add file1" 1> /dev/null

  $ mkdir sub2
  $ echo contents1 > sub2/file2
  $ git add sub2
  $ git commit -m "add file2" 1> /dev/null

  $ mkdir -p ws/c
  $ cat > ws/workspace.josh <<EOF
  > a/b = :/sub2
  > c = :/sub1
  > EOF

  $ echo ws_content > ws/c/file1
  $ git add ws
  $ git commit -m "add ws" 1> /dev/null

  $ git log --graph --pretty=%s
  * add ws
  * add file2
  * add file1
  $ git-tree-pretty .
  .
  ├── sub1/
  │   └── file1
  │       ┆  contents1
  ├── sub2/
  │   └── file2
  │       ┆  contents1
  └── ws/
      ├── c/
      │   └── file1
      │       ┆  ws_content
      └── workspace.josh
          ┆  a/b = :/sub2
          ┆  c = :/sub1


  $ josh-filter :workspace=ws master --update refs/heads/ws
  4da312ea25eac6a97c651e185ff76f9bc488b963
  $ git checkout ws 1> /dev/null
  Switched to branch 'ws'
  $ git log --graph --pretty=%s
  * add ws
  * add file2
  * add file1
  $ git-tree-pretty .
  .
  ├── a/
  │   └── b/
  │       └── file2
  │           ┆  contents1
  ├── c/
  │   └── file1
  │       ┆  ws_content
  └── workspace.josh
      ┆  a/b = :/sub2
      ┆  c = :/sub1


  $ echo contents3 > ws_created_file
  $ git add ws_created_file
  $ git commit -m "add ws_created_file" 1> /dev/null

  $ josh-filter :workspace=ws master --update refs/heads/ws --reverse
  1697d1f6f06f9ac673b73df36b53defc40368753
  $ josh-filter :workspace=ws master --update refs/heads/ws --reverse --check-roundtrip
  1697d1f6f06f9ac673b73df36b53defc40368753

  $ git checkout master
  Switched to branch 'master'

  $ git-tree-pretty .
  .
  ├── sub1/
  │   └── file1
  │       ┆  ws_content
  ├── sub2/
  │   └── file2
  │       ┆  contents1
  └── ws/
      ├── c/
      │   └── file1
      │       ┆  ws_content
      ├── workspace.josh
      │   ┆  a/b = :/sub2
      │   ┆  c = :/sub1
      └── ws_created_file
          ┆  contents3


  $ git log --graph --pretty=%s
  * add ws_created_file
  * add ws
  * add file2
  * add file1
