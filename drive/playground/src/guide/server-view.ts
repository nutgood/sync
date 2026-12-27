import { brief, fullPath, quantity, type Snapshot } from "../model";
import { compareViews, storedVersions, type NoteRead } from "../visibility";
import { client, delta, expect, fact, home, object, online, request, sync, table, type Illustration, type Lesson } from "./lesson";

const original = "/plan.txt";
const directory = "/Trips";
const finalName = "friday.txt";

function stored(s: Snapshot, node: string) {
  const item = home(s).nodes.find(n => n.id === node);
  const version = storedVersions(s, s.home).find(f => f.version === item?.version);
  expect(version, "Sync could not find this version in the server’s records.");
  return version;
}

function compare(s: Snapshot, version: string, initial = -1, note?: NoteRead): Illustration {
  return { kind: "visibility", snapshot: s, space: s.home, version, initial, note };
}

export const serverView: Lesson = {
  id: "server-view", short: "Names and file reads",
  title: "Can the server tell when you open a file?",
  scene: "files",
  lead: "Imagine you keep a trip plan in a private space. The server can send your phone a copy without knowing where you plan to go. What can it learn from the requests for that file?",
  intro: () => ({
    title: "Look through three sets of records",
    text: "The laptop and the phone each keep a list of files. The server keeps a list of changes. We’ll compare all three lists for one note.\n\nThis guide can show all three because it runs both apps and the server in this tab. The names you see in the guide come from the apps.",
    more: ["Who needs my trust?", "Your devices and their apps can read your notes. With a web app, you also trust the site to send you the right code. Someone who controls this page can see everything you type here. Use made-up examples."],
  }),
  steps: [
    {
      label: "Save", title: "Plan a meeting",
      prompt: "Save plan.txt from the laptop. Then select Laptop, Server and Phone to see what each one knows.",
      field: { label: "Place to meet", initial: "Meet at the blue gate." },
      button: "Save the plan",
      commands: ({ input }) => [{ op: "put", path: original, text: input }, ...sync(0)],
      explain: ({ state, input, values }) => {
        const file = stored(state, String(values[0].node));
        const { records, copies } = compareViews(state, state.home, file);
        expect(records.length > 0 && !copies.find(c => c.index === 1)?.item,
          "Sync could not tell which device got the plan.");
        return {
          title: "The server knows which file changed",
          text: "The laptop gave the file a label. The server can use that label to group changes to the same file. It also knows which device sent the change. The phone still needs to ask for the new list.",
          picture: compare(state, file.version, -1, { device: 0, text: input, action: "wrote" }),
          more: ["Why show only the start of each code?", "The codes are long, so the guide shows the first few digits. Sync uses the full values. Select the file label to see the row that holds it."],
          status: ["Saved the note", "Has the label", "No entry yet"],
        };
      },
    },
    {
      label: "Move", title: "Move the plan into Trips",
      prompt: "Rename the note to friday.txt and give it a color. Let the phone get the changes. What happens to the file label?",
      choices: ["It stays the same", "It changes with the name"],
      button: "Move and rename",
      commands: ({ past }) => {
        const node = past[0].values[0].node;
        return [
          { op: "mkdir", path: directory },
          { op: "move", node, text: directory },
          { op: "rename", node, text: finalName },
          { op: "meta", node, text: "Orange" },
          ...sync(0, 1),
        ];
      },
      explain: ({ state, run, past, input }) => {
        const node = String(past[0].values[0].node);
        const before = stored(run.start, node);
        const file = stored(state, node);
        const current = compareViews(state, state.home, file);
        const folder = home(state, 1);
        const note = folder.nodes.find(n => n.id === node);
        expect(note && fullPath(note, folder.nodes) === "/Trips/friday.txt" && note.metadata["playground.color"]?.includes("Orange")
          && file.tag === before.tag && before.manifest === file.manifest,
          "The phone could not match the new path and color to the original file.");
        return {
          title: input === "It stays the same" ? "Yes, the label stayed the same" : "A new name keeps the same label",
          text: "The phone knows the folder, the name and the color. Switch to Server. A Tree action can mean a change to a name or folder. A Meta action changes a detail such as the color. The server sees those kinds of actions and when they happen.",
          picture: compare(state, file.version, 1),
          facts: [
            delta("File label", brief(before.tag), brief(file.tag), table("version", file.row.key)),
            delta("Actions with this label", compareViews(run.start, run.start.home, before).records.length, current.records.length, table("log", current.records.at(-1)?.key)),
          ],
          more: ["How does the laptop make the label?", "It uses a secret for this space and the file’s ID. The ID stays the same when you move a file inside this space. The private part of each change holds details like the new folder ID."],
          status: ["Moved the note", "Same label", "Knows the name"],
        };
      },
    },
    {
      label: "Read", title: "Open the note on the phone",
      prompt: "The phone knows where to find the note. Ask for the contents and keep a copy on the phone.",
      button: "Read and keep a copy",
      commands: ({ past }) => {
        const target = { device: 1, node: past[0].values[0].node };
        return [{ op: "read", ...target }, { op: "pin", ...target, on: true }];
      },
      explain: ({ state, run, past, values, requests }) => {
        const node = String(past[0].values[0].node);
        const file = stored(state, node);
        const read = run.events.find(e => e.kind === "object" && e.op === "read" && e.key === file.manifest);
        const fetch = requests.find(e => e.id === read?.request);
        const text = past[0].input;
        expect(read?.bytes && fetch?.device === "Phone" && values[0].text === text
          && home(state, 1).nodes.find(n => n.id === node)?.pinned,
          "The phone could not save a copy of the note for offline use.");
        return {
          title: "The server saw a request from the phone",
          text: "This note fits in one small record. The phone asked for it by ID. The server could see the time of the request and the number of bytes it sent.\n\nThe phone opened the record with its keys. We also asked it to keep a copy for later. Sync calls this pinning a file.",
          picture: compare(state, file.version, 1, { device: 1, text, action: "fetched" }),
          facts: [
            fact("File data the phone opened", quantity(Number(values[0].bytes), "byte"), client),
            fact("Record the server read", quantity(read.bytes, "byte"), object(file.manifest)),
          ],
          links: [["See the phone’s request", request(fetch)]],
          more: ["Does a request prove I read the note?", "No. An app can fetch files before you open them. It can also keep a copy and open it more than once."],
          status: ["Has a copy", "Sent the record", "Kept a copy"],
        };
      },
    },
    {
      label: "Offline", title: "Open the same note offline",
      prompt: "Take the phone offline. Open the note again and count the requests that reach the server.",
      button: "Open the saved copy",
      commands: ({ past }) => [online(1, false), { op: "read", device: 1, node: past[0].values[0].node }],
      explain: ({ state, past, values, requests }) => {
        const file = stored(state, String(past[0].values[0].node));
        const text = past[0].input;
        expect(!state.devices[1].online && values[1].text === text && !requests.length,
          "The phone could not read the saved copy offline.");
        return {
          title: "The server saw no request this time",
          text: "The phone read its own copy. The server can count requests, but it can’t tell how often someone reads a saved copy.",
          picture: compare(state, file.version, 1, { device: 1, text, action: "offline" }),
          facts: [delta("Requests to the server", past[2].run.events.filter(e => e.kind === "request").length, requests.length, { pane: "traffic" })],
          more: ["What else can a server learn?", "The server sees accounts, devices and who can use a space. It can tell which file parts a device asks for together. The size of a stored record can also give it a rough idea of a file’s size. Sync calls information like this leakage."],
          status: ["Has a copy", "No request", "Read offline"],
        };
      },
    },
  ],
  takeaway: "The server can match changes and count requests for a private file. A device needs the right keys to open the contents.",
};
