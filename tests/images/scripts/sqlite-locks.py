# Two processes' SQLite locks, fcntl byte ranges: a reader holding SHARED
# keeps a writer out (SQLITE_BUSY at once, timeout 0) until it closes; in
# WAL mode a reader doesn't, but a writer keeps another writer out. Whole-
# file locks broke this: SQLite's unlock of its PENDING byte let go of the
# SHARED lock beside it, and the writer wrote under the reader.
import os, sqlite3


def connect(db):
    return sqlite3.connect(db, timeout=0, isolation_level=None)


def insert(db):
    try:
        connect(db).execute("insert into t values (2)")
        return "inserted"
    except sqlite3.OperationalError as e:
        return str(e)


def case(db, mode, hold):
    c = connect(db)
    c.execute(f"pragma journal_mode={mode}")
    c.execute("create table t(x)")
    c.execute("insert into t values (1)")
    c.close()
    held, held_w = os.pipe()
    done, done_w = os.pipe()
    if os.fork() == 0:
        c = connect(db)
        c.execute(hold)
        c.execute("select count(*) from t").fetchone()
        os.write(held_w, b"x")
        os.read(done, 1)
        c.close()
        os.write(held_w, b"x")
        os._exit(0)
    os.read(held, 1)
    during = insert(db)
    os.write(done_w, b"x")
    os.read(held, 1)
    os.wait()
    print(mode, hold, "|", during, "|", insert(db))


case("/tmp/rollback.db", "delete", "begin")
case("/tmp/wal-read.db", "wal", "begin")
case("/tmp/wal-write.db", "wal", "begin immediate")
