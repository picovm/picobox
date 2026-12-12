# db-wal-recovery's shape: SQLite in WAL mode asks F_GETLK of its -shm
# file at each open, to learn whether another connection holds it.
import os, sqlite3

db = "/tmp/wal.db"
c = sqlite3.connect(db)
print(c.execute("pragma journal_mode=wal").fetchone()[0])
c.execute("create table t(x)")
c.execute("insert into t values (42)")
c.commit()
r = sqlite3.connect(db)
print(r.execute("select x from t").fetchone()[0])
r.close()
c.close()
c = sqlite3.connect(db)
print(c.execute("select x from t").fetchone()[0], c.execute("pragma journal_mode").fetchone()[0])
c.close()
print(os.path.exists(db + "-wal"))
