#!/usr/bin/env python3
# A file's mode and owner set through its descriptor.
import os

f = open('/tmp/x', 'w')
os.fchmod(f.fileno(), 0o600)
os.fchown(f.fileno(), 5, -1)
s = os.stat('/tmp/x')
print(oct(s.st_mode & 0o777), s.st_uid, s.st_gid)
