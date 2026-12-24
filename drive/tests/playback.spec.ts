import { execFileSync, spawnSync } from "node:child_process";
import { statSync } from "node:fs";
import { basename } from "node:path";
import type { Page } from "@playwright/test";
import { expect, register, test } from "./fixtures";
import { button, createLink, field, open, sync } from "./actions";
import { split } from "./split";
import { observe, type Span } from "./preview-reads";

async function startVideo(page:Page) {
  const video=page.locator("video");
  await expect(video).toBeVisible();
  await video.evaluate((element:HTMLVideoElement)=>{element.muted=true;return element.play();});
  await expect.poll(()=>video.evaluate((element:HTMLVideoElement)=>element.currentTime)).toBeGreaterThan(.05);
  await video.evaluate((element:HTMLVideoElement)=>element.pause());
}

test("small media stays playable in browsers without service workers", async ({drive,page},info)=>{
  test.skip(spawnSync("ffmpeg",["-version"]).status!==0,"Requires ffmpeg");
  await observe(page);
  await page.addInitScript(()=>Object.defineProperty(navigator,"serviceWorker",{value:undefined}));
  const path=info.outputPath("motion.webm");
  execFileSync("ffmpeg",["-v","error","-f","lavfi","-i","testsrc2=duration=2:size=320x240:rate=15",
    "-an","-c:v","libvpx","-deadline","realtime","-y",path]);
  await register(page,drive.setup);
  await field(page,"Select files to upload").setInputFiles(path);
  await open(page,basename(path)).click();
  await expect(page.locator("video")).toHaveAttribute("src",/^blob:/);
  await startVideo(page);
  expect(await page.evaluate(()=>window.requestedRanges)).toEqual([[0,statSync(path).size]]);
  await button(page,"Close").click();
  await expect(page.locator("video")).toHaveCount(0);
});

test("MOV and Matroska use native tracks and streaming survives a hard reload",async({drive,page,browserName},info)=>{
  test.skip(browserName!=="chromium","Chromium supports a hard reload through CDP");
  test.skip(!spawnSync("ffmpeg",["-v","error","-encoders"],{encoding:"utf8"}).stdout?.includes(" libx264 "),"Requires ffmpeg with libx264");
  const files=[info.outputPath("coast.mov"),info.outputPath("bay.mkv")];
  for(const path of files) {
    execFileSync("ffmpeg",["-v","error","-f","lavfi","-i","testsrc2=duration=2:size=320x240:rate=15",
      "-an","-c:v",path.endsWith(".mov")?"libx264":"libvpx","-threads","2","-y",path]);
  }
  await observe(page);
  await register(page,drive.setup);
  await field(page,"Select files to upload").setInputFiles(files);
  await expect(open(page,"coast.mov")).toBeVisible();
  await expect(open(page,"bay.mkv")).toBeVisible();
  await sync(page);
  const hints=await page.evaluate(()=>["video/quicktime","video/x-matroska"].map(t=>document.createElement("video").canPlayType(t)));
  console.log("MOV and Matroska type hints",JSON.stringify(hints));
  for(const name of ["coast.mov","bay.mkv","coast.mov"]){
    if(name==="bay.mkv"){
      const dev=await page.context().newCDPSession(page);
      await Promise.all([page.waitForEvent("load"),dev.send("Page.reload",{ignoreCache:true})]);
      await dev.detach();
    }
    await open(page,name).click();
    await expect(page.locator("video")).toHaveAttribute("src",/^\/\.drive-media\//);
    await startVideo(page);
    await button(page,"Close").click();
  }
});

async function play(page: Page, size: number, pause=0) {
  const video = page.locator("video");
  await expect(video).toBeVisible();
  await expect(video).toHaveAttribute("src", /^\/\.drive-media\/[a-f0-9]{32}$/);
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.readyState)).toBeGreaterThan(0);
  await video.evaluate((v: HTMLVideoElement) => { void v.play(); });
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(0.05);
  const first = await page.evaluate(() => window.requestedRanges.slice());
  expect(first.length).toBeGreaterThan(0);
  expect(first).not.toContain(null);
  const total = (spans: (Span|null)[]) => spans.reduce((sum,r) => sum + (r ? r[1]-r[0] : size),0);
  expect(total(first)).toBeLessThan(size / 2);
  if(pause>0){
    // Optional long-running coverage for engines that retire idle workers.
    await video.evaluate((v:HTMLVideoElement)=>v.pause());
    await page.waitForTimeout(pause);
    await video.evaluate((v:HTMLVideoElement)=>{void v.play();});
  }
  const seconds = await video.evaluate((v: HTMLVideoElement) => {
    v.currentTime = v.duration * .85;
    return v.duration * .85;
  });
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) =>
    !v.seeking && v.readyState >= 2 ? v.currentTime : 0)).toBeGreaterThan(seconds);
  await video.evaluate((v: HTMLVideoElement) => v.pause());
  const ranges = await page.evaluate(() => window.requestedRanges.slice());
  expect(ranges).not.toContain(null);
  expect(ranges.some(r => r && r[0] > size * .7 && r[0] < size * .95)).toBe(true);
  expect(ranges.every(r => r && r[1] - r[0] <= 4 * 1024 * 1024)).toBe(true);
  expect(total(ranges)).toBeLessThan(size);
  console.log(JSON.stringify({size,firstFrameBytes:total(first),throughSeekBytes:total(ranges),requests:ranges.length}));
}

test("play and seek a large encrypted file in Drive and a fresh view-only link", async ({drive,page,browser}, info) => {
  const pause=Number(process.env.DRIVE_TEST_MEDIA_PAUSE_MS??0);
  test.setTimeout(240000+pause);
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
  await play(page,size,pause);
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
