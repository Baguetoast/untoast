// The map: one pixel per chunk, the more you played there the more toasted it is.

const SIZE = 32; // chunks on a side of a region file
const DAY = 24 * 60 * 60 * 20; // in game ticks

export const has = (set, index) => (parseInt(set.substr((index >> 3) * 2, 2), 16) >> (index & 7)) & 1;

// From dough to well done.
const TOAST = [
  [243, 228, 192],
  [228, 190, 118],
  [201, 141, 66],
  [150, 90, 38],
  [104, 58, 26],
];

export function toast(ticks) {
  if (ticks <= 0) return TOAST[0];
  // A second already shows, a whole day is the darkest.
  const heat = 1 + Math.min(1, Math.log(1 + ticks / 20) / Math.log(1 + DAY / 20)) * (TOAST.length - 2);
  const low = Math.min(Math.floor(heat), TOAST.length - 2);
  return TOAST[low].map((from, i) => Math.round(from + (TOAST[low + 1][i] - from) * (heat - low)));
}

export class WorldMap {
  #canvas;
  #context;
  #tiles = new Map();
  #damaged = [];
  #view = { x: 0, z: 0, scale: 1 };
  #size = { width: 0, height: 0 };
  #queued = false;
  /** Until the visitor moves the map, it shows everything. */
  #whole = true;
  #drag;
  /** Areas to keep, in chunks. */
  areas = [];
  /** When true, dragging draws an area instead of moving the map. */
  drawing = false;
  onArea = () => {};
  onHover = () => {};

  constructor(canvas) {
    this.#canvas = canvas;
    this.#context = canvas.getContext("2d");
    new ResizeObserver(([{ contentRect }]) => this.#resize(contentRect)).observe(canvas);
    canvas.addEventListener("wheel", (event) => this.#wheel(event), { passive: false });
    canvas.addEventListener("pointerdown", (event) => this.#down(event));
    canvas.addEventListener("pointermove", (event) => this.#move(event));
    canvas.addEventListener("pointerup", (event) => this.#up(event));
    canvas.addEventListener("pointercancel", () => ((this.#drag = undefined), this.draw()));
    canvas.addEventListener("pointerleave", () => this.onHover());
    canvas.addEventListener("keydown", (event) => this.#key(event));
    matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => this.draw());
  }

  /** @param regions { x, z, summary, problems: [{ x, z, lost }] } */
  show(regions, { fit = true } = {}) {
    this.#tiles.clear();
    this.#damaged = regions.flatMap((region) => region.problems);
    for (const region of regions) this.#tiles.set(`${region.x},${region.z}`, { region, image: undefined });
    if (fit) this.fit();
    this.draw();
  }

  /** Fades what a slim would remove. `remove` maps "x,z" to a set of chunks. */
  fade(remove) {
    for (const [key, tile] of this.#tiles) {
      const set = remove?.get(key);
      if (tile.removed !== set) Object.assign(tile, { removed: set, image: undefined });
    }
    this.draw();
  }

  fit() {
    this.#whole = true;
    const all = [...this.#tiles.values()].map(({ region }) => region);
    if (!all.length || !this.#size.width) return;
    const span = (axis) => {
      const values = all.map((region) => region[axis]);
      return [Math.min(...values) * SIZE, (Math.max(...values) + 1) * SIZE];
    };
    const [[left, right], [top, bottom]] = [span("x"), span("z")];
    const { width, height } = this.#size;
    const scale = Math.min(width / (right - left), height / (bottom - top)) * 0.94;
    this.#view = { x: (left + right) / 2, z: (top + bottom) / 2, scale: Math.min(16, Math.max(0.02, scale)) };
    this.draw();
  }

  zoom(factor, at = { x: this.#size.width / 2, y: this.#size.height / 2 }) {
    this.#whole = false;
    const before = this.#chunkAt(at);
    this.#view.scale = Math.min(32, Math.max(0.02, this.#view.scale * factor));
    const after = this.#chunkAt(at);
    this.#view.x += before.x - after.x;
    this.#view.z += before.z - after.z;
    this.draw();
  }

  draw() {
    if (this.#queued) return;
    this.#queued = true;
    requestAnimationFrame(() => {
      this.#queued = false;
      this.#paint();
    });
  }

  #paint() {
    const context = this.#context;
    const ratio = this.#canvas.width / (this.#size.width || 1);
    const { width, height } = this.#size;
    const { x, z, scale } = this.#view;
    context.setTransform(ratio, 0, 0, ratio, 0, 0);
    context.clearRect(0, 0, width, height);
    context.imageSmoothingEnabled = scale < 1;
    const left = (chunk) => (chunk - x) * scale + width / 2;
    const top = (chunk) => (chunk - z) * scale + height / 2;
    const side = SIZE * scale;

    for (const tile of this.#tiles.values()) {
      const [px, py] = [left(tile.region.x * SIZE), top(tile.region.z * SIZE)];
      if (px > width || py > height || px + side < 0 || py + side < 0) continue;
      tile.image ??= this.#render(tile);
      context.drawImage(tile.image, px, py, side, side);
    }

    const style = getComputedStyle(this.#canvas);
    for (const { x, z } of this.#areaList()) {
      context.strokeStyle = style.getPropertyValue("--keep");
      context.lineWidth = 2;
      context.setLineDash([6, 4]);
      context.strokeRect(left(x[0]), top(z[0]), (x[1] + 1 - x[0]) * scale, (z[1] + 1 - z[0]) * scale);
      context.setLineDash([]);
    }

    // Damage stays visible from far away.
    const dot = Math.max(scale, 5);
    context.fillStyle = style.getPropertyValue("--damage");
    context.strokeStyle = style.getPropertyValue("--map");
    context.lineWidth = 1;
    for (const { x, z } of this.#damaged) {
      const [px, py] = [left(x + 0.5) - dot / 2, top(z + 0.5) - dot / 2];
      context.fillRect(px, py, dot, dot);
      if (dot > scale) context.strokeRect(px - 0.5, py - 0.5, dot + 1, dot + 1);
    }
  }

  #areaList() {
    const areas = this.areas.map(({ min, max }) => ({ x: [min.x, max.x], z: [min.z, max.z] }));
    if (this.#drag?.area) areas.push(this.#drag.area);
    return areas;
  }

  #render({ region: { summary }, removed }) {
    const image = new ImageData(SIZE, SIZE);
    for (let i = 0; i < SIZE * SIZE; i++) {
      if (!has(summary.present, i)) continue;
      image.data.set(toast(summary.inhabited[i]), i * 4);
      image.data[i * 4 + 3] = removed && has(removed, i) ? 40 : 255;
    }
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = SIZE;
    canvas.getContext("2d").putImageData(image, 0, 0);
    return canvas;
  }

  #resize({ width, height }) {
    this.#size = { width, height };
    this.#canvas.width = Math.round(width * devicePixelRatio);
    this.#canvas.height = Math.round(height * devicePixelRatio);
    if (this.#whole) this.fit();
    this.draw();
  }

  #chunkAt({ x, y }) {
    const { width, height } = this.#size;
    return {
      x: (x - width / 2) / this.#view.scale + this.#view.x,
      z: (y - height / 2) / this.#view.scale + this.#view.z,
    };
  }

  #wheel(event) {
    // Leave the page its scrolling, as maps usually do.
    if (!event.ctrlKey && !event.metaKey && document.activeElement !== this.#canvas) return;
    event.preventDefault();
    this.zoom(Math.exp(-event.deltaY / 300), { x: event.offsetX, y: event.offsetY });
  }

  #down(event) {
    if (event.button !== 0) return;
    this.#canvas.setPointerCapture(event.pointerId);
    const at = { x: event.offsetX, y: event.offsetY };
    this.#drag = { at, from: this.#chunkAt(at) };
  }

  #move(event) {
    const at = { x: event.offsetX, y: event.offsetY };
    const chunk = this.#chunkAt(at);
    this.onHover(this.#describe(Math.floor(chunk.x), Math.floor(chunk.z)));
    if (!this.#drag) return;
    if (this.drawing) {
      const span = (axis) => [this.#drag.from[axis], chunk[axis]].map(Math.floor).sort((a, b) => a - b);
      this.#drag.area = { x: span("x"), z: span("z") };
    } else {
      this.#whole = false;
      this.#view.x -= (at.x - this.#drag.at.x) / this.#view.scale;
      this.#view.z -= (at.y - this.#drag.at.y) / this.#view.scale;
      this.#drag.at = at;
    }
    this.draw();
  }

  #up() {
    const area = this.#drag?.area;
    this.#drag = undefined;
    if (area) this.onArea({ min: { x: area.x[0], z: area.z[0] }, max: { x: area.x[1], z: area.z[1] } });
    this.draw();
  }

  #key(event) {
    const step = 60 / this.#view.scale;
    const actions = {
      ArrowLeft: () => (this.#view.x -= step),
      ArrowRight: () => (this.#view.x += step),
      ArrowUp: () => (this.#view.z -= step),
      ArrowDown: () => (this.#view.z += step),
      "+": () => this.zoom(1.4),
      "=": () => this.zoom(1.4),
      "-": () => this.zoom(1 / 1.4),
      0: () => this.fit(),
    };
    if (event.ctrlKey || event.metaKey || !actions[event.key]) return;
    event.preventDefault();
    this.#whole = false;
    actions[event.key]();
    this.draw();
  }

  #describe(x, z) {
    const tile = this.#tiles.get(`${Math.floor(x / SIZE)},${Math.floor(z / SIZE)}`);
    const index = (((z % SIZE) + SIZE) % SIZE) * SIZE + (((x % SIZE) + SIZE) % SIZE);
    if (!tile || !has(tile.region.summary.present, index)) return { x, z };
    const damaged = this.#damaged.some((chunk) => chunk.x === x && chunk.z === z);
    const removed = Boolean(tile.removed && has(tile.removed, index));
    return { x, z, ticks: tile.region.summary.inhabited[index], damaged, removed, present: true };
  }
}
