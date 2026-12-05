With --gc --no-background the proxy runs no periodic maintenance, but repacks are still
requested after fetches and once more, unthrottled, during shutdown.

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

The fetch requested a repack, which the housekeeping actor runs asynchronously:

  $ for _ in $(seq 50); do
  >   [ "$(grep -c 'INFO housekeeping_repack_if_needed' josh-proxy.out)" -ge 1 ] && break
  >   sleep 0.1
  > done
  $ grep -c 'INFO housekeeping_repack_if_needed' josh-proxy.out
  1

No periodic maintenance has run:

  $ grep -c housekeeping_run josh-proxy.out || true
  0

On SIGINT the proxy runs one final repack (even though the request throttle
interval has not passed yet), drains connections and exits cleanly:

  $ kill -2 $(cat proxy_pid)
  $ wait $(cat proxy_pid); echo "exit: $?"
  exit: 0
  $ grep -c 'INFO housekeeping_repack_if_needed' josh-proxy.out
  2
  $ grep -c housekeeping_run josh-proxy.out || true
  0
