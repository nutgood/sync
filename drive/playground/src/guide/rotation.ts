import { brief, space, type Run, type Snapshot } from "../model";
import { access, keyPeriod } from "../security";
import { versionRecords } from "../versions";
import { client, delta, expect, fact, keys, object, sync, table, type Lesson, type RecordStep } from "./lesson";

const path = "/map.bin";
const sample = 90_000;
const folder = (past: RecordStep[]) => String(past[0].values[0].space);
const send = (id: string) => [{ op: "put", path, sample, space: id }, ...sync(0, 2)];
const read = (id: string, device: number) => ({ op: "read", path, space: id, device });

function saved(s: Snapshot, id: string) {
  const map = space(s.devices[0], id)?.nodes.find(n => n.name === "map.bin");
  const record = versionRecords(s, id).find(r => r.version === map?.version);
  expect(record && record.parts.length === 1 && record.epoch != null,
    "Sync could not match the map to one part and a space key number.");
  return record;
}

function writes(run: Run, part: string) {
  return run.events.filter(e => e.kind === "object" && e.op === "put" && !e.existing && e.key === part).length;
}

function sam(s: Snapshot, id: string) {
  return s.tables.member.rows.find(r => r.key === id + s.devices[2].account);
}

export const rotation: Lesson = {
  id: "removal", short: "When access ends", scene: "sharing", actors: ["Laptop", "Sam"],
  title: "When does a shared folder need a new key?",
  lead: "Sam helped you make a map. You want Sam to stop editing it today and to stop getting new copies tomorrow. What changes each time?",
  intro: () => ({
    title: "Save the same map three times",
    text: "Readers and writers both need a key to read a file. A writer can also save changes.\n\nWe’ll save the same 90,000 bytes each time. That way we can see what changes when Sam loses permission to edit and then to read.",
    status: ["Owns Team", "Keeps the rules", "Waiting to join"],
  }),
  steps: [
    {
      label: "Share", title: "Give Sam a place to work",
      prompt: "Invite Sam to edit the Team folder. The guide will accept the invitation as Sam and share the folder key.",
      button: "Make Sam a writer",
      commands: () => [{ op: "share-invite", role: "writer", history: true }, { op: "share-accept" }, { op: "share-complete" }],
      explain: ({ state, values }) => {
        const id = String(values[0].space);
        const member = sam(state, id);
        expect(member?.fields?.role === "writer" && space(state.devices[2], id),
          "Sam still needs permission to edit the folder.");
        return {
          title: "Sam can now read and edit",
          text: "The server keeps a row for each member of Team. That row tells it which changes to accept. A separate record gives Sam a protected copy of the key.",
          facts: [fact("Sam’s role", "Writer", table("member", member.key)), fact("Space key number", keyPeriod(state, id), keys(id))],
          status: ["Gave access", "Two members", "Writer"],
        };
      },
    },
    {
      label: "Save", title: "Share the map",
      prompt: "Save map.bin from the laptop. Let Sam open it and see what the server kept.",
      button: "Save and open the map",
      commands: ({ past }) => [...send(folder(past)), read(folder(past), 2)],
      explain: ({ state, run, past, values }) => {
        const map = saved(state, folder(past));
        const part = map.parts[0].id;
        expect(values.at(-1)?.bytes === sample && writes(run, part) === 1, "Sam did not get the whole map.");
        return {
          title: "Sam read all 90,000 bytes",
          text: "The map fits in one part. The laptop encrypted the part and sent it to the server. It also sent a list that tells Sam how to open the part. The list and the part each have their own ID.",
          facts: [fact("List ID", brief(map.manifest), object(map.manifest)), fact("Part ID", brief(part), object(part))],
          more: ["Where do the IDs come from?", "Each ID comes from a hash of the stored bytes. A client can use these IDs to see which parts it already has. The server sees the IDs of the parts too."],
          status: ["Saved the map", "One part", "Opened the map"],
        };
      },
    },
    {
      label: "Read only", title: "Let Sam read but stop editing",
      prompt: "When you make Sam a reader, the laptop will save the map again. Will it need to send the data part again?",
      choices: ["Use the same part", "Send another part"], button: "Make Sam a reader",
      commands: ({ past }) => [{ op: "share-role", role: "reader" }, ...send(folder(past)), read(folder(past), 2)],
      explain: ({ state, run, past, input, values }) => {
        const id = folder(past);
        const first = saved(run.start, id);
        const second = saved(state, id);
        const member = sam(state, id);
        expect(member?.fields?.role === "reader" && first.epoch === second.epoch && first.tag === second.tag &&
          first.version !== second.version && first.manifest !== second.manifest && first.parts[0].id === second.parts[0].id &&
          !writes(run, second.parts[0].id) && values.at(-1)?.digest === past[1].values.at(-1)?.digest,
          "Sync could not confirm that both saves used the same part.");
        return {
          title: "Two saves use the same part",
          text: (input === "Use the same part" ? "You got it. " : "The laptop sent a new list and kept the old part. ") +
            "Sam can still read, so the folder can keep its keys. The new version has its own file key and its own list. Both lists point to the same part. Select a row to see what the server kept for each save.",
          picture: { kind: "saves", first, second, labels: ["Writer", "Reader"] },
          links: [["See Sam’s role", table("member", member.key)], ["See the part", object(second.parts[0].id)]],
          status: ["Saved again", "Kept the part", "Read only"],
        };
      },
    },
    {
      label: "Remove", title: "End Sam’s access",
      prompt: "Remove Sam from Team. Before you save again, see what happens to the copy on the server.",
      button: "Remove Sam from Team",
      commands: ({ past }) => [{ op: "share-remove" }, ...sync(2), read(folder(past), 0)],
      explain: ({ state, past, run, values }) => {
        const id = folder(past);
        const before = saved(run.start, id);
        const after = saved(state, id);
        const previous = keyPeriod(run.start, id);
        const current = keyPeriod(state, id);
        const entry = access(state, id).findLast(k => k.fields.kind === "Epoch");
        expect(entry && current > previous && !sam(state, id) && !space(state.devices[2], id) &&
          before.version === after.version && before.parts[0].id === after.parts[0].id &&
          values.at(-1)?.digest === past[1].values.at(-1)?.digest,
          "Sync could not confirm the new key and the earlier copy of the map.");
        return {
          title: "A new key for the next save",
          text: "Your laptop made a new space key. It also changed the reuse key. That key helps the laptop find parts it can use again.\n\nSam got neither key. The laptop can still open the map from your last save. Sam can keep any copy from the first two saves.",
          facts: [delta("Space key number", previous, current, table("keyring", entry.key)),
            fact("Key number on the last save", Number(after.epoch), table("log", after.log)),
            fact("Team on Sam’s device", "Gone", client)],
          more: ["Why can the laptop open an older save?", "The laptop already had the previous key. The new record also holds a protected copy of that key for members who can read the history. A person with only the old key has no way to follow that path forward."],
          status: ["Kept the map", "One member", "Removed"],
        };
      },
    },
    {
      label: "Save again", title: "Save the same bytes again",
      prompt: "The laptop will send a third version of map.bin. Can the server still tell that this is the same file?",
      choices: ["Yes, by its label", "No, the keys changed"], button: "Save the map again",
      commands: ({ past }) => [...send(folder(past)), read(folder(past), 0)],
      explain: ({ state, run, past, values, input }) => {
        const id = folder(past);
        const first = saved(run.start, id);
        const second = saved(state, id);
        const part = second.parts[0].id;
        expect(first.tag === second.tag && first.epoch !== second.epoch && second.epoch === keyPeriod(state, id) &&
          first.parts[0].id !== part && first.manifest !== second.manifest && first.version !== second.version &&
          writes(run, part) === 1 && values.at(-1)?.digest === past[1].values.at(-1)?.digest && !space(state.devices[2], id),
          "Sync could not match the new part to the same file and the same contents.");
        return {
          title: "The new part still belongs to the same file",
          text: (input === "Yes, by its label" ? "That’s right. " : "") +
            "The key for file labels lasts for the life of the space. The server can still group these saves. The laptop used the new reuse key to make a different key for the same data. It sent a new encrypted part.",
          picture: { kind: "saves", first, second, labels: ["Reader", "Removed"] },
          links: [["Open the earlier part", object(first.parts[0].id)], ["Open the new part", object(part)]],
          more: ["What can Sam still know?", "Sam can still read a copy of the old map. In this example you saved exactly the same map. If you add a stop tomorrow, Sam will have no key to open that update."],
          status: ["Saved again", "New part", "No new key"],
        };
      },
    },
  ],
  takeaway: "When you make Sam a reader, Sam keeps the folder key. When you remove Sam, the laptop changes the keys for future saves. Neither action takes back a copy Sam already has.",
};
