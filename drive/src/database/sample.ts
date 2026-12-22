import type { Schema } from "./api";

export const travel:Schema = {
  version:1,
  ddl:`CREATE TABLE stops (
  id TEXT PRIMARY KEY NOT NULL,
  name TEXT NOT NULL,
  day INTEGER NOT NULL CHECK(day > 0),
  votes INTEGER NOT NULL DEFAULT 0,
  tags TEXT NOT NULL DEFAULT '[]',
  notes TEXT NOT NULL DEFAULT ''
) STRICT;

CREATE TABLE packing (
  stop_id TEXT REFERENCES stops(id) ON DELETE CASCADE,
  item TEXT NOT NULL,
  packed INTEGER NOT NULL DEFAULT 0 CHECK(packed IN (0, 1)),
  PRIMARY KEY (stop_id, item)
) WITHOUT ROWID;

CREATE VIEW itinerary AS
  SELECT s.name, s.day, s.votes, COUNT(p.item) AS items,
    COALESCE(SUM(p.packed), 0) AS ready
  FROM stops s LEFT JOIN packing p ON p.stop_id = s.id
  GROUP BY s.id ORDER BY s.day, s.name;`,
  rules:[
    {table:"stops",column:"votes",merge:"counter"},
    {table:"stops",column:"tags",merge:"set"},
    {table:"stops",column:"notes",merge:"text"},
  ],
};
export const seed=`INSERT INTO stops VALUES
('lake', 'Lago di Braies', 1, 4, '["lake","photography"]', 'Meet at the boathouse before the first boats go out.'),
('pines', 'Val di Funes', 2, 2, '["hike","picnic"]', 'Take the forest trail from the village.'),
('peaks', 'Tre Cime', 3, 6, '["hike","sunset"]', 'Check the last shuttle time before we head up.');

INSERT INTO packing VALUES
('lake','Camera',1), ('lake','Windbreaker',0), ('lake','Water bottle',0),
('pines','Lunch',0), ('pines','Map',1), ('peaks','Headlamp',0);`;

export function isTrip(schema:Schema) {
  return schema.ddl===travel.ddl && schema.version===travel.version &&
    schema.rules.length===travel.rules.length &&
    travel.rules.every(r=>schema.rules.some(v=>r.table===v.table && r.column===v.column && r.merge===v.merge));
}

export const blank = `CREATE TABLE tasks (
  id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
  title TEXT NOT NULL,
  done INTEGER NOT NULL DEFAULT 0,
  points INTEGER NOT NULL DEFAULT 0
);`;
export const tripQuery = "SELECT name, day, votes, ready, items\nFROM itinerary\nORDER BY votes DESC, name;";
