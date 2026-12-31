// The whole page in a real browser: node tests/page.e2e.js [folder for screenshots]
// Needs web/build.sh to have run, and Playwright with Chromium.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { cpSync, existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { extname, join, resolve } from "node:path";

const { chromium, firefox, webkit } = await import(process.env.PLAYWRIGHT ?? "playwright").then((m) => m.default ?? m);
const web = resolve(import.meta.dirname, "..");
const root = resolve(web, "..");
const shots = process.argv[2];
const types = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".wasm": "application/wasm", ".svg": "image/svg+xml" };

const server = createServer((request, response) => {
  const path = join(web, new URL(request.url, "http://x").pathname.replace(/\/$/, "/index.html"));
  if (!path.startsWith(web) || !existsSync(path)) return response.writeHead(404).end();
  response.writeHead(200, { "content-type": types[extname(path)] ?? "application/octet-stream" }).end(readFileSync(path));
});
await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
const url = `http://127.0.0.1:${server.address().port}/`;

const work = mkdtempSync(join(tmpdir(), "untoast-page-"));
const unzip = (zip, name) => {
  const folder = join(work, name);
  execFileSync("unzip", ["-q", "-o", zip, "-d", folder]);
  return folder;
};
const untoast = join(process.env.CARGO_TARGET_DIR ?? join(root, "target"), "debug/untoast");
/** What the command line tool thinks of a world. */
const check = (world) => {
  try {
    return JSON.parse(execFileSync(untoast, ["check", world, "--json"], { maxBuffer: 1 << 28 }))[0];
  } catch (error) {
    return JSON.parse(error.stdout)[0];
  }
};
const sample = join(unzip(join(web, "sample.zip"), "sample"), "Toasted World");
const before = check(sample);
assert.ok(before.damaged > 5);

const name = process.env.BROWSER ?? "chromium";
const browser = await { chromium, firefox, webkit }[name].launch();
const page = await browser.newPage({ viewport: { width: 1280, height: 900 }, acceptDownloads: true });
const complaints = [];
page.on("console", (message) => ["error", "warning"].includes(message.type()) && complaints.push(message.text()));
page.on("pageerror", (error) => complaints.push(String(error)));
const shot = (file) => shots && page.screenshot({ path: join(shots, `${name}-${file}.png`), fullPage: true });
const text = (selector) => page.locator(selector).innerText();
const download = async (file) => {
  const [got] = await Promise.all([page.waitForEvent("download"), page.click("text=Download the .zip")]);
  const path = join(work, file);
  await got.saveAs(path);
  return { path, name: got.suggestedFilename() };
};

try {
  await page.goto(url);
  await shot("start");

  // The sample, repaired: only the files that change, put over the world.
  await page.click("#sample");
  await page.waitForSelector("#report:visible");
  assert.match(await text("#verdict"), new RegExp(`^${before.damaged} damaged chunks`));
  assert.equal(await page.locator("#details tbody tr").count(), before.damaged);
  await page.waitForTimeout(300);
  await shot("report");
  await page.check("#changed");
  const some = await download("changed.zip");
  assert.equal(some.name, "Toasted World-untoasted.zip");
  const mended = join(work, "mended");
  cpSync(sample, mended, { recursive: true });
  cpSync(unzip(some.path, "changed"), mended, { recursive: true, force: true });
  const after = check(mended);
  assert.equal(after.damaged, 0);
  const lost = before.regions.flatMap((region) => region.problems).filter(({ remedy }) => remedy === "lost").length;
  assert.equal(after.chunks, before.chunks + before.damaged - lost);

  // Repaired and slimmed, as a whole world.
  await page.check("input[name=slim]");
  await page.waitForSelector("#slim-options:visible");
  assert.match(await text("#gain"), /would become about/);
  await page.waitForTimeout(300);
  await shot("slim");
  await page.check("#whole");
  const small = check(join(unzip((await download("whole.zip")).path, "whole"), "Toasted World"));
  assert.equal(small.damaged, 0);
  assert.equal(small.name, "Toasted World");
  assert.ok(small.size < after.size * 0.8 && small.chunks < after.chunks, `${small.size} ${after.size}`);
  await shot("done");

  // Keeping an area keeps more.
  const gain = await text("#gain");
  await page.click("summary:has-text('Keep an area')");
  await page.fill("#corners", "-2000 -2000 2000 2000");
  await page.click("#add-area");
  await page.waitForFunction((gain) => document.querySelector("#gain").innerText !== gain, gain);
  assert.match(await text("#gain"), /Nothing to gain/);
  await page.click("#areas button");

  // A folder, and its healthy copy as a backup.
  await page.click("#again");
  await page.setInputFiles("#start input[webkitdirectory]", sample);
  await page.waitForSelector("#report:visible");
  assert.equal(await page.isChecked("#changed"), true);
  await page.setInputFiles("#backup-hint input[webkitdirectory]", mended);
  await page.waitForFunction(() => document.querySelector("#details").innerText.includes("complete in your backup"));
  await shot("backup");

  // Something that is not a world.
  await page.click("#again");
  await page.setInputFiles("#start input[accept]", join(web, "app.js"));
  await page.waitForSelector("#error:visible");
  assert.match(await text("#error"), /Give a folder/);
  assert.match(complaints.shift(), /Give a folder/);

  await page.setViewportSize({ width: 390, height: 844 });
  await shot("phone-start");
  await page.click("#sample");
  await page.waitForSelector("#report:visible");
  await page.waitForTimeout(300);
  await shot("phone-report");
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), "the page scrolls sideways");
  await page.emulateMedia({ colorScheme: "dark" });
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.waitForTimeout(300);
  await shot("dark-report");
  assert.deepEqual(complaints, []);
  console.log(`${name}: the page works`);
} finally {
  if (complaints.length) console.log("console:", complaints);
  await browser.close();
  server.close();
  rmSync(work, { recursive: true, force: true });
}
