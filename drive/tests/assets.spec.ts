import { readFile, readdir } from "node:fs/promises";
import { get, type IncomingHttpHeaders } from "node:http";
import { brotliDecompressSync, gunzipSync } from "node:zlib";
import { expect, test } from "./fixtures";

// Keep the HTTP bytes intact. Fetch and browser APIs decompress responses.
function asset(url: string, encoding: string) {
  return new Promise<{headers:IncomingHttpHeaders; body:Buffer; status:number | undefined}>((done,fail) => {
    get(url,{headers:{"Accept-Encoding":encoding}},res => {
      const chunks:Buffer[] = [];
      res.on("data",part => chunks.push(part));
      res.on("error",fail);
      res.on("end",() => done({headers:res.headers,body:Buffer.concat(chunks),status:res.statusCode}));
    }).on("error",fail);
  });
}

test("compressed scripts, styles and WASM match the final files byte for byte",async ({drive}) => {
  const files = (await readdir("dist/assets")).filter(name => /\.(js|wasm|css)$/.test(name));
  expect(files.some(name => name.endsWith(".wasm"))).toBe(true);
  for (const file of files) {
    const expected = await readFile("dist/assets/"+file);
    const url = drive.origin+"/assets/"+file;
    const br = await asset(url,"gzip, deflate, br");
    expect(br.headers["content-encoding"]).toBe("br");
    expect(br.headers.vary).toContain("Accept-Encoding");
    expect(br.headers["cache-control"]).toContain("immutable");
    expect(brotliDecompressSync(br.body).equals(expected)).toBe(true);
    const gzip = await asset(url,"br;q=0.1, GZIP;q=0.9");
    expect(gzip.headers["content-encoding"]).toBe("gzip");
    expect(gunzipSync(gzip.body).equals(expected)).toBe(true);
    const raw = await asset(url,"gzip;q=0, br;q=0");
    expect(raw.headers["content-encoding"]).toBeUndefined();
    expect(raw.body.equals(expected)).toBe(true);
    expect((await asset(url+".gz","gzip")).status).toBe(404);
    expect((await asset(url+".br","br")).status).toBe(404);
  }
});
