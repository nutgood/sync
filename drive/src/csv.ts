// The text preview already normalizes CRLF and CR. Parse records without
// treating embedded commas, newlines or escaped quotes as field boundaries.
// Limit cells as we go, even for a file made entirely of commas or newlines.
export function csvTable(text: string, maxRows = 200, maxColumns = 32) {
  if (!text.length) return null;
  const rows: string[][] = [];
  let columns = 0;
  let clipped = false;
  let i = 0;
  while (i < text.length && rows.length < maxRows) {
    const row: string[] = [];
    while (true) {
      const quoted = text[i] === '"';
      if (quoted) i++;
      const start = i;
      if (quoted) {
        while (true) {
          i = text.indexOf('"',i);
          if (i < 0) return null;
          if (text[i+1] !== '"') break;
          i += 2;
        }
      } else {
        while (i < text.length && text[i] !== ',' && text[i] !== '\n') {
          if (text[i] === '"') return null;
          i++;
        }
      }
      if (row.length < maxColumns) {
        const value = text.slice(start,i);
        row.push(quoted ? value.replaceAll('""','"') : value);
      } else clipped = true;
      if (quoted) i++;
      if (i === text.length) break;
      const separator = text[i++];
      if (separator === '\n') break;
      if (separator !== ',') return null;
    }
    rows.push(row);
    columns = Math.max(columns,row.length);
  }
  return {rows,columns,clipped:clipped || i < text.length};
}
