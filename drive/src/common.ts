import type { Entry, Id } from "./types";
import { playbackType } from "./playback";
import { importFormat } from "./office/formats";
import { syntax } from "./reader/text";
import { packageType } from "./reader/packed";
export function readable(bytes: number | null | undefined) {
  return formatBytes(bytes, ["B", "KB", "MB", "GB", "TB", "PB"]);
}

// Operator-facing values use the same binary units as deployment settings.
export function binarySize(bytes: number | null | undefined) {
  return formatBytes(bytes, ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"]);
}

function formatBytes(bytes: number | null | undefined, units: string[]) {
  if (bytes == null) return "—";
  let i = 0;
  while (bytes >= 1024 && i < units.length - 1) { bytes /= 1024; i++; }
  return new Intl.NumberFormat(undefined, { maximumFractionDigits: i ? 1 : 0 }).format(bytes) + " " + units[i];
}

export function date(ms: number | null, time = false) {
  if (!ms) return "—";
  return new Date(ms).toLocaleString(undefined, { dateStyle: "medium", timeStyle: time ? "short" : undefined });
}

/** Direct grants have their own history boundary. Follow an inherited grant up the tree. */
export function grantHistory(history: boolean | null) {
  if (history === undefined) return "Earlier access is unknown.";
  if (history === null) return "History depends on the parent folder.";
  return history ? "Includes the earlier versions the person who shared it could open." : "This grant excludes earlier versions.";
}

/** Says what a service keeps through a parent folder after its own grant here. */
export function laterAccess({ above, expires }: { above: { role: string; expires: number } | null; expires: number }, now: number) {
  if (!above || above.expires <= now) return "";
  const access = (above.role === "writer" ? "write" : "view") + " access until " + date(above.expires, true);
  return expires > now ? "Then the parent folder gives it " + access + "."
    : "Not updated yet. The parent folder gives it " + access + " once Drive finishes syncing.";
}

export function short(id: Id) { return id.slice(0, 6) + "…" + id.slice(-5); }

export function saveBlob(data: Blob, name: string) {
  const a = document.createElement("a");
  const url = URL.createObjectURL(data);
  a.href = url;
  a.download = name.replace(/[\\/\0-\x1f\u202a-\u202e\u2066-\u2069]/g, "_");
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 30_000);
}

export function fileType(item: Pick<Entry, "kind" | "media" | "name">) {
  if (item.kind === "folder") return "folder";
  if (item.kind === "document") return "document";
  const legacy = importFormat(item);
  if (legacy) return legacy.destination==="odt" ? "word" : legacy.destination==="ods" ? "sheet" : "slides";
  const type = item.media?.split(";")[0].toLowerCase() || "";
  if (/^image\/(jpeg|png|gif|webp|avif|bmp)$/.test(type)) return "image";
  const format = playbackType(item.name, type);
  if (format) return format.startsWith("video/") ? "video" : "audio";
  if (type === "application/pdf" || /\.pdf$/i.test(item.name)) return "pdf";
  const pack=packageType(item);
  if (/\.(docx?|odt|pages)$/i.test(item.name)) return "word";
  if (/\.(pptx?|odp)$/i.test(item.name) || pack==="iwork" && /\.key$/i.test(item.name)) return "slides";
  if (type === "text/csv" || type==="text/tab-separated-values" || /\.(csv|tsv|xlsx?|numbers|ods)$/i.test(item.name)) return "sheet";
  if (pack==="epub" || pack==="cbz")return "book";
  if (pack==="zip" || /\.(tar|gz|bz2|7z|rar|xz)$/i.test(item.name)) return "archive";
  const source=syntax(item);
  if(source) return source;
  if (type.startsWith("text/")) return "text";
  return "file";
}
