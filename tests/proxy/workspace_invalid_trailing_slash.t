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


  $ echo content1 > file1 1> /dev/null
  $ git add .
  $ git commit -m "initial" 1> /dev/null


  $ mkdir -p sub1/subsub1
  $ echo contents1 > sub1/subsub1/file1
  $ git add .
  $ git commit -m "add subsub1" 1> /dev/null

  $ mkdir -p sub1/subsub2
  $ echo contents1 > sub1/subsub2/file1
  $ git add .
  $ git commit -m "add subsub2" 1> /dev/null

  $ git push
  To http://localhost:8001/real_repo.git
   * [new branch]      master -> master

  $ cd ${TESTTMP}
$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git clone -q http://localhost:8002/real_repo.git:workspace=ws.git ws
  warning: You appear to have cloned an empty repository.
  $ cd ${TESTTMP}/ws
  $ cat > workspace.josh <<EOF
  > a/subsub1 = :/sub1/subsub1
  > a/subsub2 = :/sub1/subsub2
  > EOF

  $ git add .
  $ git commit -m "add workspace" 1> /dev/null
  $ git push origin HEAD:refs/heads/master -o merge 2>&1 >/dev/null | sed -e 's/[ ]*$//g'
  remote: josh-proxy: pre-receive hook
  remote: upstream: response status: 200 OK
  remote: upstream: response body:
  remote:
  remote: To http://localhost:8001/real_repo.git
  remote:    81c59c0..08f2352  JOSH_PUSH -> master
  remote: REWRITE(85ee20960c56619305e098b301d8253888b6ce5b -> 526df0a1280f4bb65270ba1a3c18dee539f02e64)
  To http://localhost:8002/real_repo.git:workspace=ws.git
   * [new branch]      HEAD -> master

$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull -q --rebase

  $ git log --graph --pretty=%s
  *   Merge from :workspace=ws
  |\  
  | * add subsub2
  | * add subsub1
  * add workspace

  $ git-tree-pretty .
  .
  ├── a/
  │   ├── subsub1/
  │   │   └── file1
  │   │       ┆  contents1
  │   └── subsub2/
  │       └── file1
  │           ┆  contents1
  └── workspace.josh
      ┆  a/subsub1 = :/sub1/subsub1
      ┆  a/subsub2 = :/sub1/subsub2

  $ cd ${TESTTMP}/real_repo
  $ git pull --rebase
  From http://localhost:8001/real_repo
     81c59c0..08f2352  master     -> origin/master
  Updating 81c59c0..08f2352
  Fast-forward
   ws/workspace.josh | 2 ++
   1 file changed, 2 insertions(+)
   create mode 100644 ws/workspace.josh

  $ git log --graph --pretty=%s
  *   Merge from :workspace=ws
  |\  
  | * add workspace
  * add subsub2
  * add subsub1
  * initial

  $ cd ${TESTTMP}/ws
  $ cat > workspace.josh <<EOF
  > a/ = :/sub1
  > EOF

  $ git add workspace.josh
  $ git commit -m "mod workspace" 1> /dev/null

  $ git log --graph --pretty=%s
  * mod workspace
  *   Merge from :workspace=ws
  |\  
  | * add subsub2
  | * add subsub1
  * add workspace


  $ git push 2>&1 >/dev/null | sed -e 's/[ ]*$//g'
  remote: josh-proxy: pre-receive hook
  remote: upstream: response status: 500 Internal Server Error
  remote: upstream: response body:
  remote:
  remote:
  remote: Can't apply "mod workspace" (2cc200a4df45d549ccfe751a88a410802a95eee7)
  remote: Invalid workspace:
  remote: ----
  remote:  --> 1:1
  remote:   |
  remote: 1 | a/ = :/sub1
  remote:   | ^---
  remote:   |
  remote:   = expected workspace_file
  remote:
  remote: a/ = :/sub1
  remote:
  remote: ----
  remote: error: hook declined to update refs/heads/master
  To http://localhost:8002/real_repo.git:workspace=ws.git
   ! [remote rejected] master -> master (hook declined)
  error: failed to push some refs to 'http://localhost:8002/real_repo.git:workspace=ws.git'


  $ cd ${TESTTMP}/ws
$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull --rebase
  Current branch master is up to date.

  $ git-tree-pretty .
  .
  ├── a/
  │   ├── subsub1/
  │   │   └── file1
  │   │       ┆  contents1
  │   └── subsub2/
  │       └── file1
  │           ┆  contents1
  └── workspace.josh
      ┆  a/ = :/sub1

  $ git log --graph --pretty=%s
  * mod workspace
  *   Merge from :workspace=ws
  |\  
  | * add subsub2
  | * add subsub1
  * add workspace

  $ bash ${TESTDIR}/destroy_test_env.sh | sed '/^\.$/,$d'
  "real_repo.git" = [
      "::sub1/",
      "::sub1/subsub1/",
      "::sub1/subsub2/",
      "::ws/",
      ":workspace=ws",
  ]
