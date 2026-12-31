  $ . ${TESTDIR}/setup_test_env.sh
  $ cd ${TESTTMP}


  $ git clone -q http://localhost:8001/real_repo.git
  warning: You appear to have cloned an empty repository.


  $ cd real_repo

  $ git status
  On branch master
  
  No commits yet
  
  nothing to commit (create/copy files and use "git add" to track)

  $ git checkout -q -b master


  $ echo content1 > file1 1> /dev/null
  $ git add .
  $ git commit -m "initial" 1> /dev/null

  $ git checkout -q -b new1
  $ echo content > newfile1 1> /dev/null
  $ git add .
  $ git commit -m "add newfile1" 1> /dev/null

  $ git checkout -q master 1> /dev/null
  $ echo content > newfile_master 1> /dev/null
  $ git add .
  $ git commit -m "newfile master" 1> /dev/null

  $ git merge -q new1 --no-ff

  $ mkdir -p sub1/subsub
  $ echo contents1 > sub1/subsub/file1
  $ git add .
  $ git commit -m "add file1" 1> /dev/null

  $ mkdir sub2
  $ echo contents1 > sub2/file2
  $ git add sub2
  $ git commit -m "add file2" 1> /dev/null

  $ mkdir ws
  $ cat > ws/workspace.josh <<EOF
  > a/b = :/sub2
  > c = :/sub1
  > EOF

  $ git add ws
  $ git commit -m "add workspace" 1> /dev/null

  $ mkdir sub3
  $ echo contents3 > sub3/file3
  $ git add sub3
  $ git commit -m "add file3" 1> /dev/null

  $ cat > ws/workspace.josh <<EOF
  > a/b = :/sub2
  > c = :/sub1
  > d = :/sub3
  > EOF

  $ git add ws
  $ git commit -m "mod workspace" 1> /dev/null

  $ git log --graph --pretty=%s
  * mod workspace
  * add file3
  * add workspace
  * add file2
  * add file1
  *   Merge branch 'new1'
  |\  
  | * add newfile1
  * | newfile master
  |/  
  * initial


  $ git push
  To http://localhost:8001/real_repo.git
   * [new branch]      master -> master

  $ cd ${TESTTMP}

  $ git clone -q http://localhost:8002/real_repo.git:workspace=ws:prefix=pre:/pre.git ws
  $ cd ws
  $ git-tree-pretty .
  .
  ├── a/
  │   └── b/
  │       └── file2
  │           ┆  contents1
  ├── c/
  │   └── subsub/
  │       └── file1
  │           ┆  contents1
  ├── d/
  │   └── file3
  │       ┆  contents3
  └── workspace.josh
      ┆  a/b = :/sub2
      ┆  c = :/sub1
      ┆  d = :/sub3

  $ git log --graph --pretty=%s
  *   mod workspace
  |\  
  | * add file3
  * add workspace
  * add file2
  * add file1

  $ git-tree-pretty HEAD~1
  .
  ├── a/
  │   └── b/
  │       └── file2
  │           ┆  contents1
  ├── c/
  │   └── subsub/
  │       └── file1
  │           ┆  contents1
  └── workspace.josh
      ┆  a/b = :/sub2
      ┆  c = :/sub1

  $ git-tree-pretty HEAD~2
  .
  ├── a/
  │   └── b/
  │       └── file2
  │           ┆  contents1
  └── c/
      └── subsub/
          └── file1
              ┆  contents1


  $ echo newfile_1_contents > c/subsub/newfile_1
  $ git rm c/subsub/file1
  rm 'c/subsub/file1'
  $ echo newfile_2_contents > a/b/newfile_2
  $ echo ws_file_contents > ws_file

  $ git add .

  $ git commit -m "add in filter" 1> /dev/null

  $ git push 2>&1 >/dev/null | sed -e 's/[ ]*$//g'
  remote: josh-proxy: pre-receive hook
  remote: upstream: response status: 200 OK
  remote: upstream: response body:
  remote:
  remote: To http://localhost:8001/real_repo.git
  remote:    aaec05d..9beddf6  JOSH_PUSH -> master
  To http://localhost:8002/real_repo.git:workspace=ws:prefix=pre:/pre.git
     6712cb1..7de0331  master -> master

  $ git pull -q origin master --rebase 1>/dev/null

  $ git mv d w
  $ cat > workspace.josh <<EOF
  > a/b = :/sub2
  > c = :/sub1
  > w = :/sub3
  > EOF

  $ git add .
  $ git commit -m "try to modify ws" 1> /dev/null

  $ git push 2>&1 >/dev/null | sed -e 's/[ ]*$//g'
  remote: josh-proxy: pre-receive hook
  remote: upstream: response status: 200 OK
  remote: upstream: response body:
  remote:
  remote: To http://localhost:8001/real_repo.git
  remote:    9beddf6..1c4a782  JOSH_PUSH -> master
  To http://localhost:8002/real_repo.git:workspace=ws:prefix=pre:/pre.git
     7de0331..5dcb00f  master -> master
$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull --rebase 2> /dev/null
  Already up to date.

Note that d/ is still in the tree but now it is not overlayed
  $ git-tree-pretty .
  .
  ├── a/
  │   └── b/
  │       ├── file2
  │       │   ┆  contents1
  │       └── newfile_2
  │           ┆  newfile_2_contents
  ├── c/
  │   └── subsub/
  │       └── newfile_1
  │           ┆  newfile_1_contents
  ├── w/
  │   └── file3
  │       ┆  contents3
  ├── workspace.josh
  │   ┆  a/b = :/sub2
  │   ┆  c = :/sub1
  │   ┆  w = :/sub3
  └── ws_file
      ┆  ws_file_contents



  $ cd ${TESTTMP}/real_repo

$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull --rebase 1> /dev/null
  From http://localhost:8001/real_repo
     aaec05d..1c4a782  master     -> origin/master

  $ git clean -ffdx 1> /dev/null

Note that ws/d/ is now present in the ws
  $ git-tree-pretty .
  .
  ├── file1
  ├── newfile1
  ├── newfile_master
  ├── sub1/
  │   └── subsub/
  │       └── newfile_1
  │           ┆  newfile_1_contents
  ├── sub2/
  │   ├── file2
  │   │   ┆  contents1
  │   └── newfile_2
  │       ┆  newfile_2_contents
  ├── sub3/
  │   └── file3
  │       ┆  contents3
  └── ws/
      ├── workspace.josh
      │   ┆  a/b = :/sub2
      │   ┆  c = :/sub1
      │   ┆  w = :/sub3
      └── ws_file
          ┆  ws_file_contents
  $ git log --graph --pretty=%s
  * try to modify ws
  * add in filter
  * mod workspace
  * add file3
  * add workspace
  * add file2
  * add file1
  *   Merge branch 'new1'
  |\  
  | * add newfile1
  * | newfile master
  |/  
  * initial

  $ cat sub1/subsub/file1
  *: No such file or directory (glob)
  [1]

  $ git checkout -q HEAD~1 1> /dev/null
  $ git clean -ffdx 1> /dev/null
  $ git-tree-pretty .
  .
  ├── file1
  ├── newfile1
  ├── newfile_master
  ├── sub1/
  │   └── subsub/
  │       └── newfile_1
  │           ┆  newfile_1_contents
  ├── sub2/
  │   ├── file2
  │   │   ┆  contents1
  │   └── newfile_2
  │       ┆  newfile_2_contents
  ├── sub3/
  │   └── file3
  │       ┆  contents3
  └── ws/
      ├── workspace.josh
      │   ┆  a/b = :/sub2
      │   ┆  c = :/sub1
      │   ┆  d = :/sub3
      └── ws_file
          ┆  ws_file_contents

  $ git checkout -q HEAD~1 1> /dev/null
  $ git clean -ffdx 1> /dev/null
  $ git-tree-pretty .
  .
  ├── file1
  ├── newfile1
  ├── newfile_master
  ├── sub1/
  │   └── subsub/
  │       └── file1
  │           ┆  contents1
  ├── sub2/
  │   └── file2
  │       ┆  contents1
  ├── sub3/
  │   └── file3
  │       ┆  contents3
  └── ws/
      └── workspace.josh
          ┆  a/b = :/sub2
          ┆  c = :/sub1
          ┆  d = :/sub3


  $ bash ${TESTDIR}/destroy_test_env.sh | sed '/^\.$/,$d'
  "real_repo.git" = [
      "::sub1/",
      "::sub1/subsub/",
      "::sub2/",
      "::sub3/",
      "::ws/",
      ":workspace=ws",
  ]
