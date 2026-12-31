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
  > # comment
  > #
  > 
  > # comment 2
  > 
  > a/b = :/sub2
  > c = :/sub1
  > EOF

  $ git add ws
  $ git commit -m "add workspace" 1> /dev/null

  $ echo content1 > file1 1> /dev/null
  $ git add .
  $ git commit -m "initial" 1> /dev/null

  $ git checkout -b new1
  Switched to a new branch 'new1'
  $ echo content > newfile1 1> /dev/null
  $ git add .
  $ git commit -m "add newfile1" 1> /dev/null

  $ git checkout master 1> /dev/null
  Switched to branch 'master'
  $ echo content > newfile_master 1> /dev/null
  $ git add .
  $ git commit -m "newfile master" 1> /dev/null

  $ git merge -q new1 --no-ff

  $ mkdir sub3
  $ echo contents3 > sub3/file3
  $ git add sub3
  $ git commit -m "add file3" 1> /dev/null

  $ mkdir -p sub1/subsub
  $ echo contents1 > sub1/subsub/file1
  $ git add .
  $ git commit -m "add file1" 1> /dev/null

  $ mkdir sub2
  $ echo contents1 > sub2/file2
  $ git add sub2
  $ git commit -m "add file2" 1> /dev/null


  $ git log --graph --pretty=%s
  * add file2
  * add file1
  * add file3
  *   Merge branch 'new1'
  |\  
  | * add newfile1
  * | newfile master
  |/  
  * initial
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
  ├── c/
  │   └── subsub/
  │       └── file1
  │           ┆  contents1
  └── workspace.josh
      ┆  # comment
      ┆  #
      ┆
      ┆  # comment 2
      ┆
      ┆  a/b = :/sub2
      ┆  c = :/sub1


  $ git log --graph --pretty=%s
  * add file2
  * add file1
  * add workspace

  $ git checkout -q HEAD~1 1> /dev/null

  $ git-tree-pretty .
  .
  ├── c/
  │   └── subsub/
  │       └── file1
  │           ┆  contents1
  └── workspace.josh
      ┆  # comment
      ┆  #
      ┆
      ┆  # comment 2
      ┆
      ┆  a/b = :/sub2
      ┆  c = :/sub1

  $ git checkout master 1> /dev/null
  Previous HEAD position was e27e2ee add file1
  Switched to branch 'master'

  $ echo newfile_1_contents > c/subsub/newfile_1
  $ echo newfile_2_contents > a/b/newfile_2

  $ git add .

  $ git commit -m "add in filter" 1> /dev/null

  $ git push 2>&1 >/dev/null | sed -e 's/[ ]*$//g'
  remote: josh-proxy: pre-receive hook
  remote: upstream: response status: 200 OK
  remote: upstream: response body:
  remote:
  remote: To http://localhost:8001/real_repo.git
  remote:    dc5f7e8..31407de  JOSH_PUSH -> master
  To http://localhost:8002/real_repo.git:workspace=ws.git
     be06ec3..b176252  master -> master

  $ cd ${TESTTMP}/real_repo

  $ git pull --rebase 1> /dev/null
  From http://localhost:8001/real_repo
     dc5f7e8..31407de  master     -> origin/master

  $ git clean -ffdx 1> /dev/null

  $ git-tree-pretty .
  .
  ├── file1
  ├── newfile1
  ├── newfile_master
  ├── sub1/
  │   └── subsub/
  │       ├── file1
  │       │   ┆  contents1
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
      └── workspace.josh
          ┆  # comment
          ┆  #
          ┆
          ┆  # comment 2
          ┆
          ┆  a/b = :/sub2
          ┆  c = :/sub1


  $ git log --graph --pretty=%s
  * add in filter
  * add file2
  * add file1
  * add file3
  *   Merge branch 'new1'
  |\  
  | * add newfile1
  * | newfile master
  |/  
  * initial
  * add workspace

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
          ┆  # comment
          ┆  #
          ┆
          ┆  # comment 2
          ┆
          ┆  a/b = :/sub2
          ┆  c = :/sub1

  $ bash ${TESTDIR}/destroy_test_env.sh | sed '/^\.$/,$d'
  "real_repo.git" = [
      "::sub1/",
      "::sub1/subsub/",
      "::sub2/",
      "::sub3/",
      "::ws/",
      ":workspace=ws",
  ]
