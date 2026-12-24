PRAGMA user_version = 1;
CREATE TABLE volume (binding TEXT NOT NULL UNIQUE);
CREATE TABLE items (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  parent INTEGER NOT NULL, name TEXT NOT NULL, folder INTEGER NOT NULL,
  identity TEXT NOT NULL, stamp TEXT NOT NULL, mode INTEGER NOT NULL,
  size INTEGER NOT NULL, modified INTEGER NOT NULL,
  revision INTEGER NOT NULL, version INTEGER NOT NULL,
  deleted INTEGER, trash TEXT, scanned INTEGER NOT NULL DEFAULT 0, unsupported INTEGER NOT NULL DEFAULT 0, backed INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX live_names ON items(parent, name) WHERE deleted IS NULL;
CREATE INDEX children ON items(parent, id) WHERE deleted IS NULL;
CREATE INDEX trash_roots ON items(id) WHERE deleted IS NOT NULL;
CREATE INDEX physical ON items(identity);
CREATE TABLE versions (
  node INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  version INTEGER NOT NULL, object TEXT NOT NULL UNIQUE,
  size INTEGER NOT NULL, modified INTEGER NOT NULL,
  PRIMARY KEY(node, version)
) WITHOUT ROWID;
CREATE TABLE changes (
  revision INTEGER PRIMARY KEY AUTOINCREMENT,
  node INTEGER NOT NULL, src INTEGER, dst INTEGER, purged INTEGER NOT NULL
);
CREATE TABLE uploads (
  handle TEXT PRIMARY KEY, principal BLOB NOT NULL,
  parent INTEGER NOT NULL, name TEXT NOT NULL,
  size INTEGER NOT NULL, offset INTEGER NOT NULL,
  node INTEGER, revision INTEGER, expires INTEGER NOT NULL, receipt TEXT, modified INTEGER
) WITHOUT ROWID;
CREATE INDEX upload_expiry ON uploads(expires);
-- At most one operation can cross the boundary between the local database
-- and an exported filesystem at a time. Its physical move is replayable.
CREATE TABLE pending (slot INTEGER PRIMARY KEY CHECK(slot=1), intent TEXT NOT NULL);
-- A second application can keep the previous inode open after an
-- atomic save. Check it again before releasing its private name.
CREATE TABLE displaced (
  key TEXT PRIMARY KEY, node INTEGER NOT NULL,
  parent INTEGER NOT NULL, name TEXT NOT NULL, stamp TEXT,
  trash INTEGER NOT NULL DEFAULT 0, due INTEGER NOT NULL, retry INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX displaced_due ON displaced(due);
-- Physical cleanup only starts after the transaction has committed.
CREATE TABLE reclaim (kind TEXT NOT NULL, key TEXT NOT NULL, retry INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(kind,key)) WITHOUT ROWID;
-- Allocate a durable reclamation record before creating a private file.
-- Adoption and reference creation are always part of the same commit.
CREATE TRIGGER adopt_object AFTER INSERT ON versions BEGIN
  DELETE FROM reclaim WHERE kind='object' AND key=new.object;
END;
CREATE TRIGGER adopt_stage AFTER INSERT ON uploads BEGIN
  DELETE FROM reclaim WHERE kind='work' AND key=new.handle;
END;
CREATE TRIGGER drop_object AFTER DELETE ON versions BEGIN
  INSERT OR IGNORE INTO reclaim(kind,key) VALUES ('object',old.object);
END;
CREATE TRIGGER drop_stage AFTER DELETE ON uploads WHEN old.receipt IS NULL BEGIN
  INSERT OR IGNORE INTO reclaim(kind,key) VALUES ('work',old.handle);
END;
CREATE TRIGGER drop_trash AFTER DELETE ON items WHEN old.trash IS NOT NULL BEGIN
  INSERT OR IGNORE INTO reclaim(kind,key) VALUES ('trash',old.trash);
END;

-- Charge logical bytes, including reflinked copies. Physical free space is
-- measured separately. Keep admission O(1) as the number of versions grows.
CREATE TABLE history_usage(id INTEGER PRIMARY KEY CHECK(id=1), total INTEGER NOT NULL CHECK(total>=0));
INSERT INTO history_usage VALUES(1,0);
CREATE TRIGGER charge_copy AFTER INSERT ON versions BEGIN
  UPDATE history_usage SET total=total+new.size WHERE id=1;
END;
CREATE TRIGGER release_copy AFTER DELETE ON versions BEGIN
  UPDATE history_usage SET total=total-old.size WHERE id=1;
END;
CREATE INDEX uncommitted ON uploads(principal) WHERE receipt IS NULL;
CREATE INDEX expire_trash ON items(deleted) WHERE deleted IS NOT NULL;

CREATE TABLE receipts (
  device BLOB NOT NULL, key TEXT NOT NULL, digest BLOB NOT NULL,
  reply TEXT NOT NULL, expires INTEGER NOT NULL,
  PRIMARY KEY(device,key)
) WITHOUT ROWID;
CREATE INDEX receipt_expiry ON receipts(expires);
