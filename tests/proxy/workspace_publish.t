  $ . ${TESTDIR}/setup_test_env.sh
  $ cd ${TESTTMP}


  $ git clone -q http://localhost:8001/real_repo.git
  warning: You appear to have cloned an empty repository.

  $ cd real_repo

  $ git status
  On branch master
  
  No commits yet
  
  nothing to commit (create/copy files and use "git add" to track)

  $ git checkout -b master
  Switched to a new branch 'master'

  $ mkdir ws
  $ cat > ws/workspace.josh <<EOF
  > a/b = :/sub2
  > EOF

  $ git add ws
  $ git commit -m "add workspace" 1> /dev/null

  $ mkdir sub2
  $ echo contents1 > sub2/file2
  $ git add sub2
  $ git commit -m "add file2" 1> /dev/null

  $ git log --graph --pretty=%s
  * add file2
  * add workspace


  $ git push
  To http://localhost:8001/real_repo.git
   * [new branch]      master -> master

  $ cd ${TESTTMP}

  $ git clone -q http://localhost:8002/real_repo.git:workspace=ws.git ws
  $ cd ws
  $ git-tree-pretty .
  .
  ├── a/
  │   └── b/
  │       └── file2
  │           ┆  contents1
  └── workspace.josh
      ┆  a/b = :/sub2

  $ git log --graph --pretty=%s
  * add file2
  * add workspace

  $ git checkout master 1> /dev/null
  Already on 'master'

  $ mkdir -p c/subsub
  $ echo newfile_1_contents > c/subsub/newfile_1
  $ echo newfile_2_contents > a/b/newfile_2

  $ git add .

  $ git commit -m "add in filter" 1> /dev/null

  $ cat > workspace.josh <<EOF
  > a/b = :/sub2
  > c = :/sub1
  > EOF

  $ git add .
  $ git commit -m "publish" 1> /dev/null

  $ git push 2> /dev/null

  $ cd ${TESTTMP}/real_repo

  $ git pull --rebase 1> /dev/null
  From http://localhost:8001/real_repo
     7ac8997..0c41de6  master     -> origin/master

  $ git clean -ffdx 1> /dev/null

  $ git-tree-pretty .
  .
  ├── sub1/
  │   └── subsub/
  │       └── newfile_1
  │           ┆  newfile_1_contents
  ├── sub2/
  │   ├── file2
  │   │   ┆  contents1
  │   └── newfile_2
  │       ┆  newfile_2_contents
  └── ws/
      └── workspace.josh
          ┆  a/b = :/sub2
          ┆  c = :/sub1
  $ git log --graph --pretty=%s
  * publish
  * add in filter
  * add file2
  * add workspace

  $ git-tree-pretty HEAD~1
  .
  ├── sub2/
  │   ├── file2
  │   │   ┆  contents1
  │   └── newfile_2
  │       ┆  newfile_2_contents
  └── ws/
      ├── c/
      │   └── subsub/
      │       └── newfile_1
      │           ┆  newfile_1_contents
      └── workspace.josh
          ┆  a/b = :/sub2

  $ bash ${TESTDIR}/destroy_test_env.sh | sed '/^\.$/,$d'
  "real_repo.git" = [
      "::sub2/",
      "::ws/",
      ":workspace=ws",
  ]
