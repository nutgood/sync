import { FileUp, Unplug, GitMerge, ClipboardList, Database, Users, Layers, Waypoints, KeyRound, Boxes, TimerReset } from "@lucide/svelte";

export const scenes=[
  {id:"files",title:"File sync",icon:FileUp,description:"Write a file on one device and trace its journey to the other."},
  {id:"offline",title:"Offline changes",icon:Unplug,description:"Disconnect a device, queue a local edit, then catch up."},
  {id:"history",title:"Conflicts & history",icon:GitMerge,description:"Edit the same version twice. Inspect both heads and pick a winner."},
  {id:"documents",title:"Live documents",icon:ClipboardList,description:"Merge offline text edits and send ephemeral cursor positions."},
  {id:"sql",title:"SQLite sync",icon:Database,description:"Change two independent SQLite databases and reconcile their logical records."},
  {id:"sharing",title:"Sharing & links",icon:Users,description:"Invite another account, approve access or create a read-only link."},
  {id:"references",title:"Object references",icon:Layers,description:"Put one object in multiple collections without copying its bytes."},
  {id:"streams",title:"Streams & views",icon:Waypoints,description:"Append records and inspect the materialized client view."},
  {id:"devices",title:"Devices & keys",icon:KeyRound,description:"Pair a device, recover an account and change who can read it."},
  {id:"spaces",title:"Spaces & quotas",icon:Boxes,description:"Compare encrypted and readable spaces, budgets and storage usage."},
  {id:"maintenance",title:"Maintenance",icon:TimerReset,description:"Sign checkpoints, advance the clock and run server cleanup."}
];
