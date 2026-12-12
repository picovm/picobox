import os, signal
r, w = os.pipe()
pid = os.fork()
if pid == 0:
    os.close(w)
    os.read(r, 1)
    os._exit(3)
print(os.waitid(os.P_ALL, 0, os.WEXITED | os.WNOHANG))
os.close(w)
i = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
print(i.si_pid == pid, i.si_uid, i.si_signo == signal.SIGCHLD, i.si_status, i.si_code == os.CLD_EXITED)
print(os.waitpid(pid, 0)[1] >> 8)
pid = os.fork()
if pid == 0:
    os.kill(os.getpid(), signal.SIGKILL)
i = os.waitid(os.P_ALL, 0, os.WEXITED)
print(i.si_pid == pid, i.si_status, i.si_code == os.CLD_KILLED)
