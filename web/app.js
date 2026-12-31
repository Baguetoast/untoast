// The page: opens a world, shows its state, builds the .zip to take home.

import { findWorlds, fromArchive, fromDrop, fromInput, packedData } from "./sources.js";
import { has, WorldMap } from "./map.js";
import { zip } from "./zip.js";

const $ = (selector) => document.querySelector(selector);
const number = new Intl.NumberFormat("en");
const plural = (n, one, many = `${one}s`) => `${number.format(n)} ${n === 1 ? one : many}`;

function size(bytes) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let unit = 0;
  while (bytes >= 1000 && unit < units.length - 1) {
    bytes /= 1024;
    unit++;
  }
  return `${unit && bytes < 100 ? bytes.toFixed(1) : Math.round(bytes)} ${units[unit]}`;
}

// Workers ---------------------------------------------------------------------

class Pool {
  #idle = [];
  #queue = [];
  #waiting = new Map();
  #next = 0;

  constructor(count) {
    for (let i = 0; i < count; i++) {
      const worker = new Worker("./worker.js", { type: "module" });
      worker.onmessage = ({ data }) => this.#done(worker, data);
      worker.onerror = () => fail(new Error("This browser is too old for untoast. Try an up-to-date one, or the command line tool."));
      this.#idle.push(worker);
    }
  }

  run(task, input) {
    return new Promise((resolve, reject) => {
      const id = this.#next++;
      this.#waiting.set(id, { resolve, reject });
      this.#queue.push({ id, task, input });
      this.#feed();
    });
  }

  #feed() {
    while (this.#idle.length && this.#queue.length) this.#idle.pop().postMessage(this.#queue.shift());
  }

  #done(worker, { id, result, error }) {
    const { resolve, reject } = this.#waiting.get(id);
    this.#waiting.delete(id);
    this.#idle.push(worker);
    this.#feed();
    error === undefined ? resolve(result) : reject(new Error(error));
  }
}

const pool = new Pool(Math.min(6, Math.max(1, (navigator.hardwareConcurrency || 2) - 1)));

// Progress --------------------------------------------------------------------

function busy(label) {
  $("#busy").hidden = false;
  $("#busy-label").textContent = label;
  $("#busy progress").removeAttribute("value");
  return (fraction) => ($("#busy progress").value = fraction);
}

const rested = () => ($("#busy").hidden = true);

/** Runs `work` on every item, all at once: the pool does the queueing. */
async function each(items, label, work) {
  const progress = busy(label);
  let done = 0;
  return Promise.all(items.map(async (item) => {
    const result = await work(item);
    progress(++done / items.length);
    return result;
  }));
}

function fail(error) {
  console.error(error);
  rested();
  $("#error").textContent = error.message;
  $("#error").hidden = false;
}

/** For event handlers: shows what goes wrong, and refuses to do two things at once. */
let working = false;
const guard = (action) => async (...input) => {
  if (working) return;
  working = true;
  $("#error").hidden = true;
  try {
    await action(...input);
  } catch (error) {
    fail(error);
  } finally {
    working = false;
    rested();
  }
};

// Reading a world -------------------------------------------------------------

const keyOf = ({ name, kind, x, z }) => [name, kind, x, z].join("|");

/** Sorts the files of a world. Reads nothing yet. */
async function index(files, root) {
  const inside = files
    .filter(({ path }) => path.startsWith(root) && !path.includes(".untoast-"))
    .map((file) => ({ ...file, whole: file.path, path: file.path.slice(root.length) }));
  const kinds = await pool.run("classify", { paths: inside.map(({ path }) => path) });
  const world = { root, files: new Map(inside.map((file) => [file.path, file])), regions: new Map(), dats: [] };
  const big = [];
  inside.forEach((file, i) => {
    const known = kinds[i];
    if (known?.type === "region") world.regions.set(keyOf(known), { ...known, path: file.path, file, external: [], backups: [] });
    else if (known?.type === "external") big.push([keyOf(known), file]);
    else if (known) world.dats.push({ path: file.path, strict: known.type !== "data" });
  });
  for (const [key, file] of big) world.regions.get(key)?.external.push(file);
  return world;
}

const lookAt = (region) => pool.run("check", { region: bare(region), options: options().repair });
/** What a worker needs: the rest would be copied for nothing. */
const bare = ({ kind, dimension, x, z, path, file, external, backups }) => ({ kind, dimension, x, z, path, file, external, backups });

let world;
let backups = [];
const map = new WorldMap($("#map"));

async function open(files) {
  const roots = findWorlds(files);
  if (!roots.length) {
    throw new Error("No Minecraft Java world in there. Choose the folder that contains level.dat. Bedrock worlds (with a db folder) work differently.");
  }
  $("#worlds").hidden = roots.length < 2;
  const select = $("#worlds select");
  select.replaceChildren(...roots.map((root) => new Option(root.replace(/\/$/, "") || "World", root)));
  // Servers keep the Nether and the End next to the main world, which comes first.
  select.onchange = guard(() => load(files, select.value));
  await load(files, roots[0]);
}

async function load(files, root) {
  backups = [];
  map.areas = [];
  world = await index(files, root);
  world.archive = files.some((file) => file.packed || !(file.blob instanceof File));
  const level = world.files.get("level.dat") ?? world.files.get("level.dat_old");
  world.level = await pool
    .run("level", { file: level })
    .catch(() => pool.run("level", { file: world.files.get("level.dat_old") }))
    .catch(() => ({}));
  if (!world.files.has("level.dat")) world.dats.push({ path: "level.dat", strict: true });

  const regions = [...world.regions.values()].filter(({ file }) => file.size > 0);
  await each(regions, "Reading the world", async (region) => {
    region.looked = await lookAt(region).catch((error) => ({ error: error.message }));
  });
  await each(world.dats, "Reading the players", checkDat);
  await forced();
  show();
}

/** Looks at a .dat file and for a good copy of it. */
async function checkDat(dat) {
  const file = world.files.get(dat.path);
  const fault = file ? await pool.run("dat", { file, strict: dat.strict }) : "the file is missing";
  dat.fault = fault;
  dat.copy = undefined;
  if (!fault) return;
  const name = dat.path.split("/").pop();
  const twins = dat.path.includes("player") ? [`players/data/${name}`, `playerdata/${name}`] : [dat.path];
  const copies = [
    [world.files.get(`${dat.path}_old`), `${name}_old`],
    ...backups.flatMap((backup) => twins.map((path) => [backup.files.get(path), "your backup"])),
  ];
  for (const [copy, from] of copies) {
    if (copy && !(await pool.run("dat", { file: copy, strict: true }))) {
      Object.assign(dat, { copy, from });
      return;
    }
  }
}

/** Chunks a slim must not touch: force-loaded, around the spawn, or with somebody's pet. */
async function forced() {
  world.dimensions = new Map();
  for (const region of world.regions.values()) {
    if (region.kind !== "region" || !region.looked?.summary) continue;
    const { dimension, name, overworld } = region;
    if (!world.dimensions.has(dimension)) world.dimensions.set(dimension, { name, overworld, protected: [] });
  }
  await Promise.all([...world.dimensions].map(async ([dimension, entry]) => {
    for (const path of await pool.run("forcedPaths", { dimension })) {
      const file = world.files.get(path);
      if (file) entry.protected.push(...(await pool.run("forced", { file }).catch(() => [])));
    }
    const { spawn } = world.level;
    if (!entry.overworld || !spawn) return;
    for (let dx = -3; dx <= 3; dx++) {
      for (let dz = -3; dz <= 3; dz++) entry.protected.push({ x: spawn.x + dx, z: spawn.z + dz });
    }
  }));
}

// Showing it ------------------------------------------------------------------

const seen = () => [...world.regions.values()].filter((region) => region.looked);
const damagedRegions = () => seen().filter(({ looked }) => looked.damaged);
const terrain = (dimension) =>
  seen().filter((region) => region.dimension === dimension && region.kind === "region" && region.looked.summary);

function options() {
  const form = $("#work").elements;
  const seconds = Number(form.seconds.value) || 0;
  return {
    repair: { salvage: form.salvage.checked, resurrect: false },
    slim: { max_ticks: Math.max(0, Math.round(seconds * 20)), margin: Math.min(32, Math.max(0, Math.round(Number(form.margin.value) || 0))) },
  };
}

const REMEDIES = {
  found: ["whole", "Saved: a complete copy was still in the file"],
  backup: ["whole", "Saved: complete in your backup"],
  rebuilt: ["whole", "Harmless: the game rebuilds it"],
  partial: ["part", "Partly saved"],
  lost: ["lost", "Lost: the game will generate it again"],
};

function remedy(problem) {
  if (problem.remedy !== "partial") return REMEDIES[problem.remedy];
  if (problem.kept === problem.out_of) return ["whole", "Saved, though a few blocks may differ"];
  return ["part", `Partly saved: ${problem.kept} of ${plural(problem.out_of, "section")}`];
}

function show() {
  $("#start").hidden = true;
  $("#report").hidden = false;
  document.body.classList.add("opened");
  const { name, version } = world.level;
  $("#world-name").textContent = name || world.root.split("/").at(-2) || "Your world";
  const bytes = [...world.files.values()].reduce((sum, file) => sum + file.size, 0);
  $("#world-facts").textContent = [version && `Minecraft ${version}`, size(bytes)].filter(Boolean).join(", ");

  const tabs = [...world.dimensions].sort(([, a], [, b]) => b.overworld - a.overworld);
  $("#dimensions").replaceChildren(...tabs.map(([dimension, { name }], i) => {
    const label = document.createElement("label");
    const input = Object.assign(document.createElement("input"), { type: "radio", name: "dimension", value: dimension, checked: i === 0 });
    input.addEventListener("change", () => showMap());
    label.append(input, name);
    return label;
  }));
  $("#dimensions").hidden = tabs.length < 2;
  const form = $("#work").elements;
  form.repair.checked = true;
  form.slim.checked = false;
  $(world.archive ? "#whole" : "#changed").checked = true;
  $("#done").hidden = true;
  showDamage();
  showMap();
  slim();
  $("#world-name").focus();
}

const dimension = () => $("#dimensions input:checked")?.value ?? "";

function showMap(view) {
  map.show(
    terrain(dimension()).map(({ x, z, looked }) => ({ x, z, summary: looked.summary, problems: looked.report.problems.map((p) => p.chunk) })),
    view,
  );
  map.fade(plans.get(dimension())?.remove);
}

function showDamage() {
  const rows = [];
  const tally = { whole: 0, part: 0, lost: 0 };
  const row = (where, what, [state, text]) => rows.push({ where, what, state, text });
  for (const { path, fault, copy, from } of world.dats) {
    if (fault) row(path, fault, copy ? ["whole", `Saved: good copy in ${from}`] : ["lost", "No good copy: left as it is"]);
  }
  let chunks = 0;
  for (const { path, looked } of seen()) {
    if (looked.error) row(path, looked.error, ["lost", "Cannot be read"]);
    looked.report?.problems.forEach((problem, i) => {
      const [state, text] = remedy(problem);
      chunks++;
      tally[state]++;
      row(path, looked.problems[i], [state, text]);
    });
  }
  const files = new Set(rows.map(({ where }) => where)).size;
  const healthy = seen().reduce((sum, { kind, looked }) => sum + (kind === "region" ? (looked.report?.healthy ?? 0) : 0), 0);
  const verdict = $("#verdict");
  verdict.dataset.state = rows.length ? "damaged" : "healthy";
  verdict.textContent = rows.length
    ? `${chunks ? plural(chunks, "damaged chunk") : plural(rows.length, "damaged file")}, in ${plural(files, "file")}. ${number.format(healthy)} are fine.`
    : `Nothing is damaged. All ${plural(healthy, "chunk")} read fine.`;

  $("#damage").hidden = !rows.length;
  $("#details").hidden = !rows.length;
  $("#outcome").textContent = [
    tally.whole && `${plural(tally.whole, "chunk")} can be saved whole`,
    tally.part && `${number.format(tally.part)} in part`,
    tally.lost && `${number.format(tally.lost)} ${tally.lost === 1 ? "is" : "are"} lost and will be generated again`,
  ].filter(Boolean).join(", ") + (chunks ? "." : "");
  $("#backup-hint").hidden = !(tally.part || tally.lost || rows.some(({ state }) => state === "lost"));

  const limit = 500;
  $("#details tbody").replaceChildren(...rows.slice(0, limit).map(({ where, what, state, text }) => {
    const line = document.createElement("tr");
    for (const cell of [where, what, text]) line.append(Object.assign(document.createElement("td"), { textContent: cell }));
    line.lastChild.dataset.state = state;
    return line;
  }));
  $("#more").textContent = rows.length > limit ? `And ${number.format(rows.length - limit)} more. The command line tool lists them all.` : "";
}

// Slimming --------------------------------------------------------------------

/** dimension -> { tally, remove: Map("x,z" -> chunks) } */
let plans = new Map();
let latest = 0;

async function planAll() {
  const plans = new Map();
  await Promise.all([...world.dimensions].map(async ([dimension, entry]) => {
    const pets = seen().filter((region) => region.dimension === dimension && region.kind === "entities");
    const { tally, remove } = await pool.run("plan", {
      summaries: terrain(dimension).map(({ looked }) => looked.summary),
      chunks: [...entry.protected, ...pets.flatMap(({ looked }) => looked.cared_for ?? [])],
      options: { ...options().slim, keep: map.areas.filter((area) => area.dimension === dimension) },
    });
    plans.set(dimension, { tally, remove: new Map(remove.map(({ pos, chunks }) => [`${pos.x},${pos.z}`, chunks])) });
  }));
  return plans;
}

/** Works out what would go, and shows it. */
async function slim() {
  const turn = ++latest;
  const result = await planAll();
  if (turn !== latest) return;
  plans = result;
  const on = $("#work").elements.slim.checked;
  map.fade(on ? plans.get(dimension())?.remove : undefined);

  let [before, after, removed] = [0, 0, 0];
  for (const { tally } of plans.values()) removed += tally.removed;
  for (const region of seen()) {
    before += region.file.size;
    after += sizeAfter(region, plans.get(region.dimension)?.remove.get(`${region.x},${region.z}`));
  }
  $("#gain").textContent = removed && after < before
    ? `${plural(removed, "chunk")} nobody needs: ${size(before)} would become about ${size(after)}.`
    : "Nothing to gain here: every chunk was visited, or is next to one that was.";
  $("#slim-options").hidden = !on;
}

function sizeAfter({ file, looked }, remove) {
  if (!remove || looked.damaged || looked.error) return file.size;
  const kept = looked.sectors.reduce((sum, sectors, i) => sum + (has(remove, i) ? 0 : sectors), 0);
  return Math.min(file.size, kept ? 8192 + kept * 4096 : 0);
}

function showAreas() {
  $("#areas").replaceChildren(...map.areas.map((area) => {
    const item = document.createElement("li");
    const [from, to] = [area.min, area.max].map(({ x, z }, end) => `${(x + end) * 16 - end}, ${(z + end) * 16 - end}`);
    const button = Object.assign(document.createElement("button"), { type: "button", textContent: "Remove" });
    button.setAttribute("aria-label", `Stop keeping ${from} to ${to}`);
    button.addEventListener("click", () => {
      map.areas = map.areas.filter((other) => other !== area);
      showAreas();
    });
    item.append(`${world.dimensions.get(area.dimension)?.name}, from ${from} to ${to} `, button);
    return item;
  }));
  map.draw();
  slim();
}

map.onArea = (area) => {
  map.areas.push({ ...area, dimension: dimension() });
  draw(false);
  showAreas();
};

function draw(on) {
  map.drawing = on;
  $("#draw").setAttribute("aria-pressed", on);
  $("#map").classList.toggle("drawing", on);
}

// Taking it home --------------------------------------------------------------

async function build() {
  const form = $("#work").elements;
  const wanted = { repair: form.repair.checked && !$("#damage").hidden, slim: form.slim.checked };
  if (!wanted.repair && !wanted.slim) throw new Error("Tick what you want first: repair, slim, or both.");
  const changed = new Map();
  const add = (files) => files?.forEach((file) => changed.set(file.path, file));
  const before = [...world.regions.values()].map((region) => ({ ...region }));

  try {
    if (wanted.repair) {
      await each(damagedRegions(), "Repairing", async (region) => {
        const files = await pool.run("repair", { region: bare(region), options: options().repair });
        if (!files) return;
        add(files);
        // Big chunks just written come last, and so replace the old ones.
        const [file, ...big] = files.map(({ path, data, size }) => ({ path, blob: data, size }));
        Object.assign(region, { file, external: [...region.external, ...big], backups: [] });
        if (wanted.slim) region.looked = await lookAt(region);
      });
      const dats = world.dats.filter(({ fault, copy }) => fault && copy);
      add(await Promise.all(dats.map(({ path, copy }) => pool.run("copy", { path, file: copy }))));
    }
    if (wanted.slim) {
      const plans = await planAll();
      const targets = seen().filter(({ dimension, x, z }) => plans.get(dimension)?.remove.has(`${x},${z}`));
      await each(targets, "Removing chunks", async (region) => {
        const { dimension, x, z, looked } = region;
        if (looked.damaged || looked.error) return;
        add(await pool.run("trim", { region: bare(region), remove: plans.get(dimension).remove.get(`${x},${z}`) }));
      });
    }
  } finally {
    // The page keeps showing the world as it was given.
    world.regions = new Map(before.map((region) => [keyOf(region), region]));
  }
  if (!changed.size) throw new Error("Nothing to change with these settings.");

  const whole = $("#whole").checked;
  const files = whole ? await everything(changed) : [...changed.values()];
  const blob = zip(files);
  const name = ($("#world-name").textContent.replace(/[^\p{L}\p{N} ._-]+/gu, "").trim() || "world") + "-untoasted.zip";
  const url = URL.createObjectURL(blob);
  Object.assign(document.createElement("a"), { href: url, download: name }).click();
  setTimeout(() => URL.revokeObjectURL(url), 60_000);

  $("#done").hidden = false;
  $("#done-title").textContent = `${name}, ${size(blob.size)}`;
  $("#done-changed").hidden = whole;
  $("#done-whole").hidden = !whole;
  $("#done").focus();
}

/** The whole world, with the changed files in place of the old ones. */
async function everything(changed) {
  const kept = [...world.files.values()].filter(({ path }) => !changed.has(path));
  const files = await each(kept, "Packing the world", async (file) => {
    const { whole: path, size, blob, packed } = file;
    const date = blob instanceof File ? new Date(blob.lastModified) : undefined;
    // What comes from a zip goes back as it was, without unpacking it.
    if (packed) return { path, size, crc: packed.crc, method: packed.method, length: packed.length, data: await packedData(file), date };
    return { path, size, data: blob, date, crc: await pool.run("checksum", { file }) };
  });
  return [...files, ...[...changed.values()].map((file) => ({ ...file, path: world.root + file.path }))];
}

// Events ----------------------------------------------------------------------

const unpacking = () => busy("Opening the archive");

for (const input of document.querySelectorAll("input[data-open]")) {
  input.addEventListener("change", guard(async () => {
    const files = await fromInput(input.files, unpacking());
    input.value = "";
    if (files.length) await (input.dataset.open === "world" ? open(files) : addBackup(files));
  }));
}

async function addBackup(files) {
  const roots = findWorlds(files);
  if (!roots.length) throw new Error("No Minecraft Java world in that backup.");
  const backup = await index(files, roots.find((root) => root === world.root) ?? roots[0]);
  backups.push(backup);
  await each(damagedRegions(), "Comparing with the backup", async (region) => {
    const copy = backup.regions.get(keyOf(region));
    if (!copy) return;
    region.backups.push({ file: copy.file, external: copy.external });
    region.looked = await lookAt(region);
  });
  await Promise.all(world.dats.filter(({ fault }) => fault).map(checkDat));
  showDamage();
  showMap({ fit: false });
}

const drop = $("#drop");
let depth = 0;
addEventListener("dragenter", () => drop.classList.toggle("over", ++depth > 0));
addEventListener("dragleave", () => drop.classList.toggle("over", --depth > 0));
addEventListener("dragover", (event) => event.preventDefault());
addEventListener("drop", (event) => {
  event.preventDefault();
  drop.classList.toggle("over", ((depth = 0), false));
  const files = fromDrop(event.dataTransfer, (fraction) => ($("#busy progress").value = fraction));
  guard(async () => {
    unpacking();
    await open(await files);
  })();
});

$("#sample")?.addEventListener("click", guard(async () => {
  unpacking();
  const answer = await fetch("sample.zip");
  if (!answer.ok) throw new Error("The sample world did not load.");
  await open(await fromArchive(await answer.blob()));
}));

$("#again").addEventListener("click", () => {
  world = undefined;
  $("#report").hidden = true;
  $("#start").hidden = false;
  document.body.classList.remove("opened");
  $("#start h1").focus();
});

$("#work").addEventListener("submit", (event) => {
  event.preventDefault();
  guard(build)();
});
$("#work").elements.salvage.addEventListener("change", guard(async () => {
  await each(damagedRegions(), "Looking again", async (region) => (region.looked = await lookAt(region)));
  showDamage();
}));
for (const name of ["slim", "margin", "seconds"]) $("#work").elements[name].addEventListener("input", () => slim().catch(fail));
$("#draw").addEventListener("click", () => draw(!map.drawing));
$("#add-area").addEventListener("click", () => {
  const input = $("#corners");
  const numbers = input.value.split(/[\s,;]+/).filter(Boolean).map(Number);
  if (numbers.length !== 4 || !numbers.every(Number.isFinite)) {
    input.setCustomValidity("Four numbers: x and z of a corner, then x and z of the opposite one");
    input.reportValidity();
    return;
  }
  const [x1, z1, x2, z2] = numbers.map((block) => Math.floor(block / 16));
  map.areas.push({
    dimension: dimension(),
    min: { x: Math.min(x1, x2), z: Math.min(z1, z2) },
    max: { x: Math.max(x1, x2), z: Math.max(z1, z2) },
  });
  input.value = "";
  showAreas();
});
$("#corners").addEventListener("input", ({ target }) => target.setCustomValidity(""));
$("#zoom-in").addEventListener("click", () => map.zoom(1.5));
$("#zoom-out").addEventListener("click", () => map.zoom(1 / 1.5));
$("#zoom-fit").addEventListener("click", () => map.fit());

map.onHover = (chunk) => {
  const text = chunk && [`Block ${chunk.x * 16}, ${chunk.z * 16}`];
  if (chunk?.present) {
    text.push(chunk.damaged ? "damaged" : chunk.ticks > 0 ? `players spent ${duration(chunk.ticks / 20)} here` : "never visited");
    if (chunk.removed) text.push("would go");
  }
  $("#hover").textContent = text?.join(", ") ?? "";
};

function duration(seconds) {
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))} s`;
  if (seconds < 3600) return `${Math.round(seconds / 60)} min`;
  return `${number.format(Math.round(seconds / 3600))} h`;
}

document.documentElement.classList.add("ready");
