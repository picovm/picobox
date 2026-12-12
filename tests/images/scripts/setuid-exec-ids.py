# A set-user-ID program runs as its file's owner (sudo checks its
# effective uid is root), and the aux vector's ids are the process's after
# exec, AT_SECURE saying a set-user-ID program's effective uid isn't its
# real one (glibc's secure mode): as a user (runuser's), then as a
# set-user-ID program. The image's own su keeps its bit.
import os, shutil, sys

print(os.stat('/usr/bin/su').st_mode & 0o4000 != 0, flush=True)
code = '''import ctypes, os
getauxval = ctypes.CDLL(None).getauxval
getauxval.restype = ctypes.c_ulong
print([getauxval(t) for t in (11, 12, 13, 14, 23)], os.getresuid(), flush=True)'''  # AT_UID, AT_EUID, AT_GID, AT_EGID, AT_SECURE
shutil.copy(sys.executable, '/tmp/p')
os.chown('/tmp/p', 7, 8)  # before chmod: chown clears the bit
os.chmod('/tmp/p', 0o4755)
os.setresgid(5, 5, 5)
os.setresuid(42, 42, 42)
if os.fork() == 0:
    os.execv(sys.executable, ['python3', '-c', code])
os.wait()
os.execv('/tmp/p', ['p', '-c', code])
