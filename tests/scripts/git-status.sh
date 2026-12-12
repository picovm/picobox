#!/bin/sh
# A change of the same size after a commit shows: git sees it in the
# file's times.
set -e
cd /tmp
git init -q r
cd r
echo aaaa > f
git add f
git -c user.name=n -c user.email=e commit -qm one
sleep 2
git status --short
echo bbbb > f
git status --short
