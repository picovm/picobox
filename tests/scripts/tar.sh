#!/bin/sh
# Owners and modes go through tar and back; touch -d sets a time; a file
# in a missing directory fails.
set -e
cd /tmp
mkdir d
touch d/x
chown 7:8 d/x
chmod 640 d/x
stat -c "%u:%g %a" d/x
tar -cf t.tar d
rm -r d
tar -xf t.tar
stat -c "%u:%g %a" d/x
touch -d "2020-01-02 03:04:05" d/x
date -r d/x +%F
touch nosuch/f 2>/dev/null || echo $?
