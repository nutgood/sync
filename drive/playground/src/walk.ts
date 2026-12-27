export const walk={
  name:"Walk",
  view:"SELECT place, birds, tags, notes FROM walk",
  seed:"INSERT INTO walk VALUES (1,'Lake',8,'[\"dawn\"]','Quiet.')",
  schema:{
    version:1,
    ddl:"CREATE TABLE walk (\n  id INTEGER PRIMARY KEY, place TEXT,\n  birds INTEGER, tags TEXT, notes TEXT\n) STRICT;",
    rules:["counter","set","text"].map((merge,i)=>({table:"walk",column:["birds","tags","notes"][i],merge}))
  }
};

export const walkEdits=(count=3)=>[
  "UPDATE walk SET place='East bank', birds=birds+2,\n  tags='[\"dawn\",\"gulls\"]', notes='Cold. '||notes\n  WHERE id=1",
  "UPDATE walk SET place='North pier', birds=birds+"+count+",\n  tags='[\"dawn\",\"ducks\"]', notes=notes||' Mist.'\n  WHERE id=1"
];
