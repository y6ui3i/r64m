# Suites of real software

Each directory holds a script that builds a piece of real software from its
source and runs its own tests, and what the real machine (hal, an Ivy Bridge)
printed when it ran the script, three times alike in each image. r64m is to
print the same. The sources are not kept here: fetch each by its URL and check
its SHA-256, and give the directory they are in to the container as `/s`, with
the script.

| suite | source | SHA-256 | images | ledger |
|---|---|---|---|---|
| `lua` | https://www.lua.org/ftp/lua-5.4.7.tar.gz and https://www.lua.org/tests/lua-5.4.7-tests.tar.gz | 9fbf5e28ef86c69858f6d3d34eccc32e911c1a28b4120ff3e84aaa70cfbf1e30, 8a4898ffe4c7613c8009327a0722db7a41ef861d526c77c5b46114e59ebf811e | `r64m-test-gcc` (Alpine), `r64m-test-glibc` (Debian) | R170 |
| `zlib` | https://zlib.net/fossils/zlib-1.3.1.tar.gz, and Lua's tar above as the data | 9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23 | both, the same answer | R171 |
| `sqlite` | https://www.sqlite.org/2025/sqlite-src-3500400.zip, unzipped and tarred again as `sqlite-src-3500400.tar.gz` | b7b4dc060f36053902fb65b344bbbed592e64b2291a26ac06fe77eec097850e9 (the zip) | `r64m-suites` (`tools/images/suites`) | R172 |
| `python` | https://www.python.org/ftp/python/3.13.9/Python-3.13.9.tgz | c4c066af19c98fb7835d473bebd7e23be84f6e9874d47db9e39a68ee5d0ce35c | `r64m-suites` | R173 |

How each is run, the same on hal and under r64m:

```sh
# hal (the real machine)
docker run --rm -v DIR:/s:ro IMAGE sh /s/run.sh
# under r64m by the JIT (the stage holds r64m built for arm64 Linux)
docker run --rm --platform linux/amd64 -v STAGE:/r:ro -v DIR:/s:ro --entrypoint /r/r64m IMAGE /bin/sh /s/run.sh
```

SQLite's and Python's are run as a user that is not root (`--user 1000:1000`, or the tests of
what may not be written fail on both), and with hal's Docker's limit of
descriptors (`--ulimit nofile=1024:524288`: with more, a test of running out of
them is not reached).

Python's answer is its summary: what was built and what was not, and which
tests passed, failed, were skipped or wanted a resource, by name; the time the
tests took is left in the container's `/tmp/seconds`, not printed. Its
suite runs in four processes for some minutes on hal and longer under r64m: the
limit in the script is three hours (`PY_LIMIT`).
