#!/bin/bash
# R198 on the Graviton (c7g.large): everything in turn; each part to its own file;
# ~/done-r198 at the end. ~/bin holds r64m and xtask built for Linux from main.
cd ~
docker run --privileged --rm tonistiigi/binfmt:qemu-v9.2.2 --install amd64 > r198-setup.log 2>&1
head -3 /proc/sys/fs/binfmt_misc/qemu-x86_64 >> r198-setup.log
docker run --rm --platform linux/amd64 alpine:3.22.8 uname -m >> r198-setup.log 2>&1
cd ~/bin && R64M_ROOT=~/r64m ./xtask-r198 bench --this ./r64m-r198 --against qemu,native compile hello start sha256 aes > ~/r198-bench.log 2> ~/r198-bench.err; cd ~
bash tls.sh > r198-tls.log 2>&1
cd ~/bin && R64M_ROOT=~/r64m ./xtask-r198 bench --this ./r64m-r198 --against qemu,native build > ~/r198-build.log 2> ~/r198-build.err; cd ~
touch ~/done-r198
