A failing final repack is logged but does not prevent clean shutdown.

  $ EXTRA_OPTS="--gc --no-background" . ${TESTDIR}/setup_test_env.sh
  $ cd ${TESTTMP}

Remove the mirror repository so that the final repack fails:

  $ rm -rf remote/scratch/mirror

  $ kill -2 $(cat proxy_pid)
  $ wait $(cat proxy_pid); echo "exit: $?"
  exit: 0
  $ grep -c "shutdown repack failed" josh-proxy.out
  1
