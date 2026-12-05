# The image a debugger is tried in: Debian 12 with its C compiler, gdb and strace,
# so that what a real debugger and a real strace do with a program under r64m is
# held to what they do on the real machine (R186).
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update -q && apt-get install -y -q --no-install-recommends gcc libc6-dev gdb strace && rm -rf /var/lib/apt/lists/*
CMD ["/bin/sh"]
