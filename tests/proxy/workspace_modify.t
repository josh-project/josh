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


  $ mkdir -p sub1/subsub
  $ echo contents1 > sub1/subsub/file1
  $ git add .
  $ git commit -m "add file1" 1> /dev/null

  $ mkdir sub2
  $ echo contents1 > sub2/file2
  $ git add sub2
  $ git commit -m "add file2" 1> /dev/null

  $ git sync
  * refs/heads/master -> refs/heads/master
  Pushing to http://localhost:8001/real_repo.git
  POST git-receive-pack (1463 bytes)
  updating local tracking ref 'refs/remotes/origin/master'
  

  $ cd ${TESTTMP}
$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git clone -q http://localhost:8002/real_repo.git:workspace=ws.git ws
  warning: You appear to have cloned an empty repository.
  $ cd ${TESTTMP}/ws
  $ cat > workspace.josh <<EOF
  > a/b = :/sub2
  > c = :/sub1
  > EOF

  $ git add .
  $ git commit -m "add workspace" 1> /dev/null
  $ git sync origin HEAD:refs/heads/master -o merge
  * HEAD -> refs/heads/master
  From http://localhost:8002/real_repo.git:workspace=ws
   * branch            96f445555f411f69d5615f79c96e554dc5294f28 -> FETCH_HEAD
  HEAD is now at 96f4455 Merge from :workspace=ws
  Pushing to http://localhost:8002/real_repo.git:workspace=ws.git
  POST git-receive-pack (445 bytes)
  remote: josh-proxy: pre-receive hook        
  remote: upstream: response status: 200 OK        
  remote: upstream: response body:        
  remote: 
  remote: To http://localhost:8001/real_repo.git        
  remote:    5d605ce..cc5b328  JOSH_PUSH -> master        
  remote: REWRITE(1b46698f32d1d1db1eaeb34f8c9037778d65f3a9 -> 96f445555f411f69d5615f79c96e554dc5294f28)        
  updating local tracking ref 'refs/remotes/origin/master'
  

$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull --rebase
  From http://localhost:8002/real_repo.git:workspace=ws
     1b46698..96f4455  master     -> origin/master
  Already up to date.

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
      ┆  a/b = :/sub2
      ┆  c = :/sub1

  $ git log --graph --pretty="%s - %an <%ae>"
  *   Merge from :workspace=ws - JOSH <josh@josh-project.dev>
  |\  
  | * add file2 - Josh <josh@example.com>
  | * add file1 - Josh <josh@example.com>
  * add workspace - Josh <josh@example.com>

  $ cd ${TESTTMP}/real_repo
  $ git pull --rebase
  From http://localhost:8001/real_repo
     5d605ce..cc5b328  master     -> origin/master
  Updating 5d605ce..cc5b328
  Fast-forward
   ws/workspace.josh | 2 ++
   1 file changed, 2 insertions(+)
   create mode 100644 ws/workspace.josh

  $ git log --graph --pretty=%s
  *   Merge from :workspace=ws
  |\  
  | * add workspace
  * add file2
  * add file1
  *   Merge branch 'new1'
  |\  
  | * add newfile1
  * | newfile master
  |/  
  * initial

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
  *   Merge from :workspace=ws
  |\  
  | * add workspace
  * add file2
  * add file1
  *   Merge branch 'new1'
  |\  
  | * add newfile1
  * | newfile master
  |/  
  * initial


  $ git sync
    refs/heads/master -> refs/heads/master
  Pushing to http://localhost:8001/real_repo.git
  POST git-receive-pack (794 bytes)
  updating local tracking ref 'refs/remotes/origin/master'
  

  $ cd ${TESTTMP}/ws
$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull --rebase
  From http://localhost:8002/real_repo.git:workspace=ws
     96f4455..f6e4439  master     -> origin/master
  Updating 96f4455..f6e4439
  Fast-forward
   d/file3        | 1 +
   workspace.josh | 1 +
   2 files changed, 2 insertions(+)
   create mode 100644 d/file3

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
  *   Merge from :workspace=ws
  |\  
  | * add file2
  | * add file1
  * add workspace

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
  └── workspace.josh
      ┆  a/b = :/sub2
      ┆  c = :/sub1


  $ echo newfile_1_contents > c/subsub/newfile_1
  $ git rm c/subsub/file1
  rm 'c/subsub/file1'
  $ echo newfile_2_contents > a/b/newfile_2
  $ echo ws_file_contents > ws_file

  $ git add .

  $ git commit -m "add in filter" 1> /dev/null

  $ git sync
    refs/heads/master -> refs/heads/master
  Pushing to http://localhost:8002/real_repo.git:workspace=ws.git
  POST git-receive-pack (815 bytes)
  remote: josh-proxy: pre-receive hook        
  remote: upstream: response status: 200 OK        
  remote: upstream: response body:        
  remote: 
  remote: To http://localhost:8001/real_repo.git        
  remote:    465bf39..81438d9  JOSH_PUSH -> master        
  updating local tracking ref 'refs/remotes/origin/master'
  

  $ cat > workspace.josh <<EOF
  > a/b = :/sub2
  > c = :/sub1
  > w = :/sub3
  > EOF

  $ git mv d w
  $ git add .
  $ git commit -m "try to modify ws" 1> /dev/null

  $ git sync
    refs/heads/master -> refs/heads/master
  Pushing to http://localhost:8002/real_repo.git:workspace=ws.git
  POST git-receive-pack (469 bytes)
  remote: josh-proxy: pre-receive hook        
  remote: upstream: response status: 200 OK        
  remote: upstream: response body:        
  remote: 
  remote: To http://localhost:8001/real_repo.git        
  remote:    81438d9..54db133  JOSH_PUSH -> master        
  updating local tracking ref 'refs/remotes/origin/master'
  

$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull --rebase
  Already up to date.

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


  $ git log --graph --pretty=%s
  * try to modify ws
  * add in filter
  *   mod workspace
  |\  
  | * add file3
  *   Merge from :workspace=ws
  |\  
  | * add file2
  | * add file1
  * add workspace


  $ cd ${TESTTMP}/real_repo

$ curl -s http://localhost:8002/flush
Flushed credential cache
  $ git pull --rebase
  From http://localhost:8001/real_repo
     465bf39..54db133  master     -> origin/master
  Updating 465bf39..54db133
  Fast-forward
   sub1/subsub/file1     | 1 -
   sub1/subsub/newfile_1 | 1 +
   sub2/newfile_2        | 1 +
   ws/workspace.josh     | 2 +-
   ws/ws_file            | 1 +
   5 files changed, 4 insertions(+), 2 deletions(-)
   delete mode 100644 sub1/subsub/file1
   create mode 100644 sub1/subsub/newfile_1
   create mode 100644 sub2/newfile_2
   create mode 100644 ws/ws_file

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
  *   Merge from :workspace=ws
  |\  
  | * add workspace
  * add file2
  * add file1
  *   Merge branch 'new1'
  |\  
  | * add newfile1
  * | newfile master
  |/  
  * initial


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

  $ git checkout HEAD~1 1> /dev/null
  Previous HEAD position was 81438d9 add in filter
  HEAD is now at 465bf39 mod workspace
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
