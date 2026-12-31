// Does the heavy work away from the page. One message in, one message out.

import init, * as engine from "./pkg/untoast_wasm.js";
import { read, stream } from "./sources.js";
import { crc32 } from "./zip.js";

const ready = init();

/** Hands a region file, its .mcc files and its backups to the engine. */
async function job({ kind, dimension, x, z, file, external, backups }, bytes) {
  const job = new engine.Job(kind, dimension, x, z, bytes ?? (await read(file)));
  const add = async (files) => {
    for (const file of files) job.add_external(file.path.split("/").pop(), await read(file));
  };
  await add(external);
  for (const backup of backups) {
    job.add_backup(await read(backup.file));
    await add(backup.external);
  }
  return job;
}

async function written(region, work) {
  const looked = await job(region);
  try {
    const output = work(looked);
    if (!output) return null;
    const big = output.external_paths().map((path, i) => zippable(path, output.external_bytes(i)));
    return [zippable(region.path, output.bytes()), ...big];
  } finally {
    looked.free();
  }
}

const tasks = {
  classify: ({ paths }) => JSON.parse(engine.classify(paths)),
  level: async ({ file }) => JSON.parse(engine.level(await read(file))),
  forced: async ({ file }) => JSON.parse(engine.forced_chunks(await read(file))),
  forcedPaths: ({ dimension }) => engine.forced_chunk_paths(dimension),
  dat: async ({ file, strict }) => engine.dat_fault(await read(file), strict),
  plan: ({ summaries, chunks, options }) =>
    JSON.parse(engine.plan(JSON.stringify(summaries), JSON.stringify(chunks), JSON.stringify(options))),

  async check({ region, options }) {
    const looked = await job(region);
    try {
      return JSON.parse(looked.check(JSON.stringify(options)));
    } finally {
      looked.free();
    }
  },

  /** The files to write, the region file first. Nothing when it is fine as it is. */
  repair: async ({ region, options }) => written(region, (job) => job.repair(JSON.stringify(options))),
  trim: async ({ region, remove }) => written(region, (job) => job.trim(JSON.stringify(remove))),

  /** A file that goes to the zip unchanged. */
  async checksum({ file }) {
    let crc = 0;
    for await (const chunk of chunks(await stream(file))) crc = crc32(chunk, crc);
    return crc;
  },

  copy: async ({ file, path }) => zippable(path, await read(file)),
};

const zippable = (path, bytes) => ({ path, data: new Blob([bytes]), size: bytes.length, crc: crc32(bytes) });

// Safari cannot loop over a stream yet.
async function* chunks(stream) {
  const reader = stream.getReader();
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return;
    yield value;
  }
}

self.onmessage = async ({ data: { id, task, input } }) => {
  try {
    await ready;
    self.postMessage({ id, result: await tasks[task](input) });
  } catch (error) {
    self.postMessage({ id, error: String(error?.message ?? error) });
  }
};
