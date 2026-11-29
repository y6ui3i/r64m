# Images known to run

What "known to run" means here ([0020](adr/0020-what-done-means.md)): a session of
commands was run in the image on a real x86-64 machine and what it printed was kept;
r64m is given the same commands in the same image, by its digest, and must print the
same and end with the same code, three ways: by the interpreter, by the JIT, and by
the JIT with every block checked against the interpreter. The sessions are in
`tests/container/`, and CI runs them on arm64 on every change ([ci.md](ci.md)).

An image is on the list for what its session does, not for everything it can do. If
yours is not here, or does something these sessions do not, try it and
[say what happened](https://github.com/y6ui3i/r64m/discussions).

Last brought up to date: 2026-11-29 (R097).

## On the list

| image | what is in it | the session | cases |
|---|---|---|---|
| `alpine:3.22.8` with GCC 14.2 (built: `tools/images/gcc`) | BusyBox, the shell, GCC, musl | BusyBox's tools; the shell with files, processes and pipes; programs compiled, linked and archived by GCC; five programs of threads and `fork` | 60 |
| `debian:bookworm-slim` with GCC (built: `tools/images/glibc`) | glibc | the same programs of threads and `fork` | 5 |
| `python:3.13-slim` | Python 3.13 (on Debian: glibc) | arithmetic and text; threads, a pool, a lock; a child process; sockets, an HTTP server and its client, `epoll`, `asyncio`, `ssl` | 27 |
| `python:3.13-slim` with nginx, FastAPI and uvicorn (built: `tools/images/goal`) | nginx 1.26, FastAPI | nginx takes requests over TLS and passes them to FastAPI | 1 |
| `redis:alpine` | Redis 8 | the server started, values stored and read, shut down | 1 |
| `nginx:alpine` | nginx | started as a daemon, its first page fetched, a page that is not there, told to quit | 1 |
| `memcached:alpine` | memcached | started as a daemon; a value stored and read, a number added to, a value deleted | 1 |
| `node:22-alpine` | Node.js 22 (V8, which compiles as it runs) | arithmetic, JSON, floats and a big number; an HTTP server and its client; four worker threads | 3 |
| `eclipse-temurin:21-jre-alpine` | a JVM (HotSpot, which compiles as it runs) | its version; `keytool` making an RSA key and listing the store | 2 |
| `golang:1.23-alpine` | Go 1.23 (its own runtime, no libc) | a program compiled, linked and run: goroutines, a channel, a hash, a float | 2 |
| `postgres:17-alpine` | PostgreSQL 17 (processes that share memory) | `initdb`, the server started, a table made, filled and summed, stopped | 1 |
| `perl:5.40-slim` | Perl 5.40 | regular expressions, big integers, digests, a sort, `fork` and pipes, an alarm, files; `/proc/self/maps`; the auxiliary vector | 11 |
| `httpd:2.4` | Apache httpd 2.4 (the event MPM) | the server started, 300 requests four at a time, stopped | 3 |
| `haproxy:3.1` | HAProxy 3.1 | a configuration checked, the daemon started, requests answered, ended | 2 |
| `ruby:3.4-slim` | Ruby 3.4 with YJIT (its own compiler) | the language, digests, JSON; with YJIT: recursion, sorting, threads, `fork` | 5 |
| `php:8.4-cli` | PHP 8.4 with its JIT (opcache's tracing compiler) | the language, digests, JSON; with the JIT: recursion, sorting, floats; a child process | 4 |
| `rabbitmq:4` | Erlang 29 with BeamAsm (its own compiler), on Ubuntu 26.04 | Erlang: big integers, a sort, maps, binaries, two thousand processes; the image's coreutils (the ones written in Rust) | 4 |

Each image's digest is in `SUITES` in `xtask/src/main.rs`. Run them yourself with
`cargo xtask container` ([ci.md](ci.md)).

## Runs, and not on the list yet

| image | what was seen | why it is not on the list |
|---|---|---|
| `mariadb:11` (11.8) | by the JIT: a data directory made, the server started, a table of two thousand rows asked, shut down, line for line as the real machine, in 6 seconds | one run in 177 did not end, and what it waited for was not caught (R096); and by the interpreter the session takes 15 minutes, too long for a case run three ways (R094) |
| `rabbitmq:4`, the server itself | by the JIT: started, a vhost and a user added and listed, stopped, as the real machine, in 19 seconds (one run) | too long by the interpreter for a case (R097) |

## Does not run

| image | why |
|---|---|
| `mongo:7`, `mongod` | it uses AVX without asking whether the processor has it. r64m is x86-64-v1 (no AVX, and CPUID says so); it stops at the first such instruction. `mongosh` runs. (R097) |

Anything that needs more than x86-64-v1 (SSE3 and later) is in this group until the
roadmap's third stage ([roadmap.md](roadmap.md)). A program that asks CPUID first, as
most do, takes its plain path and runs.
