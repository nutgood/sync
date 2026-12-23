// A local SQLite schema belongs to the application. Devices reconcile
// each counter by adding independent increments, including offline edits.
import type { Schema, Space } from "@fsync/browser";

export const schema: Schema = {
  version: 1,
  ddl: "CREATE TABLE tracks (id INTEGER PRIMARY KEY, title TEXT, plays INTEGER, cover BLOB)",
  rules: [{table: "tracks", column: "plays", merge: "counter"}],
};

export function library(space: Space, create = false) {
  return create ? space.sqlite.create("library", schema) : space.sqlite.open("library", schema);
}
