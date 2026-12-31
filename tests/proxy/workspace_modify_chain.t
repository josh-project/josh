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
 
 
  $ echo content1 > root_file1 1> /dev/null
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
 
  $ mkdir ws
  $ cat > ws/workspace.josh <<EOF
  > pre/a/b = :/sub2
  > pre/c = :/sub1
  > EOF
 
  $ git add ws
  $ git commit -m "add workspace" 1> /dev/null
 
  $ mkdir sub3
  $ echo contents3 > sub3/file3
  $ git add sub3
  $ git commit -m "add file3" 1> /dev/null
 
  $ cat > ws/workspace.josh <<EOF
  > pre/a/b = :/sub2
  > pre/c = :/sub1
  > pre/d = :/sub3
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
 
  $ git clone -q http://localhost:8002/real_repo.git:workspace=ws:/pre.git ws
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
  └── d/
      └── file3
          ┆  contents3
 
  $ git log --graph --pretty=%s
  *   mod workspace
  |\  
  | * add file3
  * add file2
  * add file1
 
  $ git checkout -q HEAD~1 1> /dev/null
  $ git-tree-pretty .
  .
  ├── a/
  │   └── b/
  │       └── file2
  │           ┆  contents1
  └── c/
      └── subsub/
          └── file1
              ┆  contents1
 
  $ git checkout HEAD~1 1> /dev/null
  Previous HEAD position was 2a03ad0 add file2
  HEAD is now at 02668d7 add file1
  $ git-tree-pretty .
  .
  └── c/
      └── subsub/
          └── file1
              ┆  contents1
 
  $ git checkout master 1> /dev/null
  Previous HEAD position was 02668d7 add file1
  Switched to branch 'master'
 
  $ echo newfile_1_contents > c/subsub/newfile_1
  $ git rm c/subsub/file1
  rm 'c/subsub/file1'
  $ echo newfile_2_contents > a/b/newfile_2
  $ echo ws_file_contents > ws_file
 
  $ git add .
 
  $ git commit -m "add in filter" 1> /dev/null
 
  $ git push 2> /dev/null
 
  $ cd ${TESTTMP}/real_repo
 
  $ git pull --rebase 1> /dev/null
  From http://localhost:8001/real_repo
     2b7018e..c012f7a  master     -> origin/master
 
  $ git clean -ffdx 1> /dev/null
 
  $ git-tree-pretty .
  .
  ├── newfile1
  ├── newfile_master
  ├── root_file1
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
      ├── pre/
      │   └── ws_file
      │       ┆  ws_file_contents
      └── workspace.josh
          ┆  pre/a/b = :/sub2
          ┆  pre/c = :/sub1
          ┆  pre/d = :/sub3
  $ git log --graph --pretty=%s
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
 
 
  $ git checkout -q HEAD~1 1> /dev/null
  $ git clean -ffdx 1> /dev/null
  $ git-tree-pretty .
  .
  ├── newfile1
  ├── newfile_master
  ├── root_file1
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
          ┆  pre/a/b = :/sub2
          ┆  pre/c = :/sub1
          ┆  pre/d = :/sub3
 
  $ git checkout HEAD~1 1> /dev/null
  Previous HEAD position was 2b7018e mod workspace
  HEAD is now at d038198 add file3
  $ git clean -ffdx 1> /dev/null
  $ git-tree-pretty .
  .
  ├── newfile1
  ├── newfile_master
  ├── root_file1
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
          ┆  pre/a/b = :/sub2
          ┆  pre/c = :/sub1
 
 
  $ bash ${TESTDIR}/destroy_test_env.sh | sed '/^\.$/,$d'
  "real_repo.git" = [
      "::sub1/",
      "::sub1/subsub/",
      "::sub2/",
      "::sub3/",
      "::ws/",
      ":workspace=ws",
      ":workspace=ws:/pre",
  ]
