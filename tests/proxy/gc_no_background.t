With --gc --no-background the proxy runs no periodic maintenance and shuts down cleanly.

  $ EXTRA_OPTS="--gc --no-background" . ${TESTDIR}/setup_test_env.sh
  $ cd ${TESTTMP}

  $ git clone -q http://localhost:8001/real_repo.git
  warning: You appear to have cloned an empty repository.

  $ cd real_repo
  $ mkdir sub1
  $ echo contents1 > sub1/file1
  $ git add sub1
  $ git commit -qm "add file1"
  $ git push -q origin master

  $ cd ${TESTTMP}
  $ git clone -q http://localhost:8002/real_repo.git cloned
  $ ls cloned/sub1
  file1

  $ grep -c housekeeping_run josh-proxy.out || true
  0

  $ kill -2 $(cat proxy_pid)
  $ wait $(cat proxy_pid); echo "exit: $?"
  exit: 0
  $ grep -c housekeeping_run josh-proxy.out || true
  0
