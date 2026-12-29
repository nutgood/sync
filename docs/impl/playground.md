# Try Sync in your browser

Suppose you change a meeting time on your laptop and turn it off. How does your phone get the new time? The first lesson lets you try this with two copies of one note. You can then see what the server saved and how the phone read it.

[Open the interactive guide](https://nutgood.github.io/sync/). You can start without an account or a server of your own. To use it offline, save the [single HTML file](https://nutgood.github.io/sync/downloads/sync-playground.html) to your computer and open it in a browser.

## Start with a note

1. In **Introduction to Sync**, choose **Open both copies**. Both devices show 10 before the phone goes offline.
2. On the laptop, pick 11 or 12 and choose **Send change**. The laptop and the phone now show different times.
3. Choose **See the database change**. Look at the rows the server wrote together. A set of changes that the server saves or cancels together is a transaction.
4. Choose **Open on phone**. The laptop goes offline before the phone connects. The two devices now show the same time.

Select **Sync terms** or press `/` to look up a word. Try a table name or a function from the Rust client. On a phone, open the menu to see all the lessons.

Each lesson starts a fresh example. In **Playground** you can try your own changes. You can switch between the guide and the playground without losing your place. If you reload the page, you start over.

## Follow the keys

Open **Key map** above the list of lessons. Start with **A phone you paired** and choose **Open a file**. Follow the steps from the phone’s private key to a part of the file. Now start with **The server’s records**. Where does the path stop?

The map explains which keys you need in a private space. A space holds data that people can share. You also need permission to get the records from the server. Selecting a path leaves the example alone. To see the code run, open a lesson from the map.

| If you want to know… | Try this lesson |
| --- | --- |
| Can the server tell that I moved a file? | **Names and file reads** shows the same file on each device and in the server’s records. |
| Why does one file need several keys? | **How the keys fit** follows the keys from your phone to the file. |
| How do two devices make the same key? | **One key, many jobs** lets you compare the inputs for each job. |
| How much does the server know about file sizes? | **What size reveals** compares the sizes of three files with the number of bytes the server keeps. |
| How does the server check who sent a change? | **Inside a change** shows the bytes. **Who signed a change?** shows what the signature covers. |
| Which part of Sync ran each function? | **Follow the encryption** counts calls on the device and on the server. The counts exclude work the inspector does to draw the page. |
| What if I lose a phone or share an old folder? | **A lost device** covers recovery. **Access to old drafts** shows how far back a new reader can go. |
| When does a folder need a new key? | **When access ends** saves the same map three times. Compare what happens when you make Sam a reader and when you remove Sam. |

To compare your own saves, open **Playground** and save two versions of a file. Choose **Keys & signatures** and then **Compare views**. Open **Compare stored versions**. Select a row to see the full values. Each value takes you to the database record it came from.

To link to a lesson, copy the address from your browser. For example, the address for **Follow the encryption** ends in `#guide/one-save`. A link opens the start of the lesson. It leaves out your data and your answers.

## Follow a small upload

Open **Your first note** at `#guide/first-file`. Choose **Save on laptop**
and then **Send to server**. The laptop sends one request. Follow the three
steps in the picture. The first transaction sets aside space. The server
saves the encrypted bytes. The second transaction adds the change to the
log. Select a step to see the database rows or the file bytes.

Choose **See the upload request** to inspect the request and reply.
For timings from real browsers and PostgreSQL, see
[Small writes](small-writes.md). The playground keeps its own database
in the browser.

## Read the server database

1. Open **Playground**. Start with a fresh workspace and choose **Send & sync**.
2. In **Database**, choose **Transactions**. Select a row to compare its old and new values.
3. Choose **SQL** and run this query.

```sql
SELECT COUNT(*) AS versions FROM version;
```

The answer is 2. You saved a new file and the workspace already had a note. Move the slider to the start of the action and run the query again. The answer is 1. Choose **Back to live** to return to the latest state.

The slider lets you review what happened. Moving it sends no requests to Sync. The inspector applies the writes from each transaction that the server saved. If the server canceled a transaction, you can still inspect the writes it tried. To see this happen, try **Inside the database**.

The SQL box reads a separate copy of the rows you can see at that step. Use `tables` to list the tables, `records` to read the rows, `events` to see the requests and `ops` to see the database operations. Join `events.id` to `ops.event_id`. A result shows up to 100 rows and 40 columns.

To write your own SQL, open **SQLite sync** in the playground. Here you can change a table on each device. Try adding to a counter on both devices while they are offline. Connect them again and compare the results. The [SQLite guide](sqlite.md) explains how to choose a rule for each column.

## Try the API

In **Playground**, open **API explorer** and pick a group of calls. Choose **Run all** to start a tour. Select a chapter to replay its requests and see what the server saved. Each tour uses its own server, so you can return to your workspace afterward. If you leave the playground while a tour is starting, the tour stops.

- **Core API** runs the [40 calls in the draft](api-coverage.md). These include a WebSocket connection for live updates.
- **Extensions** runs 19 more calls for tasks such as sending groups of requests and following changes to shared objects.
- **Apps** runs 7 calls for personal spaces, file previews and Trash.

You can open the Rust code for a call from the page. The build copies the functions from the same source files it uses to build the demo.

## What runs in the browser

The page runs the [Rust clients](../../crates/fsync-client/) and the [Sync server](../../crates/fsync-server/) in a browser worker. A worker runs code apart from the page so you can use the controls while it works. Requests travel through memory to the server. The server uses SQLite and keeps file data in memory. Each client has its own store.

The demo uses a test sign-in service and mailbox. It can show you what each device sees. Use sample data. A file you export can include names or text that only the client could read. This demo cannot test a real network, a sign-in provider, a disk failure or a storage service.

With live updates on, a request appears in the list once its reply arrives. The request, its database changes and its reply stay together.

The playground keeps 32 recent actions. If a trace fills its buffer of 4,096 events, you can still see the final state. For a file upload, choose up to 12 files. Keep each file at or below 8 MiB and the total at or below 16 MiB.

## Build and test

To host the tested version, [download the static site](https://nutgood.github.io/sync/downloads/sync-playground.zip) and unpack it into one directory. To build your own copy, follow the steps below.

Install [the build tools for Drive](../../drive/INSTALL.md#host-prerequisites-and-commands) and Python 3. You need Bash, stable Rust with rustup, a C and C++ compiler, Clang with WebAssembly support, `llvm-ar` and Node.js 24 with npm. The first build downloads dependencies. The script checks the WebAssembly target and installs a matching copy of `wasm-bindgen` under the build directory if needed.

From the root of the repository, run

```sh
./drive.sh playground
```

To use the guide offline, open `dist/sync-playground.html`. To share it on a static site, unpack `dist/sync-playground.zip` into one directory. Keep `index.html`, `NOTICES.txt` and `assets/` together. You can also copy the contents of `dist/playground/`. Serve the WebAssembly file as `application/wasm`. Both versions include the [license](../../LICENSE.md) and the notices for the packages they use.

To rebuild both versions and run the [browser tests](../../drive/playground/tests/), choose a command.

```sh
./drive.sh test-playground
DRIVE_BROWSER=firefox ./drive.sh test-playground
DRIVE_BROWSER=webkit ./drive.sh test-playground
```

The first command uses Chromium. The build stops if a link to the Rust code has no source. The tests compare the rows after replay with the rows the server saved, and check that each request arrives with its reply. They also try the lesson choices, the key map, all three API tours and the offline file.

The [Svelte page](../../drive/playground/src/) sends commands to the [Rust demo](../../crates/fsync-playground/src/). After the first build, run `npm run dev:playground` in `drive/` to work on the page. If you change the Rust code, run `./drive.sh playground` again from the repository root.
