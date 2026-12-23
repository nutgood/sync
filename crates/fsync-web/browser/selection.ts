/** Limits keep one small-file selection below the upload group's byte budget. */
export const smallFileLimit = 256 * 1024;
export const maxBatchFiles = 24;

// Many small downloads can overlap network round trips and share durable
// cache commits. Keep the original six-file byte ceiling and bound the
// number of simultaneous sinks separately (including empty files).
export const smallReadWindow = 24;
export const smallReadBudget = 6 * smallFileLimit;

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
