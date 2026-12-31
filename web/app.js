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
    else if (known) world.dats.push({ path: file.path, strict: known.type !== "data", player: known.type === "player" });
  });
  for (const [key, file] of big) world.regions.get(key)?.external.push(file);
  // The game writes a player to a new file, then swaps. Stopped between the two,
  // only the old one is left.
  const old = inside.map(({ path }) => path.replace(/_old$/, "")).filter((path) => path.endsWith(".dat") && !world.files.has(path));
  const olds = await pool.run("classify", { paths: old });
  old.forEach((path, i) => olds[i]?.type === "player" && world.dats.push({ path, strict: true, player: true }));

  const levels = ["level.dat", "level.dat_old"].map((name) => world.files.get(name)).filter(Boolean);
  world.level = {};
  for (const file of levels) {
    const level = await pool.run("level", { file }).catch(() => undefined);
    if (!level) continue;
    Object.assign(world, { level, levelFile: file });
    break;
  }
  const seed = world.files.get(await pool.run("seedPath", {}));
  if (seed) world.level.seed ??= await pool.run("seed", { file: seed }).catch(() => undefined);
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
  if (!world.files.has("level.dat")) world.dats.push({ path: "level.dat", strict: true });

  await each([...world.regions.values()], "Reading the world", async (region) => {
    region.looked = await lookAt(region).catch((error) => ({ error: error.message }));
  });
  await each(world.dats, "Reading the players", checkDat);
  await protect();
  show();
}

/** Looks at a .dat file and for a good copy of it. */
async function checkDat(dat) {
  const file = world.files.get(dat.path);
  const fault = file ? await pool.run("dat", { file, strict: dat.strict }) : { text: "the file is missing" };
  // Nothing says that a file too big to open is damaged, so no copy may replace it.
  dat.unchecked = !!fault?.unchecked;
  dat.fault = dat.unchecked ? undefined : fault?.text;
  dat.copy = undefined;
  if (!dat.fault) return;
  const name = dat.path.split("/").pop();
  const twins = dat.player ? [`players/data/${name}`, `playerdata/${name}`] : [dat.path];
  const copies = [
    [world.files.get(`${dat.path}_old`), `${name}_old`],
    // These files do not say when they were saved, but their world does.
    ...backups.toSorted((a, b) => (b.level.played ?? 0) - (a.level.played ?? 0)).flatMap((backup) => twins.map((path) => [backup.files.get(path), "your backup"])),
  ];
  for (const [copy, from] of copies) {
    if (copy && !(await pool.run("dat", { file: copy, strict: true }))) {
      Object.assign(dat, { copy, from });
      return;
    }
  }
}

const DOUBTS = {
  modded: "a mod made it, and may keep things there that no game can make again",
  unvisited: "nobody ever went there, so it may be a map made in an editor",
  no_spawn: "level.dat cannot be read, and it says where the spawn is. Repair the world first, then open the new one",
};

/** What a slim must not touch: chunks that are force-loaded or around the spawn, old structures, whole dimensions. */
async function protect() {
  world.dimensions = new Map();
  for (const region of world.regions.values()) {
    if (region.kind !== "region" || !region.looked?.summary) continue;
    const { dimension, name, overworld } = region;
    if (!world.dimensions.has(dimension)) world.dimensions.set(dimension, { name, overworld, forced: [], structures: [] });
  }
  await Promise.all([...world.dimensions].map(async ([dimension, entry]) => {
    const summaries = terrain(dimension).map(({ looked }) => looked.summary);
    entry.spared = DOUBTS[await pool.run("doubt", { dimension, summaries, level: !!world.levelFile })];
    for (const [task, paths] of Object.entries(await pool.run("lists", { dimension }))) {
      for (const file of paths.map((path) => world.files.get(path)).filter(Boolean)) {
        try {
          entry[task].push(...(await pool.run(task, { file })));
        } catch {
          entry.spared = `${file.path} cannot be read, and it says what to keep`;
        }
      }
    }
    if (world.levelFile) entry.forced.push(...(await pool.run("spawn", { file: world.levelFile, dimension })));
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
  found: ["whole", "Saved: it was still complete in the file"],
  earlier: ["older", "Saved from an earlier copy, still in the file"],
  backup: ["older", "Saved: complete in your backup"],
  rebuilt: ["whole", "Harmless: the game rebuilds it"],
  moved: ["whole", "Nothing is lost: there was one address too many"],
  left: ["left", "Left as it is: it belongs somewhere else"],
  lost: ["lost", "Lost: the game will generate it again"],
};

function remedy({ remedy, kept, out_of, chests, whole, older }, { maybe_older }, kind) {
  if (maybe_older) return ["maybe", "Saved: it was still complete in the file, but maybe not as last saved"];
  if (remedy !== "partial") {
    const [state, text] = REMEDIES[remedy];
    return [state, older ? `${text}, ${duration(older)} older` : text];
  }
  if (whole) return ["whole", "Saved, though a few blocks may differ"];
  if (kind === "entities") return ["part", `Partly saved: ${kept} of ${plural(out_of, "animal")}`];
  if (chests) return ["part", "Partly saved: all its blocks and chests, but not everything else"];
  if (kept === out_of) return ["part", "Partly saved: all its blocks, but not all its chests, signs and animals"];
  return ["part", `Partly saved: ${kept} of ${plural(out_of, "section")}`];
}

const FILE_FAULTS = {
  header_wiped: "the file header is blank",
  header_cut: "the file is cut before the end of its header",
  emptied: "the file is empty, but it had chunks",
};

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
  const tally = { whole: 0, maybe: 0, older: 0, part: 0, left: 0, lost: 0 };
  const row = (where, what, [state, text]) => rows.push({ where, what, state, text });
  for (const { path, fault, copy, from } of world.dats) {
    if (fault) row(path, fault, copy ? ["whole", `Saved: good copy in ${from}`] : ["lost", "No good copy: left as it is"]);
  }
  let chunks = 0;
  for (const { path, kind, looked } of seen()) {
    if (looked.error) row(path, looked.error, ["lost", "Cannot be read: left as it is"]);
    const fault = FILE_FAULTS[looked.report?.fault];
    if (fault && !looked.report.problems.length) {
      const state = looked.report.stays ? ["lost", "Nothing in it can be read: left as it is"] : ["whole", "Harmless: the game makes it again"];
      row(path, fault, state);
    }
    looked.report?.problems.forEach((problem, i) => {
      const [state, text] = remedy(problem, looked.problems[i], kind);
      chunks++;
      tally[state]++;
      row(path, looked.problems[i].text, [state, text]);
    });
  }
  const files = new Set(rows.map(({ where }) => where)).size;
  const healthy = seen().reduce((sum, { kind, looked }) => sum + (kind === "region" ? (looked.report?.healthy ?? 0) : 0), 0);
  const verdict = $("#verdict");
  verdict.dataset.state = rows.length ? "damaged" : "healthy";
  verdict.textContent = rows.length
    ? `${chunks ? plural(chunks, "damaged chunk") : plural(rows.length, "damaged file")}, in ${plural(files, "file")}. ${number.format(healthy)} ${healthy === 1 ? "is" : "are"} fine.`
    : `Nothing is damaged. All ${plural(healthy, "chunk")} read fine.`;

  $("#damage").hidden = !rows.length;
  $("#details").hidden = !rows.length;
  let named = false;
  // "4 chunks", then only "3", "2"…
  const some = (count) => (named ? number.format(count) : ((named = true), plural(count, "chunk")));
  $("#outcome").textContent = [
    tally.whole && `${some(tally.whole)} can be saved whole`,
    tally.maybe && `${some(tally.maybe)} can be saved whole but maybe not as last saved`,
    tally.older && `${some(tally.older)} can come back from an older copy`,
    tally.part && `${some(tally.part)} can be saved in part`,
    tally.left && `${some(tally.left)} will stay as ${tally.left === 1 ? "it is" : "they are"}`,
    tally.lost && `${some(tally.lost)} ${tally.lost === 1 ? "is" : "are"} lost and will be generated again`,
  ].filter(Boolean).join(", ") + (chunks ? "." : "");
  showNotes();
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

/** What is not damage, but worth knowing. */
function showNotes() {
  const reports = seen().filter(({ looked }) => looked.report).map(({ path, looked }) => ({ path, ...looked.report }));
  const total = (count) => reports.reduce((sum, report) => sum + count(report), 0);
  const [unlisted, unknown] = [total(({ unlisted }) => unlisted.length), total(({ unknown }) => unknown)];
  const blank = reports.filter(({ healthy, unknown, problems, unlisted }) => !healthy && !unknown && !problems.length && unlisted.length > 1);
  const unchecked = world.dats.filter((dat) => dat.unchecked);
  const notes = [
    backups.some(({ verified }) => !verified) && "Nothing proves that your backup is of this world: one of the two has no level.dat with a seed.",
    ...unchecked.map(({ path }) => `${path} is too big to be checked, and left as it is.`),
    ...blank.map(({ path }) => `No chunk is listed any more in ${path}, but some are still there.`),
    ...reports.filter(({ fault }) => fault?.renamed).map(({ path, fault: { renamed: { from } } }) =>
      `${path} holds the chunks of r.${from.x}.${from.z}.mca. Somebody renamed it; left as it is.`),
    unlisted && `${plural(unlisted, "chunk")} no longer listed by their file can still be read. Usually deleted on purpose; if not, the command line tool brings them back with repair --resurrect.`,
    unknown && `${plural(unknown, "chunk")} in a format of a mod, of a later version, or too big: not checked, left as they are.`,
  ].filter(Boolean);
  $("#notes").replaceChildren(...notes.map((textContent) => Object.assign(document.createElement("li"), { textContent })));
  $("#notes").hidden = !notes.length;
}

// Slimming --------------------------------------------------------------------

/** dimension -> { tally, remove: Map("x,z" -> chunks) } */
let plans = new Map();
let latest = 0;

async function planAll() {
  const plans = new Map();
  const slimmed = [...world.dimensions].filter(([, { spared }]) => !spared);
  await Promise.all(slimmed.map(async ([dimension, entry]) => {
    const pets = seen().filter((region) => region.dimension === dimension && region.kind === "entities");
    const { tally, remove } = await pool.run("plan", {
      summaries: terrain(dimension).map(({ looked }) => looked.summary),
      chunks: [...entry.forced, ...pets.flatMap(({ looked }) => looked.cared_for ?? [])],
      options: { ...options().slim, structures: entry.structures, keep: map.areas.filter((area) => area.dimension === dimension) },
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
    after += plans.has(region.dimension) ? sizeAfter(region, plans.get(region.dimension).remove.get(`${region.x},${region.z}`)) : region.file.size;
  }
  $("#gain").textContent = after < before
    ? `${removed ? `${plural(removed, "chunk")} nobody needs` : "No chunk to remove, but the files have holes"}: ${size(before)} would become about ${size(after)}.`
    : "Nothing to gain here: every chunk was visited, or is next to one that was.";
  const spared = [...world.dimensions.values()].filter(({ spared }) => spared);
  const { repair } = $("#work").elements;
  const stuck = damagedRegions().filter(({ looked }) => looked.report.stays || !repair.checked).length;
  $("#spared").textContent = [
    ...spared.map(({ name, spared }) => `${name} is left alone: ${spared}.`),
    stuck && `${plural(stuck, "damaged file")} will not be made smaller.`,
  ].filter(Boolean).join(" ");
  $("#slim-options").hidden = !on;
}

function sizeAfter({ file, looked }, remove) {
  if (looked.damaged || looked.error) return file.size;
  const total = (keep) => looked.sectors.reduce((sum, sectors, i) => sum + (keep(i) ? sectors : 0), 0);
  // Nobody counted the room of the chunks that no list names.
  if (looked.loose.length) return file.size - (remove ? total((i) => has(remove, i)) * 4096 : 0);
  const kept = total((i) => !remove || !has(remove, i));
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
  const gone = new Set();
  const add = (files) => files.forEach((file) => changed.set(file.path, file));
  const before = [...world.regions.values()].map((region) => ({ ...region }));

  try {
    if (wanted.repair) {
      await each(damagedRegions(), "Repairing", async (region) => {
        const repaired = await pool.run("repair", { region: bare(region), options: options().repair });
        if (!repaired) return;
        add(repaired.files);
        // Big chunks just written come last, and so replace the old ones.
        const [file, ...big] = repaired.files.map(({ path, data, size }) => ({ path, blob: data, size }));
        Object.assign(region, { file, external: [...region.external, ...big], backups: [] });
        if (wanted.slim) region.looked = await lookAt(region);
      });
      const dats = world.dats.filter(({ fault, copy }) => fault && copy);
      add(await Promise.all(dats.map(({ path, copy }) => pool.run("copy", { path, file: copy }))));
    }
    if (wanted.slim) {
      const plans = await planAll();
      const targets = seen().filter(({ dimension, looked }) => plans.has(dimension) && !looked.damaged && !looked.error);
      await each(targets, "Removing chunks", async (region) => {
        const { dimension, x, z, looked } = region;
        const remove = plans.get(dimension).remove.get(`${x},${z}`);
        const trimmed = await pool.run("trim", { region: bare(region), remove, loose: looked.loose });
        if (!trimmed) return;
        add(trimmed.files);
        trimmed.gone.forEach((path) => gone.add(path));
      });
    }
  } finally {
    // The page keeps showing the world as it was given.
    world.regions = new Map(before.map((region) => [keyOf(region), region]));
  }
  if (!changed.size) throw new Error("Nothing to change with these settings.");

  const whole = $("#whole").checked;
  const files = whole ? await everything(changed, gone) : [...changed.values()];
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
async function everything(changed, gone) {
  const kept = [...world.files.values()].filter(({ path }) => !changed.has(path) && !gone.has(path));
  const files = await each(kept, "Packing the world", async (file) => {
    const { whole: path, size, blob, packed } = file;
    const date = blob instanceof File ? new Date(blob.lastModified) : undefined;
    // What comes from a zip goes back as it was, without unpacking it.
    if (packed) return { path, size, crc: packed.crc, method: packed.method, length: packed.length, data: await packedData(file), date };
    return { path, size, data: blob, date, crc: await pool.run("checksum", { file }) };
  });
  // An empty file only serves to replace another one.
  const news = [...changed.values()].filter(({ size }) => size);
  return [...files, ...news.map((file) => ({ ...file, path: world.root + file.path }))];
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
  const folder = (root) => root.split("/").at(-2);
  const twins = roots.length > 1 ? roots.filter((root) => folder(root) && folder(root) === folder(world.root)) : roots;
  if (twins.length !== 1) throw new Error("This backup holds several worlds. Give only the folder of this one.");
  const backup = await index(files, twins[0]);
  const [ours, theirs] = [world, backup].map(({ level }) => level.seed);
  if (ours && theirs && ours !== theirs) throw new Error("This is a backup of another world: it was not made from the same seed.");
  backup.verified = !!ours && ours === theirs;
  backups.push(backup);
  const suspects = seen().filter(({ looked, file }) => looked.damaged || !file.size);
  await each(suspects, "Comparing with the backup", async (region) => {
    const copy = backup.regions.get(keyOf(region));
    if (!copy) return;
    region.backups.push({ file: copy.file, external: copy.external });
    region.looked = await lookAt(region);
  });
  await Promise.all(world.dats.filter(({ fault }) => fault).map(checkDat));
  showDamage();
  showMap({ fit: false });
  await slim();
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
for (const name of ["repair", "slim", "margin", "seconds"]) $("#work").elements[name].addEventListener("input", () => slim().catch(fail));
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
  if (seconds < 48 * 3600) return `${Math.round(seconds / 3600)} h`;
  return plural(Math.round(seconds / 86_400), "day");
}

document.documentElement.classList.add("ready");
