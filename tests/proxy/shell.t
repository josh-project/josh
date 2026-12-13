  $ . ${TESTDIR}/setup_test_env.sh
  $ disown -a
  $ kill -9 $(cat ${TESTTMP}/proxy_pid)
  $ josh-proxy --help
  Usage: josh-proxy [OPTIONS] --remote <REMOTE> --local <LOCAL>
  
  Options:
        --remote <REMOTE>
            
        --local <LOCAL>
            
        --poll <poll>
            
        --gc
            Run hourly mirror git gc during maintenance
        --require-auth
            
        --no-background
            Disable polling and periodic maintenance; without --gc, fail flushes at the hard limit
        --packflow-soft-packs <PACKFLOW_SOFT_PACKS>
            Compact an overlay whenever its logical pack count reaches this soft limit (positive and below hard) [default: 32]
        --packflow-hard-packs <PACKFLOW_HARD_PACKS>
            Hold new client pack production at this physical pack pressure (must exceed the soft limit) [default: 128]
        --packflow-memory-high-mib <PACKFLOW_MEMORY_HIGH_MIB>
            Hold new cache-miss filtering work when retained MemOdb bytes reach this many MiB [default: 1024]
        --packflow-admission-timeout-ms <PACKFLOW_ADMISSION_TIMEOUT_MS>
            Maximum milliseconds a producer waits for packflow admission before failing explicitly [default: 60000]
        --packflow-retry-base-ms <PACKFLOW_RETRY_BASE_MS>
            Base delay in milliseconds for exponential compaction retries (minimum 1) [default: 1000]
    -n <N>
            DEPRECATED - no effect!
        --port <PORT>
            [default: 8000]
    -c, --cache-duration <CACHE_DURATION>
            Duration between forced cache refresh [default: 0]
        --filter-prefix <FILTER_PREFIX>
            Filter to be prefixed to all queries of this instance
        --http-retry <HTTP_RETRY>
            Number of retries for HTTP server errors [default: 3]
    -h, --help
            Print help
    -V, --version
            Print version

  $ josh-proxy --port=8002 --local=../../tmp --remote=http://localhost:8001 > proxy.out 2>&1 &
  $ disown
  $ sleep 1
  $ kill -9 $!
  $ grep "init mirror repo" proxy.out
  * DEBUG josh_proxy::service: init mirror repo: "*/shell.t/../../tmp/mirror" (glob)
  $ rm -Rf ../../tmp
