#!/usr/bin/env python3
# Unlinking every entry while reading the directory misses none.
import os

d = '/tmp/d'
os.mkdir(d)
for i in range(3000):
    open(f'{d}/{i}', 'w').close()
for e in os.scandir(d):
    os.unlink(e.path)
print(os.listdir(d))
