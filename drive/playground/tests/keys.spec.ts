import { button, expect, offline, test } from "./browser";

test("follow one save from the cryptographic calls back to the matching HTTP request", async ({ page }) => {
  await page.goto(offline + "#guide/one-save");
  await button(page, "Save on laptop").click();
  await button(page, /No, it can use/).click();
  await button(page, "Send the list").click();
  const bars = page.locator(".proof .call-bars");
  await expect(bars.getByRole("button", { name: /^Check signature/ }).locator("b")).toHaveText(["1", "1"]);
  await expect(bars.getByRole("button", { name: /^Open/ }).locator("b").last()).toHaveText("0");
  await button(page, "Get the file names").click();
  await expect(page.locator(".proof .facts")).toContainText("list.txt");
  await button(page, "Read the shopping list").click();
  await bars.getByRole("button", { name: /^Make a key/ }).click();
  const panel = page.locator(".measurements");
  await expect(panel.locator(".events").getByText("fsync manifest key v1")).toBeVisible();
  await panel.getByText("How did Sync make these keys?").click();
  await expect(panel.locator(".derive")).toContainText("fsync manifest key v1");
  await panel.getByText("How did Sync make these keys?").click();
  await panel.getByRole("button", { name: "Key derivation" }).click();
  await expect(page.getByRole("dialog").getByRole("heading", { name: "Key derivation" })).toBeVisible();
  await page.keyboard.press("Escape");
  await panel.getByRole("button", { name: /^Use a keyed hash/ }).click();
  await panel.getByRole("button", { name: /HTTP server/ }).first().click();
  await button(page, "See encryption calls").click();
  await expect(panel.locator("select option:checked")).toContainText("HTTP server");
  await expect(panel.locator(".call-bars button span:nth-child(2) b")).toHaveText(Array(9).fill("0"));
  await expect(panel.getByRole("button", { name: /^Open/ }).locator("b").last()).toHaveText("0");
});

test("share one draft or both and inspect the key history", async ({ page }) => {
  await page.goto(offline + "#guide/old-drafts");
  for (const latest of [true, false]) {
    await button(page, latest ? "Just day two" : "Both days").click();
    await button(page, "Prepare the drafts").click();
    await button(page, "Save day two").click();
    await button(page, "Give Sam the key").click();
    await button(page, "See who got each key").click();
    const keys = page.locator(".periods");
    if (latest) {
      await expect(keys.getByText("Who got the bridge key?")).toBeVisible();
      await button(page, "Epoch 0").click();
      await expect(keys).toContainText("This was the first space key");
      await button(page, "Epoch 1").click();
      await expect(keys).toContainText("Via the parent folder");
    } else {
      await expect(keys).toContainText("Copies for new members");
      await expect(button(page, "Epoch 1")).toHaveCount(0);
    }
    await button(page, "Read the drafts").click();
    await expect(page.locator(".proof .sample")).toHaveCount(latest ? 2 : 3);
    await expect(page.locator(".proof .sample").last()).toContainText("Day two");
    if (latest) await button(page, "Restart lesson").click();
  }
});

test("match real device keys, both types of wrap and the signature on a tablet edit", async ({ page }) => {
  await page.goto(offline + "#guide/inside-a-key");
  const proof = page.locator(".proof");
  const diagram = proof.locator(".key-layout");
  await button(page, "Add the tablet").click();
  await expect(diagram.locator(".formats b")).toHaveText(["1,282 bytes", "2,050 bytes"]);
  await diagram.getByRole("button", { name: /Signing key/ }).click();
  await expect(diagram.locator(".field code")).toHaveText("Bytes 1–1,952");
  await button(page, "Read on the tablet").click();
  await expect(diagram.locator(".formats b")).toHaveText(["1,234 bytes", "1,234 bytes", "73 bytes"]);
  await diagram.getByRole("button", { name: /Hidden key/ }).click();
  await expect(diagram.locator(".field code")).toHaveText("Bytes 1,186–1,217");
  await diagram.getByRole("button", { name: /File label key/ }).click();
  await expect(diagram.locator(".field code")).toHaveText("Bytes 1–24");
  await diagram.getByRole("button", { name: /Tag 16 bytes/ }).click();
  await expect(diagram.locator(".field code")).toHaveText("Bytes 57–72");
  await diagram.getByRole("button", { name: /Suite/ }).click();
  await diagram.getByRole("button", { name: "Suite", exact: true }).click();
  await expect(page.getByRole("dialog").getByRole("heading", { name: "Suite", exact: true })).toBeVisible();
  await page.keyboard.press("Escape");
  await button(page, "11").click();
  await button(page, "Sign and send").click();
  await expect(proof.locator(".sample")).toContainText("Meet at the studio at 11.");
  const size = async (section: string) => (await diagram.locator(section).allTextContents())
    .map(value => Number(value.replace(/\D/g, "")));
  expect((await size(".parts span")).reduce((a, b) => a + b)).toBe((await size(".formats b"))[0]);
  await button(page, "Replace the account key").click();
  await expect(proof).toContainText("No copy");
  await expect(proof).toContainText("Two new copies and the same note");
});

test("inspect the actual pairing records in the playground", async ({ page }) => {
  await page.goto(offline + "#playground/devices");
  await button(page, "Pair tablet").click();
  await button(page, "Approve tablet").click();
  await button(page, "Read welcome.txt on tablet").click();
  await expect(page.getByText(/The tablet read/)).toContainText("Meet at the studio at 10.");
  await page.getByText("Compare the public keys and protected copies").click();
  const grant = page.locator(".inspector-keys .key-layout").nth(1);
  await expect(grant.locator(".formats b")).toHaveText(["1,234 bytes", "1,234 bytes", "73 bytes"]);
  await page.getByLabel("Device on the account").selectOption({ index: 0 });
  await expect(grant.locator(".formats b")).toHaveText(["1,234 bytes", "73 bytes"]);
  await button(page, "Who signed").click();
  await page.getByText(/Inside the signature on change/).click();
  await expect(page.locator(".inspector-keys .key-layout")).toContainText("ML-DSA-65");
  await button(page, "Revoke tablet").click();
  await expect(page.getByText(/Tablet revoked/)).toBeVisible();
});

test("check both invitation paths and compare the accounts before releasing the folder key", async ({ page }) => {
  await page.goto(offline + "#guide/check-an-invite");
  for (const direct of [true, false]) {
    for (const give of [true, false]) {
      await button(page, direct ? "Give Sam the link yourself" : "Use the test mailbox").click();
      await button(page, "Send the invitation").click();
      const proof = page.locator(".proof");
      const sizes = proof.locator(".facts .measure");
      await expect(sizes).toHaveText(direct ? ["0", "1"] : ["1", "0"]);
      await button(page, "Accept as Sam").click();
      await expect(sizes).toHaveText(direct ? ["1", "2"] : ["1", "0"]);
      const numbers = proof.locator(".digits");
      await expect(numbers).toHaveCount(2);
      const digits = await numbers.first().getByRole("button").allTextContents();
      expect(digits.join("")).toMatch(/^\d{60}$/);
      await expect(numbers.last().getByRole("button")).toHaveText(digits);
      await numbers.last().getByRole("button").nth(5).click();
      await expect(numbers.locator("[aria-pressed=true]")).toHaveText([digits[5], digits[5]]);
      await button(page, give ? "Give Sam access" : "Cancel the invitation").click();
      await button(page, "Apply my choice").click();
      if (give) {
        await expect(proof).toContainText("Day one");
        await expect(numbers.first().getByRole("button")).toHaveText(digits);
        await expect(numbers.last().getByRole("button")).toHaveText(digits);
      } else {
        await expect(proof).toContainText("Sam never got a copy");
        await expect(sizes).toHaveText(["0"]);
      }
      if (direct || give) await button(page, "Restart lesson").click();
    }
  }
});

test("measure the rounding boundary and check a range against the server's object reads", async ({ page }) => {
  await page.goto(offline + "#guide/padding");
  const proof = page.locator(".proof");
  for (const last of [true, false]) {
    await button(page, "Compare two sizes").click();
    const breakdown = proof.locator(".framing");
    await expect(breakdown).toContainText("65,554 bytes");
    await expect(breakdown).toContainText("1 byte of padding");
    await button(page, /B.bin 65/).click();
    await expect(breakdown).toContainText("65,554 bytes");
    await expect(breakdown).not.toContainText("of padding");
    await button(page, "Save file C").click();
    await expect(breakdown).toContainText("1 byte from the file and 2,047 bytes of padding");
    await button(page, /Segment 1 65/).click();
    await expect(breakdown).toContainText("65,532 bytes from the file and 4 bytes for the length");
    await button(page, last ? "The last byte" : "The first byte").click();
    await button(page, "Read one byte").click();
    await expect(proof.locator(".facts .measure")).toHaveText(["162 bytes", last ? "2,064 bytes" : "65,554 bytes"]);
    await page.getByRole("group", { name: "Lesson steps" }).getByRole("button").last().click();
    await button(page, "Find file C on the server").click();
    await page.getByText("How the laptop packed this file part").click();
    await expect(page.locator(".connections .framing")).toContainText("67,618 bytes");
    if (last) await button(page, "Restart lesson").click();
  }
});

test("show every key derivation and check the limits of reuse", async ({ page }) => {
  await page.goto(offline + "#guide/key-jobs");
  await button(page, "Save west.bin").click();
  const proof = page.locator(".proof");
  const diagram = proof.locator(".derive");
  await expect(diagram).toContainText("fsync op key v1");
  await diagram.getByRole("button", { name: /^A file / }).click();
  await expect(diagram).toContainText("fsync file key wrap v1");
  await expect(diagram).toContainText("File ID");
  const choices = diagram.getByLabel("Starting secret");
  const labels = new Set<string>();
  for (const name of await choices.locator("option").evaluateAll(list => list.map(o => (o as HTMLOptionElement).value))) {
    await choices.selectOption(name);
    const jobs = diagram.getByRole("group", { name: "Jobs for this secret" }).getByRole("button");
    for (const job of await jobs.all()) {
      await job.click();
      await expect(job).toHaveAttribute("aria-pressed", "true");
      labels.add(await diagram.locator(".recipe code").innerText());
      await expect(diagram.locator(".output")).toContainText("bytes");
      await expect(diagram.locator(".source")).toBeVisible();
    }
  }
  expect(labels.size).toBe(30);
  await button(page, "Keep every byte").click();
  await button(page, "Save east.bin").click();
  await expect(proof.locator(".facts .measure")).toHaveText(["2", "0"]);
  await button(page, "Save in Archive").click();
  await expect(diagram).toContainText("fsync chunk key v1");
  await button(page, "Compare the files").click();
  await expect(proof).toContainText("The phone got the same 65,536 bytes twice");
});

test("show a signature result only after the corresponding check in replay", async ({ page }) => {
  await page.goto(offline + "#playground");
  await button(page, "Send & sync").click();
  await button(page, "Keys & signatures").click();
  await button(page, "Who signed").click();
  const outcome = page.locator(".inspector-keys").getByRole("status");
  await expect(outcome).toHaveCount(0);
  await button(page, "Check the signature").click();
  await expect(outcome).toContainText("The device signature matches.");
  const position = page.getByRole("slider", { name: "Trace position" });
  await position.press("Home");
  await expect(position).toHaveValue("0");
  await expect(outcome).toHaveCount(0);
  await position.press("End");
  await expect(outcome).toContainText("The device signature matches.");
  await page.getByLabel("Action history").selectOption("1");
  await expect(outcome).toHaveCount(0);
  await button(page, "Jump to latest state").click();
  await expect(outcome).toContainText("The device signature matches.");
});
