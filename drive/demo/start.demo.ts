import { expect, password, test } from "../tests/fixtures";
import { button, dialog, field, heading, open } from "../tests/actions";
import { chapter, close, enter, hit, point, prepare, tap, type, wait } from "./film";

test("registration and the first encrypted files", async ({ drive, page }) => {
  await prepare(page);
  await page.goto(drive.setup);
  await expect(heading(page, "Create your drive")).toBeVisible();
  await page.locator(".auth-art img").evaluate((el) => (el as HTMLImageElement).decode());
  const begin = chapter(1, "A private drive");
  await begin(
    3,
    "First sign-in",
    "Open the one-time setup link on a host you trust. Choose a local username and give the browser a name.",
    page,
    async () => {
      await type(page, "Username", "robin", 90);
      await field(page, "Password").fill(password);
      await hit(page.getByText("Name this browser"));
      await type(page, "Device name", "Cabin laptop", 75);
      await tap(page, "Create account");
      await expect(heading(page, "Save your recovery key")).toBeVisible();
    },
  );
  await begin(
    4,
    "Save the recovery key",
    "Save the recovery key outside Drive. Group one is the prefix. Use the matching numbers in the download to confirm two private groups. We’ve hidden the values.",
    page,
    async () => {
      await point(button(page, "Save key"));
      await wait(1000);
      const download = page.waitForEvent("download");
      await tap(page, "Save key", 920);
      const file = await download;
      const chunks: Buffer[] = [];
      for await (const chunk of await file.createReadStream()) chunks.push(chunk);
      const groups = Buffer.concat(chunks).toString("utf8").split(/\r?\n/, 1)[0].split("-");
      await file.delete();
      expect(groups.length).toBe(16);
      await tap(page, "I saved my key", 850);
      for (const label of await page.locator(".answer-row label").all()) {
        const index = Number((await label.innerText()).split(" ").at(-1));
        await hit(label.locator("input"), 160);
        await label.locator("input").fill(groups[index - 1]);
        await wait(390);
      }
      await tap(page, "Open my drive");
      await expect(button(page, "Upload")).toBeEnabled();
      await expect(heading(page, "My drive")).toBeVisible();
    },
  );
  await begin(
    5,
    "Start with real files",
    "This is an empty account. Add sample files to put photos, a budget, notes, and a folder through the same encrypted upload path as your own data.",
    page,
    async () => {
      await tap(page, "Add sample files");
      await expect(open(page, "Travel plans")).toBeVisible();
      await expect(page.locator(".thumb img")).toHaveCount(2);
      await expect(page.locator(".sheet-mini")).toContainText("Estimated");
      await expect(page.locator(".transfer")).toHaveCount(0);
      await expect(page.locator(".toast")).toHaveCount(0);
    },
  );
  await begin(
    6,
    "Grid and list",
    "Switch between thumbnails and a compact list. The browser opens the photograph locally.",
    page,
    async () => {
      await tap(page, "List view", 830);
      await expect(page.locator(".list .entry")).toHaveCount(8);
      await tap(page, "Grid view", 570);
      await enter(page, "First light.jpg");
      await expect(dialog(page).getByRole("img")).toBeVisible();
    },
  );
  await begin(
    7,
    "Table and source",
    "A comma-separated budget opens as a table. Switch to text to see the source. Drive treats the cells as data and never runs formulas.",
    page,
    async () => {
      await close(page);
      await enter(page, "Trip budget.csv");
      await expect(dialog(page).getByRole("cell", { name: "Rowboat" })).toBeVisible();
      await wait(1040);
      await tap(page, "Text", 1050);
      await tap(page, "Table");
      await expect(dialog(page).getByRole("table")).toBeVisible();
    },
  );
});
