import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { gzipSync } from "node:zlib";
import { findWorlds, fromArchive, packedData, read } from "../sources.js";
import { crc32, zip } from "../zip.js";

const text = (bytes) => new TextDecoder().decode(bytes);
const bytes = (string) => new TextEncoder().encode(string);

// macOS adds a "._" file next to each file otherwise.
const noExtras = { ...process.env, COPYFILE_DISABLE: "1" };

/** A folder with a long name, an accent, an empty file and a file that compresses well. */
function folder() {
  const top = mkdtempSync(join(tmpdir(), "untoast-"));
  const files = {
    "world/level.dat": "level",
    "world/region/r.0.0.mca": "chunk ".repeat(30_000),
    "world/region/r.0.1.mca": "",
    [`world/${"very-long-folder-name/".repeat(9)}é.txt`]: "deep",
  };
  for (const [path, content] of Object.entries(files)) {
    mkdirSync(join(top, path, ".."), { recursive: true });
    writeFileSync(join(top, path), content);
  }
  return { top, files };
}

async function same(list, files) {
  const got = Object.fromEntries(await Promise.all(list.map(async (file) => [file.path.normalize(), text(await read(file))])));
  assert.deepEqual(got, files);
  for (const file of list) assert.equal(file.size, bytes(files[file.path.normalize()]).length);
}

test("reads what zip and tar write", async () => {
  const { top, files } = folder();
  execFileSync("zip", ["-qr", "world.zip", "world"], { cwd: top });
  await same(await fromArchive(new Blob([readFileSync(join(top, "world.zip"))])), files);
  for (const format of ["ustar", "pax"]) {
    execFileSync("tar", ["--format", format, "-czf", "world.tar.gz", "./world"], { cwd: top, env: noExtras });
    await same(await fromArchive(new Blob([readFileSync(join(top, "world.tar.gz"))])), files);
  }
});

test("reads the long names of GNU tar", async () => {
  const entry = (name, type, content) => {
    const header = Buffer.alloc(512);
    header.write(name);
    header.write(content.length.toString(8).padStart(11, "0"), 124);
    header.write(type, 156);
    header.write("ustar  ", 257);
    return Buffer.concat([header, Buffer.from(content), Buffer.alloc((512 - (content.length % 512)) % 512)]);
  };
  const name = `${"x".repeat(120)}/level.dat`;
  const tar = Buffer.concat([entry("././@LongLink", "L", `${name}\0`), entry(name.slice(0, 100), "0", "hello"), Buffer.alloc(1024)]);
  await same(await fromArchive(new Blob([gzipSync(tar)])), { [name]: "hello" });
  await assert.rejects(fromArchive(new Blob([gzipSync(tar.subarray(0, 1100))])), /cut before its end/);
});

test("writes a zip that unzip and itself can read", async () => {
  const { top, files } = folder();
  const list = Object.entries(files).map(([path, content]) => {
    const data = bytes(content);
    return { path, data: new Blob([data]), size: data.length, crc: crc32(data) };
  });
  const blob = zip(list);
  await same(await fromArchive(blob), files);
  writeFileSync(join(top, "out.zip"), new Uint8Array(await blob.arrayBuffer()));
  assert.match(execFileSync("unzip", ["-t", "out.zip"], { cwd: top }).toString(), /No errors detected/);
});

test("writes and reads sizes over 4 GB", async () => {
  // Nobody has the memory for a real one: the data is short, only the numbers are big.
  const huge = 5_000_000_000;
  const list = [
    { path: "world/one.db", data: new Blob(["a"]), size: huge, length: 7, method: 8, crc: 1 },
    { path: "world/two.db", data: new Blob(["b"]), size: huge, length: huge + 1, method: 8, crc: 2 },
    { path: "world/level.dat", data: new Blob(["level"]), size: 5, crc: crc32(bytes("level")) },
  ];
  const blob = zip(list);
  const got = await fromArchive(blob);
  assert.deepEqual(got.map(({ size, packed }) => [size, packed.length]), [[huge, 7], [huge, huge + 1], [5, 5]]);
  assert.equal(text(await read(got[2])), "level");
  // The header next to each file says the same.
  const near = new DataView(await blob.slice(got[1].packed.offset, got[1].packed.offset + 62).arrayBuffer());
  assert.deepEqual([near.getUint32(18, true), near.getUint32(22, true)], [0xffffffff, 0xffffffff]);
  const extra = 30 + near.getUint16(26, true);
  assert.deepEqual([near.getUint16(extra, true), Number(near.getBigUint64(extra + 4, true)), Number(near.getBigUint64(extra + 12, true))], [1, huge, huge + 1]);
});

test("copies zip entries without unpacking them", async () => {
  const { top, files } = folder();
  execFileSync("zip", ["-qr", "world.zip", "world"], { cwd: top });
  const list = await fromArchive(new Blob([readFileSync(join(top, "world.zip"))]));
  const copies = await Promise.all(
    list.map(async (file) => ({ path: file.path, size: file.size, ...file.packed, data: await packedData(file) })),
  );
  const blob = zip(copies);
  assert.ok(blob.size < 10_000);
  await same(await fromArchive(blob), files);
});

test("says what is wrong with an archive", async () => {
  await assert.rejects(fromArchive(new File([bytes("Rar!")], "world.rar")), /Extract other archives/);
  await assert.rejects(fromArchive(new Blob([bytes("PK\x03\x04 and then nothing")])), /cut or damaged/);
});

test("finds the worlds of a folder", () => {
  const worlds = (...paths) => findWorlds(paths.map((path) => ({ path })));
  assert.deepEqual(worlds("level.dat", "region/r.0.0.mca"), [""]);
  assert.deepEqual(worlds("server/world/level.dat", "server/world_nether/DIM-1/region/r.0.0.mca"), [
    "server/world/",
    "server/world_nether/",
  ]);
  assert.deepEqual(worlds("w/dimensions/minecraft/overworld/region/r.-1.0.mca"), ["w/"]);
  assert.deepEqual(worlds("w/level.dat", "w/backups/monday/level.dat"), ["w/"]);
  assert.deepEqual(worlds("w.untoast-20261231-000000/files/level.dat", "w/level.dat"), ["w/"]);
  assert.deepEqual(worlds("saves/readme.txt", "Bedrock/db/CURRENT"), []);
});
