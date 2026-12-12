# What makes two runs of a program differ under Linux, each printed: the
# clocks, randomness, hash seeds, addresses, temporary names, directory
# order, threads' interleaving, and the order children end in.
import os
import random
import tempfile
import threading
import time
import uuid

print(time.time(), time.monotonic_ns())
print(random.random(), uuid.uuid4(), os.urandom(8).hex())
print(hash("x"), id(object()))

d = tempfile.mkdtemp()
for i in range(50):
    open(f"{d}/{i}", "w").close()
print(d, os.listdir(d))

turns = []


def work(name):
    for i in range(200000):
        if i % 10000 == 0:
            turns.append(name)


threads = [threading.Thread(target=work, args=(n,)) for n in "abcd"]
for t in threads:
    t.start()
for t in threads:
    t.join()
print("".join(turns))

children = []
for n in range(4):
    pid = os.fork()
    if pid == 0:
        sum(range(10000 * (4 - n)))
        os._exit(0)
    children.append(pid)
print([children.index(os.wait()[0]) for _ in children])
