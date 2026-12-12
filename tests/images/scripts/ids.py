# Root gives up its ids for good, and a child inherits them.
import os

def p(*a):
    print(*a, flush=True)

p(os.getuid(), os.getgid())
os.setgroups([42])
os.setresgid(42, 42, 42)
os.seteuid(42)
p(os.getresuid(), os.getresgid(), os.getgroups())
os.seteuid(0)
os.setuid(0)
os.setuid(42)
p(os.getresuid())
try:
    os.setuid(0)
except PermissionError:
    p('no way back')
try:
    os.setgroups([])
except PermissionError:
    p('no groups either')
if os.fork() == 0:
    p('child', os.geteuid())
    os._exit(0)
os.wait()
