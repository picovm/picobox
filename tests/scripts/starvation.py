#!/usr/bin/env python3
# A thread polling in a loop doesn't starve one waiting for a child.
import os, select, subprocess, threading

r, w = os.pipe()
os.close(w)
stop = threading.Event()
n = 0

def spin():
    global n
    while not stop.is_set() and n < 100000:
        select.select([r], [], [], 0.01)
        n += 1

t = threading.Thread(target=spin)
t.start()
subprocess.run(['true'])
stop.set()
t.join()
print('starved' if n == 100000 else 'ok')
