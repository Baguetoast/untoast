// Turns what the visitor gives (a folder, a .zip, a .tar.gz) into a flat list of
// files: { path, blob, size, packed }. Nothing is read before it is needed.
// `packed` says where the data is when `blob` is a whole zip.

const text = new TextDecoder();

/** Reads one file of the list. Also used by the workers. */
export async function read(file) {
  return new Uint8Array(await new Response(await stream(file)).arrayBuffer());
}

export async function stream(file) {
  if (!file.packed) return file.blob.stream();
  const { method } = file.packed;
  const data = await packedData(file);
  if (method === 0) return data.stream();
  if (method === 8) return data.stream().pipeThrough(new DecompressionStream("deflate-raw"));
  throw new Error(`${file.path} uses a zip compression that browsers cannot read`);
}

/** The bytes of a zip entry, still compressed. */
export async function packedData({ blob, packed: { offset, length } }) {
  // The local header has its own name and extra fields, of other lengths.
  const header = new DataView(await blob.slice(offset, offset + 30).arrayBuffer());
  if (header.byteLength < 30 || header.getUint32(0, true) !== 0x04034b50) throw new Error("This zip file is damaged");
  const start = offset + 30 + header.getUint16(26, true) + header.getUint16(28, true);
  return blob.slice(start, start + length);
}

/** Files of an <input>, or a single archive. */
export async function fromInput(files, onProgress) {
  if (files.length === 1 && !files[0].webkitRelativePath) return fromArchive(files[0], onProgress);
  return Array.from(files, (blob) => ({ path: blob.webkitRelativePath || blob.name, blob, size: blob.size }));
}

export async function fromArchive(blob, onProgress) {
  const magic = new Uint8Array(await blob.slice(0, 4).arrayBuffer());
  if (magic[0] === 0x50 && magic[1] === 0x4b) return fromZip(blob);
  if (magic[0] === 0x1f && magic[1] === 0x8b) {
    let done = 0;
    const count = new TransformStream({
      transform(chunk, out) {
        onProgress?.((done += chunk.length) / blob.size);
        out.enqueue(chunk);
      },
    });
    return fromTar(blob.stream().pipeThrough(count).pipeThrough(new DecompressionStream("gzip")));
  }
  if (/\.tar$/i.test(blob.name)) return fromTar(blob.stream());
  throw new Error("Give a folder, a .zip or a .tar.gz. Extract other archives first.");
}

/** Everything dropped on the page. Call it during the event: the browser empties the list right after. */
export function fromDrop(dataTransfer, onProgress) {
  const entries = Array.from(dataTransfer.items, (item) => item.webkitGetAsEntry?.()).filter(Boolean);
  const files = Array.from(dataTransfer.files);
  return (async () => {
    if (entries.length === 1 && entries[0].isFile) return fromArchive(files[0], onProgress);
    const out = [];
    for (const entry of entries) await walk(entry, out);
    return out;
  })();
}

async function walk(entry, out) {
  if (entry.isFile) {
    const blob = await new Promise((ok, no) => entry.file(ok, no));
    out.push({ path: entry.fullPath.slice(1), blob, size: blob.size });
    return;
  }
  const reader = entry.createReader();
  // Gives a hundred names at a time, then none.
  for (;;) {
    const some = await new Promise((ok, no) => reader.readEntries(ok, no));
    if (!some.length) return;
    await Promise.all(some.map((child) => walk(child, out)));
  }
}

async function fromZip(blob) {
  const tailStart = Math.max(0, blob.size - 65_557);
  const tail = new DataView(await blob.slice(tailStart).arrayBuffer());
  let end = tail.byteLength - 22;
  while (end >= 0 && tail.getUint32(end, true) !== 0x06054b50) end--;
  if (end < 0) throw new Error("This zip file is cut or damaged. Extract what you can, then give the folder.");
  let count = tail.getUint16(end + 10, true);
  let size = tail.getUint32(end + 12, true);
  let start = tail.getUint32(end + 16, true);
  if (end >= 20 && tail.getUint32(end - 20, true) === 0x07064b50) {
    const at = Number(tail.getBigUint64(end - 20 + 8, true));
    const wide = new DataView(await blob.slice(at, at + 56).arrayBuffer());
    count = Number(wide.getBigUint64(32, true));
    size = Number(wide.getBigUint64(40, true));
    start = Number(wide.getBigUint64(48, true));
  }
  const bytes = new Uint8Array(await blob.slice(start, start + size).arrayBuffer());
  const view = new DataView(bytes.buffer);
  const files = [];
  for (let at = 0; count > 0 && at + 46 <= bytes.length; count--) {
    if (view.getUint32(at, true) !== 0x02014b50) throw new Error("This zip file is damaged");
    const [nameLength, extraLength, commentLength] = [28, 30, 32].map((i) => view.getUint16(at + i, true));
    const path = text.decode(bytes.subarray(at + 46, at + 46 + nameLength)).replaceAll("\\", "/");
    const file = {
      path,
      blob,
      size: view.getUint32(at + 24, true),
      packed: {
        method: view.getUint16(at + 10, true),
        crc: view.getUint32(at + 16, true),
        length: view.getUint32(at + 20, true),
        offset: view.getUint32(at + 42, true),
      },
    };
    if (view.getUint16(at + 8, true) & 1) throw new Error("This zip file has a password. Extract it first.");
    widen(file, view, at + 46 + nameLength, extraLength);
    if (!path.endsWith("/")) files.push(file);
    at += 46 + nameLength + extraLength + commentLength;
  }
  return files;
}

/** Zip64: numbers too big for 32 bits are in an extra field, in this order. */
function widen(file, view, at, length) {
  for (const end = at + length; at + 4 <= end; at += 4 + view.getUint16(at + 2, true)) {
    if (view.getUint16(at, true) !== 1) continue;
    let field = at + 4;
    const next = () => Number(view.getBigUint64((field += 8) - 8, true));
    if (file.size === 0xffffffff) file.size = next();
    if (file.packed.length === 0xffffffff) file.packed.length = next();
    if (file.packed.offset === 0xffffffff) file.packed.offset = next();
  }
}

const CUT = "This archive is cut before its end";

async function fromTar(input) {
  const files = [];
  const reader = input.getReader();
  let chunk = new Uint8Array(0);
  // Gives `length` bytes as pieces, without gluing them together, or nothing at the end.
  const take = async (length) => {
    const pieces = [];
    while (length > 0) {
      if (!chunk.length) {
        const { done, value } = await reader.read();
        if (done && !pieces.length) return null;
        if (done) throw new Error(CUT);
        chunk = value;
        continue;
      }
      const piece = chunk.subarray(0, length);
      chunk = chunk.subarray(piece.length);
      length -= piece.length;
      pieces.push(piece);
    }
    return pieces;
  };
  const glue = async (pieces) => new Uint8Array(await new Blob(pieces).arrayBuffer());
  let longName;
  for (;;) {
    const pieces = await take(512);
    if (!pieces) break;
    const header = await glue(pieces);
    if (!header.some(Boolean)) break;
    const field = (at, length) => text.decode(header.subarray(at, at + length)).split("\0")[0];
    const size = header[124] & 0x80
      ? header.subarray(125, 136).reduce((n, byte) => n * 256 + byte, 0)
      : parseInt(field(124, 12).trim() || "0", 8);
    if (Number.isNaN(size)) throw new Error("This archive is damaged");
    const body = await take(size);
    await take((512 - (size % 512)) % 512);
    if (!body) throw new Error(CUT);
    const type = String.fromCharCode(header[156] || 48);
    if (type === "L") {
      longName = text.decode(await glue(body)).split("\0")[0];
    } else if (type === "x") {
      longName = /(?:^|\n)\d+ path=(.*)\n/.exec(text.decode(await glue(body)))?.[1];
    } else {
      const prefix = field(257, 5) === "ustar" ? field(345, 155) : "";
      const path = longName ?? (prefix ? `${prefix}/${field(0, 100)}` : field(0, 100));
      longName = undefined;
      if (type === "0") files.push({ path: path.replace(/^\.\//, ""), blob: new Blob(body), size });
    }
  }
  return files;
}

/** Folders that hold a world, as path prefixes ending with `/`, or "" for the top. */
export function findWorlds(files) {
  const roots = new Set();
  for (const { path } of files) {
    const match =
      /^(.*\/)?level\.dat(?:_old)?$/.exec(path) ??
      /^(.*?\/)?(?:dimensions\/minecraft\/overworld\/|DIM-?1\/)?region\/r\.-?\d+\.-?\d+\.mca$/.exec(path);
    if (match && !path.includes(".untoast-")) roots.add(match[1] ?? "");
  }
  // A backup kept inside a world is not another world.
  return [...roots].filter((root) => ![...roots].some((other) => other !== root && root.startsWith(other))).sort();
}
