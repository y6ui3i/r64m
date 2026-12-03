#!/bin/sh
# CPython 3.13.9 from its source, and its own tests in four processes with the
# resources that need no network; the summary of which tests passed, failed,
# were skipped or wanted a resource, by name.
exec 2>&1
cd /tmp && tar xzf /s/Python-3.13.9.tgz && cd Python-3.13.9 || exit 90
./configure > configure.log 2>&1 || { tail -20 configure.log; exit 91; }
make -j4 > make.log 2>&1 || { tail -30 make.log; exit 92; }
grep -A20 "The necessary bits to build these optional modules were not found" make.log | head -12
start=$(date +%s)
timeout ${PY_LIMIT:-10800} ./python -m test -j4 -u all,-network,-urlfetch,-largefile,-cpu --timeout 1800 > test.log 2>&1
echo "tests: ? $?"
end=$(date +%s)
# The summary: from regrtest's first line of counts to the end, without times,
# and without its count of test cases, which hangs on the host's kernel too (the
# protocols it has: R173).
awk '/^== Tests result|^[0-9]+ tests? (OK|failed|skipped|altered)|^All [0-9]+ tests OK/{p=1} p' test.log | grep -v -E "^Total duration|^Total test files|^Total tests|^Result:|^== Tests result" | sed -E 's/ +$//'
echo "seconds: $((end - start))" > /tmp/seconds
cp test.log /tmp/test.log
