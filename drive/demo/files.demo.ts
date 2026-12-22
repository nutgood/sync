import { execFileSync } from "node:child_process";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { unzipSync } from "fflate";
import { expect, register, test } from "../tests/fixtures";
import { button, bytes, dialog, field, heading, open, sync } from "../tests/actions";
import {
  chapter,
  close,
  enter,
  folder,
  hit,
  home,
  more,
  pick,
  point,
  prepare,
  tap,
  type,
  wait,
} from "./film";

const take = chapter(2, "Files and folders");
const kit = "Field kit";
const report = "Briefing.txt";
const route = "Route.txt";
const one = "Meet at the boat ramp at sunrise.";
const two = "Meet at the north gate at seven.";
const three = "Meet at the ranger station at eight.";
const audio = "Calibration.wav";
const video = "Waveform.webm";

// Generate an actual signal and its companion scope trace from scratch.
// The screencast is narrated, so sample playback stays off the soundtrack.
async function signals(dir: string) {
  const wav = join(dir, audio);
  const webm = join(dir, video);
  const ffmpeg = (...args: string[]) => execFileSync("ffmpeg", ["-nostdin", "-v", "error", "-y", ...args]);
  ffmpeg(
    "-f",
    "lavfi",
    "-i",
    "aevalsrc=0.37*sin(2*PI*220*t+5*sin(4*t))*(0.7+0.3*cos(5*t))+0.21*sin(2*PI*330*t):s=48000:d=9",
    "-af",
    "afade=in:d=0.1,afade=out:st=8:d=1",
    wav,
  );
  ffmpeg(
    "-i",
    wav,
    "-filter_complex",
    "[0:a]volume=1.5,showwaves=s=960x540:mode=cline:colors=0x65E8CE:r=25:draw=full,format=rgb24," +
      "lutrgb=r=val+9:g=val+27:b=val+49,drawgrid=w=60:h=60:c=0x7DBFF4@0.14,format=yuv420p[v]",
    "-map",
    "[v]",
    "-c:v",
    "libvpx-vp9",
    "-deadline",
    "realtime",
    "-cpu-used",
    "6",
    "-threads",
    "3",
    "-b:v",
    "1M",
    webm,
  );
  return [
    { name: audio, mimeType: "audio/wav", buffer: await readFile(wav) },
    { name: video, mimeType: "video/webm", buffer: await readFile(webm) },
  ];
}

async function uploadFolder(page: Page, dir: string) {
  await tap(page, "More upload options");
  const chooser = page.waitForEvent("filechooser");
  await pick(page, "Upload folder");
  await (await chooser).setFiles(dir);
  await expect(page.locator(".transfer")).toHaveCount(0);
}

async function play(page: Page, kind: "audio" | "video") {
  const el = dialog(page).locator(kind);
  await expect(el).toBeVisible();
  await expect.poll(() => el.evaluate((v: HTMLMediaElement) => v.readyState)).toBeGreaterThan(1);
  await point(el, kind === "audio" ? 0.08 : 0.5);
  if (kind === "audio") await el.click({ position: { x: 25, y: 25 } });
  else await el.click();
  await expect.poll(() => el.evaluate((v: HTMLMediaElement) => v.currentTime)).toBeGreaterThan(0.6);
}

test("02 · Files and folders · Manage an expedition", async ({ page, drive }, info) => {
  await prepare(page);
  const tree = info.outputPath("Readings");
  const morning = join(tree, "Morning");
  await mkdir(morning, { recursive: true });
  const files = await signals(info.outputDir);
  await writeFile(join(morning, "Lake.csv"), "time,temperature\n06:15,14\n06:30,15\n");
  await register(page, drive.setup, "robin");
  await tap(page, "Add sample files");
  await expect(open(page, "Travel plans")).toBeVisible();
  await expect(page.locator(".transfer")).toHaveCount(0);
  await sync(page);

  await take(
    1,
    "Organize a field kit",
    "Create a folder for the expedition. Inside it, upload two files together, a calibration tone and a video of its waveform.",
    page,
    async () => {
      await folder(page, kit);
      await enter(page, kit);
      await expect(heading(page, kit)).toBeVisible();
      const choice = page.waitForEvent("filechooser");
      await tap(page, "Upload");
      await (await choice).setFiles(files);
      await expect(open(page, video)).toBeVisible();
      await expect(open(page, audio)).toBeVisible();
      await expect(page.locator(".transfer")).toHaveCount(0);
    },
  );
  await take(
    2,
    "Play media locally",
    "These are real media files. The browser decrypts the audio and video, then passes them to its own player.",
    page,
    async () => {
      await enter(page, audio);
      await play(page, "audio");
      await wait(880);
      await close(page);
      await enter(page, video);
      await play(page, "video");
      await wait(1500);
    },
  );
  await take(
    3,
    "Sort and inspect",
    "Switch to a list and sort by size. Details identifies the file, its space, your access level, and the current version.",
    page,
    async () => {
      await close(page);
      await tap(page, "List view");
      await tap(page, "Sort by Name");
      await hit(page.getByRole("menuitemradio", { name: "Size", exact: true }));
      await expect(button(page, "Sort by Size")).toBeVisible();
      await more(page, audio, "Details");
      await expect(dialog(page)).toContainText("audio/wav");
      await expect(dialog(page)).toContainText("Version");
      await point(dialog(page).getByText("Item ID"));
    },
  );
  await take(
    4,
    "Download a selection",
    "Select both files and download a zip. We unpack it and compare both files, byte for byte, with the originals.",
    page,
    async () => {
      await close(page);
      for (const f of files) await hit(field(page, "Select " + f.name));
      const zip = await bytes(page, () => tap(page, "Download selected"));
      const unpacked = unzipSync(zip.data);
      expect(Object.keys(unpacked).sort()).toEqual([audio, video]);
      for (const f of files) expect(Buffer.from(unpacked[f.name]).equals(f.buffer)).toBe(true);
      await wait(730);
      if (await button(page, "Clear selection").isVisible()) await tap(page, "Clear selection");
      await tap(page, "Grid view");
    },
  );
  await take(
    5,
    "Upload a directory",
    "Now upload a whole directory. The readings folder contains a morning folder and a spreadsheet with two measurements.",
    page,
    async () => {
      await uploadFolder(page, tree);
      await expect(open(page, "Readings")).toBeVisible();
      await enter(page, "Readings");
      await enter(page, "Morning");
      await enter(page, "Lake.csv");
      await expect(dialog(page).getByRole("cell", { name: "06:30" })).toBeVisible();
    },
  );
  await close(page);
  await home(page);
  await enter(page, kit);
  await writeFile(join(morning, "Lake.csv"), "should not replace the first file");
  await writeFile(join(morning, "Ridge.csv"), "time,temperature\n07:15,12\n");
  await take(
    6,
    "Retry without overwriting",
    "The second upload includes a new ridge reading. Drive reuses the folders and lists the lake file it skipped to protect the original.",
    page,
    async () => {
      await uploadFolder(page, tree);
      await expect(page.getByRole("alert")).toContainText("1 file was skipped");
      await hit(page.locator("summary").filter({ hasText: "skipped" }));
      await expect(page.getByRole("alert")).toContainText("Readings/Morning/Lake.csv");
      await wait(800);
      await tap(page, "Dismiss skipped files");
    },
  );
  await take(
    7,
    "Check the directory archive",
    "Download the directory with its subfolders. The archive contains both readings, and the lake data still matches the first upload.",
    page,
    async () => {
      const zip = await bytes(page, () => more(page, "Readings", "Download ZIP"));
      const contents = unzipSync(zip.data);
      expect(Buffer.from(contents["Readings/Morning/Lake.csv"]).toString()).toContain("06:30,15");
      expect(Buffer.from(contents["Readings/Morning/Ridge.csv"]).toString()).toContain("07:15,12");
      await enter(page, "Readings");
      await enter(page, "Morning");
      await expect(open(page, "Ridge.csv")).toBeVisible();
      await expect(open(page, "Lake.csv")).toBeVisible();
    },
  );
  await home(page);
  await enter(page, kit);
  await take(
    8,
    "Create a text file",
    "The team needs a meeting point. Write a short briefing directly in Drive and save the first version.",
    page,
    async () => {
      await tap(page, "More upload options");
      await pick(page, "New text file");
      await type(page, "Name", report, 60);
      await type(page, "Contents", one);
      await tap(page, "Create file");
      await expect(open(page, report)).toBeVisible();
    },
  );
  await sync(page);
  await take(
    9,
    "Save a revision",
    "Change the meeting point to the north gate. Saving creates a new version of the file with the same identity.",
    page,
    async () => {
      await enter(page, report);
      await tap(page, "Edit");
      await type(page, "Contents", two, 54);
      await tap(page, "Save version");
      await expect(dialog(page)).toHaveCount(0);
    },
  );
  await sync(page);
  await take(
    10,
    "Restore the first draft",
    "The boat ramp was right after all. Restore the earlier version from history and reopen the briefing to check it.",
    page,
    async () => {
      await more(page, report, "Version history");
      await expect(dialog(page).locator(".activity-row")).toHaveCount(2);
      await wait(850);
      await tap(page, "Restore", 680);
      await tap(page, "Confirm restore");
      await expect(dialog(page)).toHaveCount(0);
      await enter(page, report);
      await expect(dialog(page).locator("pre")).toHaveText(one);
    },
  );
  await close(page);
  const change = { name: report, mimeType: "text/plain", buffer: Buffer.from(three) };
  await take(
    11,
    "Make replacement explicit",
    "An ordinary upload with the same name stops here. To replace the briefing deliberately, use Upload new version on that file.",
    page,
    async () => {
      const first = page.waitForEvent("filechooser");
      await tap(page, "Upload");
      await (await first).setFiles(change);
      await expect(page.getByRole("alert")).toBeVisible();
      await wait(770);
      await tap(page, "Dismiss error");
      const second = page.waitForEvent("filechooser");
      await more(page, report, "Upload new version");
      await (await second).setFiles(change);
      await expect(page.locator(".transfer")).toHaveCount(0);
      await enter(page, report);
      await expect(dialog(page).locator("pre")).toHaveText(three);
    },
  );
  await close(page);
  await take(
    12,
    "Rename and star",
    "Give the file a shorter name and add a star. The star stays with the file when we move it to another folder.",
    page,
    async () => {
      await more(page, report, "Rename");
      await type(page, "Name", route, 70);
      await tap(page, "Rename");
      await more(page, route, "Add star");
      await expect(page.locator(".entry .starred")).toHaveCount(1);
    },
  );
  await take(
    13,
    "Move within the drive",
    "Move the route into Travel plans. Shared folders have separate encryption keys, so the picker offers destinations within the current drive.",
    page,
    async () => {
      await more(page, route, "Move");
      await hit(dialog(page).getByRole("button", { name: "Travel plans" }));
      await tap(page, "Move here");
      await expect(open(page, route)).toHaveCount(0);
      await tap(page, "Starred");
      await expect(open(page, route)).toBeVisible();
    },
  );
  await take(
    14,
    "Recent and search",
    "Recent collects updated files. Search matches names locally, even inside folders. The search term stays in this browser.",
    page,
    async () => {
      await tap(page, "Recent");
      await expect(open(page, route)).toBeVisible();
      await type(page, "Search files and folders", "ROUTE", 145);
      await expect(heading(page, "Search results")).toBeVisible();
      await expect(page.locator(".entry")).toHaveCount(1);
      await enter(page, route);
      await expect(dialog(page).locator("pre")).toHaveText(three);
    },
  );
  await take(
    15,
    "Move to trash",
    "Move the file to Trash. Its name disappears from normal searches, but the file can still be restored.",
    page,
    async () => {
      await close(page);
      await more(page, route, "Move to trash");
      await tap(page, "Move to trash");
      await expect(open(page, route)).toHaveCount(0);
      await tap(page, "Trash");
      await expect(heading(page, "Trash")).toBeVisible();
      await point(button(page, "More actions for " + route));
    },
  );
  const recovered = "Ranger station.txt";
  await take(
    16,
    "Restore under a new name",
    "Restore the route under a different name. Drive puts it back in Travel plans. A final download verifies the new meeting point.",
    page,
    async () => {
      await more(page, route, "Restore as…");
      await type(page, "Name", recovered);
      await tap(page, "Restore");
      await expect(heading(page, "Trash is empty")).toBeVisible();
      await home(page);
      await enter(page, "Travel plans");
      const saved = await bytes(page, () => more(page, recovered, "Download"));
      expect(saved.name).toBe(recovered);
      expect(saved.data.toString()).toBe(three);
      await enter(page, recovered);
      await expect(dialog(page).locator("pre")).toHaveText(three);
    },
  );
  await close(page);
  await sync(page);
});
