# Each end of a Unix connection reads the other's uid and gid by
# SO_PEERCRED: the client, a child as 1000:5, the listener's (root's), the
# server the client's (dbus-daemon checks a client's uid against the one
# it claims).
import os, socket, struct
server = socket.socket(socket.AF_UNIX)
server.bind("/tmp/s")
os.chmod("/tmp/s", 0o777)
server.listen()
def peer(s):
    _, uid, gid = struct.unpack("3i", s.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    return uid, gid
if os.fork() == 0:
    os.setgid(5)
    os.setuid(1000)
    client = socket.socket(socket.AF_UNIX)
    client.connect("/tmp/s")
    print("client sees", *peer(client), flush=True)
    client.send(b"x")
    os._exit(0)
connection, _ = server.accept()
connection.recv(1)
os.wait()
print("server sees", *peer(connection))
a, b = socket.socketpair()
print("pair sees", *peer(a))
