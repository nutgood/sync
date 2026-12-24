import { execFileSync, spawnSync } from "node:child_process";
import { statSync } from "node:fs";
import { basename } from "node:path";
import type { Page } from "@playwright/test";
import { expect, register, test } from "./fixtures";
import { button, createLink, field, open } from "./actions";
import { split } from "./split";

type Span = [number, number];
declare global { interface Window { requestedMedia: (Span|null)[] } }

// Record the actual requests to the encrypted reader, including any
// accidental whole-file fallback. Never log link URLs or account data.
async function observe(page: Page) {
  await page.addInitScript(() => {
    window.requestedMedia = [];
    for (const proto of [Worker.prototype, MessagePort.prototype]) {
      proto.postMessage = new Proxy(proto.postMessage, {
        apply(send, receiver, args) {
          const [message] = args;
          if (message?.request?.op === "read" && message.preview === "previews")
            window.requestedMedia.push(message.request.range ?? null);
          return Reflect.apply(send, receiver, args);
        }
      });
    }
  });
}

async function play(page: Page, size: number) {
  const video = page.locator("video");
  await expect(video).toBeVisible();
  await expect(video).toHaveAttribute("src", /^\/\.drive-media\/[a-f0-9]{32}$/);
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.readyState)).toBeGreaterThan(0);
  await video.evaluate((v: HTMLVideoElement) => { void v.play(); });
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(0.05);
  const first = await page.evaluate(() => window.requestedMedia.slice());
  expect(first.length).toBeGreaterThan(0);
  expect(first).not.toContain(null);
  const total = (spans: (Span|null)[]) => spans.reduce((sum,r) => sum + (r ? r[1]-r[0] : size),0);
  expect(total(first)).toBeLessThan(size / 2);
  const seconds = await video.evaluate((v: HTMLVideoElement) => {
    v.currentTime = v.duration * .85;
    return v.duration * .85;
  });
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) =>
    !v.seeking && v.readyState >= 2 ? v.currentTime : 0)).toBeGreaterThan(seconds);
  await video.evaluate((v: HTMLVideoElement) => v.pause());
  const ranges = await page.evaluate(() => window.requestedMedia.slice());
  expect(ranges).not.toContain(null);
  expect(ranges.some(r => r && r[0] > size * .7 && r[0] < size * .95)).toBe(true);
  expect(ranges.every(r => r && r[1] - r[0] <= 4 * 1024 * 1024)).toBe(true);
  expect(total(ranges)).toBeLessThan(size);
  console.log(JSON.stringify({size,firstFrameBytes:total(first),throughSeekBytes:total(ranges),requests:ranges.length}));
}

test("play and seek a large encrypted file in Drive and a fresh view-only link", async ({drive,page,browser}, info) => {
  test.setTimeout(240000);
  let path = process.env.DRIVE_TEST_WEBM;
  if (!path) {
    test.skip(spawnSync("ffmpeg",["-version"]).status !== 0,"Requires ffmpeg or a large seekable DRIVE_TEST_WEBM fixture");
    const part = info.outputPath("part.webm");
    path = info.outputPath("ranges.webm");
    execFileSync("ffmpeg",["-v","error","-f","lavfi","-i","testsrc2=duration=6:size=1280x720:rate=24",
      "-an","-c:v","libvpx","-b:v","4800k","-deadline","realtime","-cpu-used","6","-threads","4","-g","24","-y",part]);
    execFileSync("ffmpeg",["-v","error","-stream_loop","47","-i",part,"-an","-map","0:v","-c:v","copy","-y",path]);
  }
  const size = statSync(path).size;
  expect(size).toBeGreaterThan(128 * 1024 * 1024);
  const name = basename(path);
  await observe(page);
  await register(page,drive.setup);
  await field(page,"Select files to upload").setInputFiles(path);
  await expect(open(page,name)).toBeVisible({timeout:90000});
  await expect(page.locator(".transfer")).toHaveCount(0,{timeout:90000});
  await open(page,name).click();
  await play(page,size);
  await button(page,"Close").click();
  const link = await createLink(page,name);
  const guest = await browser.newPage();
  try {
    await observe(guest);
    await guest.goto(link);
    await play(guest,size);
  } finally { await guest.close(); }
});

test("a separate Sync origin serves authenticated ranges for an MP4 with its index at the end", async ({page,request}, info) => {
  test.setTimeout(180000);
  test.skip(!process.env.DRIVE_WEB_BIN, "Requires a separate Drive web server");
  test.skip(!await page.evaluate(() => document.createElement("video").canPlayType('video/mp4; codecs="avc1.42E01E"')),
    "This browser build does not include H.264 playback");
  test.skip(!spawnSync("ffmpeg",["-v","error","-encoders"],{encoding:"utf8"}).stdout?.includes(" libx264 "),
    "Requires ffmpeg with libx264");
  const part = info.outputPath("part.mp4"), path = info.outputPath("recording.mp4");
  execFileSync("ffmpeg",["-v","error","-f","lavfi","-i","testsrc2=duration=6:size=1280x720:rate=24",
    "-an","-c:v","libx264","-preset","ultrafast","-profile:v","baseline","-b:v","5000k","-g","24","-y",part]);
  execFileSync("ffmpeg",["-v","error","-stream_loop","30","-i",part,"-an","-map","0:v","-c:v","copy","-y",path]);
  const {app,api,server,cleanup} = await split();
  try {
    const worker = await request.get(app+"/drive-media.js");
    expect(worker.status()).toBe(200);
    expect(worker.headers()["cache-control"]).toBe("no-store");
    expect((await request.get(api+"/admin/drive-media.js")).status()).toBe(404);
    await observe(page);
    await register(page,server.setup);
    await field(page,"Select files to upload").setInputFiles(path);
    await expect(open(page,basename(path))).toBeVisible({timeout:90000});
    await expect(page.locator(".transfer")).toHaveCount(0,{timeout:90000});
    await open(page,basename(path)).click();
    await play(page,statSync(path).size);
    const src = await page.locator("video").getAttribute("src");
    // A normal fetch, even from this tab, isn't an audio/video element.
    expect(await page.evaluate(async url => (await fetch(url)).status,src!)).toBe(404);
    await button(page,"Close").click();
    await expect(page.locator("video")).toHaveCount(0);
    await page.reload();
    await expect(open(page,basename(path))).toBeVisible();
  } finally { await cleanup(); }
});
