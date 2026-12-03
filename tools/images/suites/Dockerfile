# The image the suites of real software are built and run in (R172): the same
# Debian 12 as tools/images/glibc, with what their builds and test runners ask
# besides the C compiler: make, Tcl's headers (SQLite's tests are Tcl), unzip,
# and the headers CPython's modules are built against (R173).
# Built once and loaded on the real machine too, so that both run the same image.
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update -q && apt-get install -y -q --no-install-recommends gcc libc6-dev make tcl-dev unzip pkg-config libssl-dev zlib1g-dev libffi-dev libbz2-dev liblzma-dev libsqlite3-dev && rm -rf /var/lib/apt/lists/*
CMD ["/bin/sh"]
