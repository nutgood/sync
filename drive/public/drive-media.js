// Private, tab-bound range responses for native video and audio elements.
// Only the requesting window owns a reader. No account data, keys, caches
// or media registrations live here, even across worker restarts.
"use strict";
self.addEventListener("install", event => event.waitUntil(self.skipWaiting()));
self.addEventListener("activate", event => event.waitUntil(self.clients.claim()));
// A hard refresh can bypass an already active worker. Activation will
// not fire a second time, so let that same-origin page ask to rejoin.
self.addEventListener("message", event => {
  if (event.origin === self.location.origin && event.source?.type === "window" &&
      event.data?.driveMediaClaim === true) event.waitUntil(self.clients.claim());
});

const prefix = "/.drive-media/";
const headers = {
  "Cache-Control": "no-store",
  "Cross-Origin-Resource-Policy": "same-origin",
  "X-Content-Type-Options": "nosniff",
  "Accept-Ranges": "bytes"
};

self.addEventListener("fetch", event => {
  const url = new URL(event.request.url);
  if (url.origin !== self.location.origin || !url.pathname.startsWith(prefix)) return;
  event.respondWith(serve(event, url.pathname.slice(prefix.length)));
});

// Convert one HTTP byte range (inclusive end) into a half-open SDK range.
// A browser can probe a container's tail before fetching its first frame.
function bounds(header, size) {
  if (!header) return [0, size];
  const match = /^bytes=(\d*)-(\d*)$/i.exec(header.trim());
  if (!match || !(match[1] || match[2])) return null;
  const left = Number(match[1]), right = Number(match[2]);
  if (!Number.isSafeInteger(left) || !Number.isSafeInteger(right)) return null;
  const start = match[1] ? left : Math.max(0, size - right);
  const end = match[1] && match[2] ? Math.min(size, right + 1) : size;
  return start < end ? [start, end] : null;
}

async function serve(event, token) {
  const {request, clientId} = event;
  const miss = () => new Response(null, {status: 404, headers});
  if (!clientId || !/^[a-f0-9]{32}$/.test(token) ||
      !["GET", "HEAD"].includes(request.method) ||
      !["video", "audio"].includes(request.destination)) return miss();
  const client = await self.clients.get(clientId);
  if (!client || client.type !== "window" || request.signal.aborted) return miss();

  const {port1: port, port2} = new MessageChannel();
  let closed = false, rejectPending;
  function close() {
    if (closed) return;
    closed = true;
    request.signal.removeEventListener("abort", close);
    rejectPending?.();
    port.postMessage({stop: true});
    port.close();
  }
  request.signal.addEventListener("abort", close, {once: true});
  function receive(send, timeout) {
    return new Promise((resolve, reject) => {
      if (closed) return reject(new Error("Playback ended"));
      const timer = setTimeout(close, timeout);
      const finish = () => {
        clearTimeout(timer);
        rejectPending = null;
        port.onmessage = port.onmessageerror = null;
      };
      const fail = () => { finish(); reject(new Error("Media unavailable")); };
      rejectPending = fail;
      port.onmessageerror = fail;
      port.onmessage = e => {
        if (!e.data) return fail();
        finish();
        resolve(e.data);
      };
      send();
    });
  }

  try {
    const {size, type} = await receive(() =>
      client.postMessage({driveMedia: token}, [port2]), 10000);
    if (!Number.isSafeInteger(size) || size <= 0 ||
        !/^(audio|video)\/[a-z0-9.+-]+$/.test(type)) {
      close();
      return miss();
    }
    const range = request.headers.get("Range");
    const selection = bounds(range, size);
    if (!selection) {
      close();
      return new Response(null, {status: 416, headers: {...headers, "Content-Range": "bytes */" + size}});
    }
    const [start, end] = selection;
    const fields = {...headers, "Content-Type": type, "Content-Length": String(end - start)};
    if (range) fields["Content-Range"] = "bytes " + start + "-" + (end - 1) + "/" + size;
    const init = {status: range ? 206 : 200, headers: fields};
    if (request.method === "HEAD") {
      close();
      return new Response(null, init);
    }
    let position = start;
    const stream = new ReadableStream({
      async pull(controller) {
        try {
          // Small first read for prompt metadata. Larger sequential reads
          // amortize opening the manifest. Never run ahead of pull demand.
          const limit = Math.min(position + (position === start ? 256 * 1024 : 2 * 1024 * 1024), end);
          const bytes = await receive(() => port.postMessage({start: position, end: limit}), 90000);
          if (!(bytes instanceof ArrayBuffer) || bytes.byteLength !== limit - position)
            throw new Error("Incomplete media response");
          controller.enqueue(new Uint8Array(bytes));
          position = limit;
          if (position === end) { controller.close(); close(); }
        } catch (error) {
          close();
          controller.error(error);
        }
      },
      cancel: close
    }, {highWaterMark: 0});
    return new Response(stream, init);
  } catch {
    close();
    return miss();
  }
}
