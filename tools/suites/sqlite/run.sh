#!/bin/sh
# SQLite 3.50.4 from its source: testfixture and the shell, then its test runner
# with the set veryquick in four jobs; what it said of each test file (from the
# runner's own database), and its count of errors. Run as a user that is not
# root (docker --user), for the tests of what may not be written.
exec 2>&1
cd /tmp && tar xzf /s/sqlite-src-3500400.tar.gz && mkdir bld && cd bld || exit 90
../sqlite-src-3500400/configure --with-tcl=/usr/lib/tcl8.6 > configure.log 2>&1 || { tail -20 configure.log; exit 91; }
make -j4 testfixture sqlite3 > make.log 2>&1 || { tail -30 make.log; exit 92; }
start=$(date +%s)
timeout ${SQLITE_LIMIT:-5400} ./testfixture ../sqlite-src-3500400/test/testrunner.tcl veryquick --jobs 4 > run.log 2>&1
echo "runner: ? $?"
end=$(date +%s)
grep -E "errors out of" run.log | sed -E 's/ in [0-9:]+ on .*//'
grep -E "^FAILED" run.log | sed -E 's/ +$//' | sort
./sqlite3 testrunner.db "SELECT displaytype, displayname, state, ntest, nerr FROM jobs ORDER BY displayname, displaytype"
echo "seconds: $((end - start))" > /tmp/seconds
