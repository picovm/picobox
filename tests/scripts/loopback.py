#!/usr/bin/env python3
# A TCP connection over loopback, both ways, then its end.
import socket

s = socket.socket()
s.bind(('localhost', 0))
s.listen(1)
c = socket.create_connection(('127.0.0.1', s.getsockname()[1]))
a, _ = s.accept()
c.sendall(b'ping')
print(a.recv(4))
a.sendall(b'pong')
print(c.recv(4))
c.close()
print(a.recv(4))
