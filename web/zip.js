// Writes a .zip. Files are stored as they are: region files are compressed already.

const crcTable = Uint32Array.from({ length: 256 }, (_, n) => {
  for (let k = 0; k < 8; k++) n = n & 1 ? 0xedb88320 ^ (n >>> 1) : n >>> 1;
  return n;
});

export function crc32(bytes, crc = 0) {
  crc = ~crc;
  for (let i = 0; i < bytes.length; i++) crc = crcTable[(crc ^ bytes[i]) & 255] ^ (crc >>> 8);
  return ~crc >>> 0;
}

/**
 * @param files { path, data (Blob or bytes), crc, size, length, method, date }.
 *   `length` and `method` are only for data that is compressed already.
 */
export function zip(files) {
  const parts = [];
  const directory = [];
  let offset = 0;
  const push = (list, bytes) => (list.push(bytes), bytes.size ?? bytes.length);

  for (const { path, data, crc, size, method = 0, length = size, date = new Date() } of files) {
    const name = new TextEncoder().encode(path);
    // Numbers too big for 32 bits go to an extra field, always in this order. Both
    // sizes go together.
    const huge = size > 0xfffffffe || length > 0xfffffffe;
    const far = offset > 0xfffffffe;
    const wide = (...numbers) =>
      numbers.length ? pack([[2, 1], [2, 8 * numbers.length], ...numbers.map((n) => [8, n])]) : new Uint8Array(0);
    const sizes = huge ? [size, length] : [];
    const day = ((date.getFullYear() - 1980) << 9) | ((date.getMonth() + 1) << 5) | date.getDate();
    const time = (date.getHours() << 11) | (date.getMinutes() << 5) | (date.getSeconds() >> 1);
    const common = [
      [2, 0x0800], // names are in UTF-8
      [2, method],
      [2, time],
      [2, day],
      [4, crc],
      [4, huge ? 0xffffffff : length],
      [4, huge ? 0xffffffff : size],
      [2, name.length],
    ];
    const near = wide(...sizes);
    const extra = wide(...sizes, ...(far ? [offset] : []));
    directory.push(
      pack([
        [4, 0x02014b50],
        [2, 45],
        [2, 45],
        ...common,
        [2, extra.length],
        [2, 0],
        [2, 0],
        [2, 0],
        [4, 0],
        [4, far ? 0xffffffff : offset],
      ]),
      name,
      extra,
    );
    offset += push(parts, pack([[4, 0x04034b50], [2, 45], ...common, [2, near.length]]));
    offset += push(parts, name);
    offset += push(parts, near);
    offset += push(parts, data);
  }

  const count = files.length;
  const size = directory.reduce((sum, bytes) => sum + bytes.length, 0);
  const end = offset + size;
  const wide = offset > 0xfffffffe || count > 0xfffe;
  if (wide) {
    directory.push(
      pack([[4, 0x06064b50], [8, 44], [2, 45], [2, 45], [4, 0], [4, 0], [8, count], [8, count], [8, size], [8, offset]]),
      pack([[4, 0x07064b50], [4, 0], [8, end], [4, 1]]),
    );
  }
  const short = (n, max) => (wide ? max : n);
  directory.push(
    pack([
      [4, 0x06054b50],
      [2, 0],
      [2, 0],
      [2, short(count, 0xffff)],
      [2, short(count, 0xffff)],
      [4, short(size, 0xffffffff)],
      [4, short(offset, 0xffffffff)],
      [2, 0],
    ]),
  );
  return new Blob([...parts, ...directory], { type: "application/zip" });
}

/** Little-endian numbers, given as [bytes, value]. */
function pack(fields) {
  const view = new DataView(new ArrayBuffer(fields.reduce((sum, [length]) => sum + length, 0)));
  let at = 0;
  for (const [length, value] of fields) {
    if (length === 2) view.setUint16(at, value, true);
    else if (length === 4) view.setUint32(at, value, true);
    else view.setBigUint64(at, BigInt(value), true);
    at += length;
  }
  return new Uint8Array(view.buffer);
}
