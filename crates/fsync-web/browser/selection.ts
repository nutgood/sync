/** Limits keep one small-file selection below the upload group's byte budget. */
export const smallFileLimit = 256 * 1024;
export const maxBatchFiles = 24;

// Small reads can share a browser connection pool. A large file uses
// the entire adaptive chunk window by itself.
export const smallReadWindow = 6;

// Only group consecutive siblings. Directory creation, replacements
// and conflict policy stay with the application.
export function smallSiblings(
  files: readonly { file: File; path: readonly string[] }[], start: number,
) {
  const { path } = files[start];
  const siblings: File[] = [];
  let size=0;
  for (let i=start; i<files.length && siblings.length<maxBatchFiles; i++) {
    const next=files[i];
    if (next.file.size>smallFileLimit || size+next.file.size>1792*1024 ||
        next.path.length!==path.length || path.some((p,j)=>p!==next.path[j])) break;
    siblings.push(next.file);
    size+=next.file.size;
  }
  return siblings;
}
