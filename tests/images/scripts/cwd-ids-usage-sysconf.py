# The working directory, ids, usage, and sysconf.
import os, resource

os.chdir('/tmp')
os.fchdir(os.open('/', os.O_RDONLY))
print(os.getcwd())
print(os.getresuid())  # not getgroups: only the primary group is kept
print(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss >= 0, os.sysconf('SC_PHYS_PAGES') > 0)
