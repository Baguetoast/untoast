<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/banner-dark.webp">
    <img src=".github/assets/banner-light.webp" alt="untoast. Your Minecraft world is toast? Untoast it. By BagueToast." width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://baguetoast.github.io/untoast/"><img src="https://img.shields.io/badge/try_it-in_your_browser-DA6601?style=for-the-badge" alt="Try it in your browser"></a>
  <a href="https://github.com/Baguetoast/untoast/releases"><img src="https://img.shields.io/badge/download-Windows_·_macOS_·_Linux-432D1E?style=for-the-badge" alt="Download for Windows, macOS or Linux"></a>
</p>

<p align="center">
  <a href="https://github.com/Baguetoast/untoast/actions/workflows/ci.yml"><img src="https://github.com/Baguetoast/untoast/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/Minecraft_Java-1.2.1_to_26.x-5B8C3A" alt="Minecraft Java 1.2.1 to 26.x">
  <img src="https://img.shields.io/badge/made_with-Rust-432D1E" alt="Made with Rust">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-DA6601" alt="MIT license"></a>
</p>

**untoast finds corrupted chunks in a Minecraft Java world and repairs them.** It also makes worlds smaller by
removing the chunks nobody ever visited. Use it [in your browser](https://baguetoast.github.io/untoast/), where nothing
is uploaded, or on the command line of a server.

```console
$ untoast repair world --apply
Toasted World  Minecraft 26.1  27.1 MB · world

  Overworld                     6,366 chunks  9 damaged

  dimensions/minecraft/overworld/region/r.0.0.mca
    chunk 1, 1: its checksum is wrong  → an earlier save of it was still in this file
    chunk 30, 5: its compressed data is damaged  → 3 of its 5 sections can be saved
    …
  9 damaged chunks in 3 files. Saved: 4 from an older copy, 3 in part. Lost: 2.
  Repaired.
  The original files are in world.untoast-20261231-021727
```

<p align="center">
  <img src=".github/assets/web.webp" alt="The web page: a map of the world coloured by time played, with the damaged chunks marked, and the repair options next to it" width="900">
</p>

## Why another tool

A server crash, a full disk or a bad USB stick, and Minecraft greets you with one of these:

```text
java.util.zip.ZipException: incorrect data check
Chunk [12, -4] stream is truncated
Region file r.0.-1.mca has truncated header
```

Then it does the worst possible thing: it generates a brand new chunk where your house was.

But the house is often still there. When Minecraft saves a chunk that no longer fits, it writes it somewhere else in the
file and **leaves the old version behind**. untoast looks for it. We did not find another tool that does.

| | untoast | [MCA Selector] | [Region Fixer] | [Thanos] |
|---|:---:|:---:|:---:|:---:|
| Finds damaged chunks | ✅ | | ✅ | |
| Brings back the older copy left in the same file | ✅ | | | |
| Takes only the damaged chunks from a backup | ✅ | by hand | ✅ | |
| Keeps the readable part of a broken chunk | ✅ | | | |
| Removes unvisited chunks | ✅ | ✅ | | ✅ |
| …without cutting a village or an end city in half | ✅ | | | |
| Knows the folders of Minecraft 26.1 and later | ✅ | ✅ | | ✅ |
| Reads LZ4 and oversized chunks (`.mcc`) | ✅ | ✅ | | ✅ |
| Built-in undo | ✅ | | | |
| Runs in | browser, terminal | desktop, terminal | terminal (Python) | terminal (PHP) |

<sub>From their source code and documentation in December 2026. Something wrong or out of date? Open an issue, we will
fix it.</sub>

These are good tools. To look around a world, or to select and edit chunks by hand, take MCA Selector: untoast does not
try to replace it.

[MCA Selector]: https://github.com/Querz/mcaselector
[Region Fixer]: https://github.com/Fenixin/Minecraft-Region-Fixer
[Thanos]: https://github.com/aternosorg/thanos

## Install

**In the browser:** nothing to install, open **[baguetoast.github.io/untoast](https://baguetoast.github.io/untoast/)**
and drop your world, as a folder, a `.zip` or a `.tar.gz`.

**On a computer or a server:** download the program from the
[releases](https://github.com/Baguetoast/untoast/releases). It is one file, without anything else to install. Or build
it with [Rust](https://rustup.rs):

```sh
cargo install --git https://github.com/Baguetoast/untoast untoast
```

**With Docker:**

```sh
docker run --rm -v /path/to/server:/server ghcr.io/baguetoast/untoast check /server/world
```

> [!TIP]
> **Rather play than fix worlds?** [BagueToast](https://baguetoast.com/games/minecraft) made untoast, and hosts
> Minecraft servers in France with a backup every day. The site is in French.
>
> 🇫🇷 **Envie de jouer plutôt que de réparer ?** On héberge ton serveur Minecraft en France, avec une sauvegarde chaque
> jour : [baguetoast.com](https://baguetoast.com/games/minecraft).

## Repair a world

**Stop the server first, or leave the world.** Then look, without changing anything:

```sh
untoast check world
```

If something is damaged:

```sh
untoast repair world --apply
```

Do you have an older backup? Even a very old one helps, because untoast only takes the chunks that are damaged and leaves
the rest of your world as it is today. The backup can come from before 26.1: untoast knows where things moved.

```sh
untoast repair world --backup world-from-last-month --apply
```

For each damaged chunk, untoast tries the best remedy first:

1. **The chunk itself, read more patiently.** Often everything is there and only its label is wrong: size, compression,
   position, checksum.
2. **A complete copy**, in the same file or in a backup. It takes the most recent one, and says how much older it is, or
   that it may be older.
3. **The part that can still be read.** A chunk is a stack of independent 16×16×16 sections. The sound ones stay, the
   others become air. `--no-partial` turns this off.
4. **Nothing left:** the chunk is taken out cleanly, and the game generates it again.

When untoast can read something but not make sense of it, because of a mod or a later version, it leaves it in place and
says so. It refuses a backup made from another seed: the same place there is somebody else's house. When one of the two
worlds does not tell its seed, it warns you.

Some chunks can be read although their file no longer lists them. Most were deleted on purpose, so untoast only counts
them, and keeps them where they are. `untoast repair world --resurrect --apply` brings them back.

It also puts back `level.dat` from `level.dat_old`, and player files from their `.dat_old` or from your backup.

## Make a world smaller

Players fly over thousands of chunks and never stop there. They fill your disk and your backups.

```sh
untoast slim world            # says what would go
untoast slim world --apply    # does it
```

Minecraft counts the time players spend near each chunk. untoast removes those at zero, which the game generates again if
someone comes back. It never removes:

- the chunks around the visited ones, 2 by default (`--margin`),
- the rest of a structure when part of it stays, so no village is cut in half,
- animals and monsters with a name, tamed or on a lead,
- force-loaded chunks, by you or by a mod, and the spawn,
- the areas you name: `--keep -500,-500,500,500`,
- the dimensions of mods, where nobody may ever walk but where things are stored, unless you name them with
  `--dimension`.

It also closes the holes that years of saving left in the files. The older copies that `repair` looks for are in those
holes, so repair first: `slim` leaves damaged files alone.

> [!IMPORTANT]
> Did you generate your world in advance, with Chunky for example? Nobody has visited those chunks yet, so untoast would
> remove them. Protect them with `--keep`. Do not slim a map made in an editor such as WorldPainter: the game cannot make
> it again. And after a big Minecraft update, regenerated land may not match its neighbours: a larger `--margin` moves
> that seam away from your builds.

## Safe by default

- **Nothing is written without `--apply`.** `check` never writes at all.
- **Everything can be undone.** Original files are kept in a folder next to the world. `untoast undo <that folder>` puts
  them back, and refuses if someone has played since, unless you insist.
- **Healthy chunks are copied byte for byte**, never decompressed and written again.
- **A world that is open is left alone.** untoast sees the lock of a running game and refuses to write. When it cannot
  tell, it refuses too.
- **A power cut is fine.** Each file is written next to the old one, then takes its place in one go. At no moment is a
  file missing.
- **Worlds from strangers are fine too.** Damaged or hostile data cannot make it read or write outside the world folder.
  See [SECURITY.md](SECURITY.md).

We break real worlds at random to test it: flipped bits, wiped sectors, cut files, swapped addresses, blank headers. A
second reader, written apart in Python, then checks that no healthy chunk was lost or changed, and that untoast told
about every other one. You can run [the same test](tools/torture.py) on a copy of your world. We also opened a partly
repaired chunk with a real Minecraft 26.4.1 server: the saved blocks were in place, the rest was air, and the game did
not complain.

## For hosts and panels

It is fast: a world of 512 MB and 65,536 chunks is checked in half a second on a laptop. `--json` prints a report for
your scripts, and the exit code tells the rest:

| Code | Meaning |
|---|---|
| `0` | Healthy, or everything damaged was dealt with |
| `1` | Damage remains, or files were left alone because of it |
| `2` | It could not work: wrong folder, world in use, disk error |

Give it a server folder and it takes every world inside: `world`, `world_nether` and `world_the_end` on Paper. Files keep
their owner and their mode, even when you run it as root.

The engine is a separate crate, [`untoast-core`](crates/untoast-core), without any access to the disk. The web page runs
the same one, compiled to WebAssembly.

## What it cannot do

- **Bring back what is gone.** Without an older copy or a backup, an erased chunk is lost.
- **Bedrock Edition**, which stores its worlds in another way.
- **The `.linear` region files** of some server forks.
- **Repair a world that crashes the game with healthy files**, because of a mod that left, for example.
- Keeping part of a chunk needs a world saved by Minecraft 1.9 or later.

## Contributing

Do you have a world that untoast repairs badly? That is the most useful thing you can bring:
[open an issue](https://github.com/Baguetoast/untoast/issues/new/choose). To change the code, read
[CONTRIBUTING.md](CONTRIBUTING.md).

Thanks to the [Minecraft Wiki](https://minecraft.wiki/w/Region_file_format) for its description of the file format, and
to [Thanos](https://github.com/aternosorg/thanos), whose test worlds were a great help.

MIT license. Baked in France by [BagueToast](https://baguetoast.com).

<sub>Not an official Minecraft product. Not approved by or associated with Mojang or Microsoft.</sub>
