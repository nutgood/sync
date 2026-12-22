// Drive uses Unicode scalar offsets.
// Each endpoint must refer to the same text revision on the receiving side.
export interface Ends {
  anchor: number;
  focus: number;
}
export interface Selection extends Ends {
  revision: number[];
}
export type CursorUpdate =
  { kind: "read" | "leave" } | { kind: "show"; selection: Selection | null };
export interface Participant {
  device: string;
  label: string | null;
  selection: Selection | null;
  legacy?: number | null;
}

export interface PeerBadge {
  device: string;
  label: string;
  color: string;
  point: boolean;
  range: boolean;
  reveal: () => void;
}

const palette = [
  "#7653cd",
  "#0a8271",
  "#c1446e",
  "#176bbc",
  "#a85c0e",
  "#a442af",
  "#347536",
  "#b53d33",
];

export function badges(peers: Participant[], reveal: (device: string) => void): PeerBadge[] {
  const used = new Set<string>();
  const names = peers.map((p) => p.label?.replace(/[\p{Cc}\p{Cf}]/gu, "").trim() || "");
  return peers.map(({ device, selection }, i) => {
    let index = parseInt(device.slice(0, 4), 16) % palette.length;
    while (used.size < palette.length && used.has(palette[index]))
      index = (index + 1) % palette.length;
    const color = palette[index];
    used.add(color);
    const name = names[i];
    const duplicate = !name || names.indexOf(name) !== names.lastIndexOf(name);
    const label = duplicate ? [name, device.slice(0, 5)].filter(Boolean).join(" · ") : name;
    return {
      device,
      label,
      color,
      point: !!selection,
      range: !!selection && selection.anchor !== selection.focus,
      reveal: () => reveal(device),
    };
  });
}

type Transport = {
  share: boolean;
  exchange: (update: CursorUpdate) => Promise<Participant[]>;
  redraw: () => void;
};

// One per visible document. Remote notifications only read the local cache
// and never echo packets. Keep at most one call in flight and coalesce
// movement and reads independently so dragging cannot starve the other end.
export function liveCursor({ share, exchange, redraw }: Transport) {
  let stopped = false;
  let revision: string | number | undefined;
  let digest: number[] | undefined;
  let source: (() => string) | undefined;
  let selection: Selection | null = null;
  let endpoints: Ends | null = null;
  let known: Participant[] = [];
  let queued: number | undefined;
  let inFlight = false;
  let send = share;
  let read = !share;
  let sentAt = -Infinity;
  let lastRead = -Infinity;
  let lastHash = -Infinity;
  let hashTimer: number | undefined;
  let generation = 0;

  function request() {
    if (stopped || inFlight || queued !== undefined || (!send && !read)) return;
    const next = Math.min(send ? sentAt + 90 : Infinity, read ? lastRead + 50 : Infinity);
    queued = window.setTimeout(run, Math.max(0, next - performance.now()));
  }

  async function run() {
    queued = undefined;
    if (stopped) return;
    const now = performance.now();
    let update: CursorUpdate;
    if (send && now >= sentAt + 90) {
      update = { kind: "show", selection };
      sentAt = now;
      send = false;
    } else if (read && now >= lastRead + 50) {
      update = { kind: "read" };
    } else {
      request();
      return;
    }
    read = false;
    lastRead = now;
    inFlight = true;
    try {
      const peers = await exchange(update);
      if (!stopped) known = peers.slice(0, 24);
    } catch {
      known = [];
    } finally {
      inFlight = false;
      if (!stopped) {
        redraw();
        request();
      }
    }
  }

  // Hash once per changed source, throttled while typing. A mismatch keeps
  // the participant visible but suppresses precise positions until convergence.
  async function identify() {
    hashTimer = undefined;
    const version = generation;
    lastHash = performance.now();
    if (stopped || !source) return;
    try {
      const bytes = new TextEncoder().encode(source());
      const value = await crypto.subtle.digest("SHA-256", bytes);
      if (stopped || version !== generation) return;
      digest = Array.from(new Uint8Array(value, 0, 16));
      publish();
      redraw();
    } catch {
      // Cursor tracking is optional. Never interrupt edits or saves.
    }
  }

  function update(key: string | number, text: () => string, ends: Ends | null) {
    if (stopped) return;
    if (key !== revision) {
      revision = key;
      generation++;
      digest = undefined;
      source = text;
      hashTimer ??= window.setTimeout(identify, Math.max(0, lastHash + 90 - performance.now()));
    }
    endpoints = ends;
    publish();
  }

  // A stationary caret must reappear once the new revision is known,
  // even when there is no subsequent selectionchange event.
  function publish() {
    if (!share) return;
    const ends = endpoints;
    const next =
      digest && ends ? { revision: digest, anchor: ends.anchor, focus: ends.focus } : null;
    if (
      next?.anchor === selection?.anchor &&
      next?.focus === selection?.focus &&
      next?.revision === selection?.revision
    )
      return;
    selection = next;
    send = true;
    request();
  }

  function peers(length: number, composing: boolean): Participant[] {
    return known.map((peer) => {
      const s = peer.selection;
      if (!composing && peer.legacy != null && peer.legacy <= length) {
        return { ...peer, selection: { revision: [], anchor: peer.legacy, focus: peer.legacy } };
      }
      if (
        !s ||
        !digest ||
        composing ||
        s.anchor > length ||
        s.focus > length ||
        !digest.every((b, i) => s.revision[i] === b)
      )
        return { ...peer, selection: null };
      return peer;
    });
  }

  const heartbeat = setInterval(() => {
    send = share;
    read = !share;
    request();
  }, 2000);
  request();
  return {
    update,
    peers,
    changed() {
      read = true;
      request();
    },
    stop() {
      if (stopped) return;
      stopped = true;
      clearInterval(heartbeat);
      clearTimeout(queued);
      clearTimeout(hashTimer);
      if (share) void exchange({ kind: "leave" }).catch(() => {});
    },
  };
}
