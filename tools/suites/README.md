# Suites of real software

Each directory holds a script that builds a piece of real software from its
source and runs its own tests, and what the real machine (hal, an Ivy Bridge)
printed when it ran the script, three times alike in each image (`hal-IMAGE.txt`).
r64m is to print the same. The sources are not kept here.

One command does it all:

```sh
cargo xtask suites [SUITE ...]                # under r64m here, held to hal's answers
cargo xtask suites --hal [SUITE ...]          # on hal three times, held to the same
cargo xtask suites --hal --take [SUITE ...]   # on hal three times, made the answers
```

It fetches each source by its URL into `target/suites/sources` (once) and takes it
only if its SHA-256 is the one in `xtask/src/suites.rs`. A container is given the
sources as `/s` and the suite's folder here as `/t`, and runs `sh /t/run.sh`; what
the script prints on its standard output is the answer, kept in
`target/suites/out`. Under r64m it is r64m built for arm64 Linux, by the JIT, in
the image here; on hal (an ssh name: `R64M_HAL` says another) the image there, by
the same name but for Alpine's, which is `e136-gcc` on hal. Where an image here is
not hal's layer for layer, the command says so: the answer was taken in hal's.
Each run has a limit (an hour or more, the longest four hours for Python under
r64m; on hal a quarter of it), past which its container is ended and the suite
fails.

| suite | source | images | ledger |
|---|---|---|---|
| `lua` | https://www.lua.org/ftp/lua-5.4.7.tar.gz and https://www.lua.org/tests/lua-5.4.7-tests.tar.gz | `r64m-test-gcc` (Alpine), `r64m-test-glibc` (Debian) | R170 |
| `zlib` | https://zlib.net/fossils/zlib-1.3.1.tar.gz, and Lua's tar above as the data | both, the same answer | R171 |
| `sqlite` | https://www.sqlite.org/2025/sqlite-src-3500400.zip | `r64m-suites` (`tools/images/suites`) | R172 |
| `python` | https://www.python.org/ftp/python/3.13.9/Python-3.13.9.tgz | `r64m-suites` | R173 |

SQLite's and Python's are run as a user that is not root (`--user 1000:1000`, or
the tests of what may not be written fail on both), and with hal's Docker's limit
of descriptors (`--ulimit nofile=1024:524288`: with more, a test of running out
of them is not reached).

Python's answer is its summary: what was built and what was not, and which test
files passed, failed, were skipped or wanted a resource, by name. Not its count of
test cases, which hangs on the host's kernel too (the Mac's Docker has no
UDP-Lite, ISO-TP or J1939, and their tests fail there whatever runs them: R173).
The time the tests took is left in the container's `/tmp/seconds`.
