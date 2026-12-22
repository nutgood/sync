// This is the video frame around the recordings. It never runs in Drive.
import { chromium } from "@playwright/test";
import { readFileSync, writeFileSync, readdirSync, existsSync } from "node:fs";
import { resolve } from "node:path";

const root = process.env.DRIVE_FILM;
if (!root) throw new Error("Set DRIVE_FILM to the recording directory.");
const video = resolve(root, "scenes");
const src = (file, mime = "font/woff2") =>
  "data:" + mime + ";base64," + readFileSync(file).toString("base64");
const face = (name) =>
  src("./node_modules/@fontsource-variable/" + name + "/files/" + name + "-latin-wght-normal.woff2");
const mark = src("src/art/mark.svg", "image/svg+xml");
const html = (text) => text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
const fonts =
  "@font-face{font-family:Inter;font-weight:100 900;src:url(" +
  face("inter") +
  ")}" +
  "@font-face{font-family:Manrope;font-weight:200 800;src:url(" +
  face("manrope") +
  ")}";
const box = {
  wide: [60, 86, 1800, 900],
  detail: [60, 86, 1800, 900],
  board: [60, 86, 1800, 900],
  host: [94, 134, 1232, 852],
  phone: [1358, 134, 468, 852],
};
const browser = await chromium.launch({
  executablePath: process.env.DRIVE_BROWSER_PATH || process.env.CHROMIUM_PATH,
});
try {
  const page = await browser.newPage({ viewport: { width: 1920, height: 1080 }, deviceScaleFactor: 1 });
  for (const folder of readdirSync(video).sort()) {
    if (process.env.FILM_SCENES && !new RegExp(process.env.FILM_SCENES).test(folder)) continue;
    const dir = resolve(video, folder);
    if (!existsSync(dir + "/take.json")) continue;
    const take = JSON.parse(readFileSync(dir + "/take.json", "utf8"));
    const panes = take.panes.map(({ size, label }, i) => {
      let [x, y, w, h] = size === "pair" ? [60 + i * 920, 134, 880, 852] : box[size];
      return { x, y, w, h, label };
    });
    const cutouts = panes
      .map(
        ({ x, y, w, h }) =>
          '<rect x="' + x + '" y="' + y + '" width="' + w + '" height="' + h + '" rx="17" fill="black"/>',
      )
      .join("");
    let labels = "";
    for (const [i, p] of panes.entries()) {
      if (!p.label) continue;
      labels +=
        '<div class="label" style="left:' +
        p.x +
        "px;width:" +
        p.w +
        'px"><i class="d' +
        i +
        '"></i>' +
        html(p.label) +
        "</div>";
    }
    const style =
      fonts +
      `
      *{box-sizing:border-box} body{margin:0;font:500 26px Inter;letter-spacing:-.45px;color:white}
      svg{position:absolute;inset:0}
      header{position:absolute;inset:0 60px auto;display:flex;align-items:center;height:86px;gap:17px}
      header img{width:39px;height:39px} b{font-family:Manrope;letter-spacing:-1.8px;font-size:30px;font-weight:800}
      b em{font-weight:550;font-style:normal}
      .line{height:26px;border-right:1px solid #577399;margin:0 13px}
      .number{font-size:21px;font-weight:700;color:#88daf5;letter-spacing:1.4px}
      h1{font-size:27px;letter-spacing:-.6px;margin:0;font-weight:600;color:#e1edff}
      .topic{margin-left:auto;font-size:25px;letter-spacing:-.45px;color:#c5d6ef;font-weight:470}
      .label{position:absolute;top:74px;height:60px;display:flex;align-items:center;justify-content:center;
        gap:13px;color:#f5f9ff;letter-spacing:-.28px;font-size:23px;font-weight:570}
      .label i{width:12px;height:12px;background:#72baff;border-radius:50%}
      .label i.d1{background:#67e6c5}
    `;
    await page.setContent(
      "<!doctype html><meta charset=utf-8><style>" +
        style +
        "</style>" +
        '<svg width="1920" height="1080" viewBox="0 0 1920 1080"><defs>' +
        '<linearGradient id="navy" x2=".83" y2="1"><stop stop-color="#0e2747"/><stop offset=".49" stop-color="#0b1b35"/><stop offset="1" stop-color="#0c1730"/></linearGradient>' +
        '<mask id="screens"><rect width="1920" height="1080" fill="white"/>' +
        cutouts +
        "</mask></defs>" +
        '<rect width="1920" height="1080" fill="url(#navy)" mask="url(#screens)"/></svg>' +
        '<header><img src="' +
        mark +
        '"><b><em>Drive</em></b><div class="line"></div>' +
        '<span class="number">' +
        String(take.chapter).padStart(2, "0") +
        "</span><h1>" +
        html(take.title) +
        "</h1>" +
        '<div class="topic">' +
        html(take.topic) +
        "</div></header>" +
        labels,
    );
    await page.evaluate(async () => {
      await document.fonts.ready;
    });
    if (!(await page.evaluate(() => document.querySelector("header").scrollWidth <= 1800)))
      throw new Error("Oversized header " + folder);
    await page.screenshot({ path: dir + "/stage.png", omitBackground: true });
    writeFileSync(dir + "/layout.json", JSON.stringify(panes));
  }
} finally {
  await browser.close();
}
