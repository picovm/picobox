#!/usr/bin/env python3
# An IPv4 and a v6-only IPv6 socket bind the same port.
import socket

a = socket.socket()
a.bind(('0.0.0.0', 0))
p = a.getsockname()[1]
b = socket.socket(socket.AF_INET6)
b.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
b.bind(('::', p))
print('both bound')
