# Security

## What untoast protects against

A host may run untoast, sometimes as root, on a world that a stranger sent. So untoast treats a world as untrusted:

- It opens the world folder once and looks up every path from there. No link can lead out of it, even one put in place
  while it works. Links inside a world are listed, never followed.
- It only writes files that Minecraft itself could have written: region files, `.mcc` files, `level.dat`, player and
  other data files.
- An undo folder is checked as strictly as a world: its journal cannot name a file outside the world next to it.
- Sizes, depths, lengths and counts are bounded. Opened, a chunk takes 64 MB of memory at most, and a damaged one about
  twice that while untoast sorts out what can be saved. A region file is read whole, one per processor core, and refused
  above 2 GB: on a small shared machine, give untoast a memory limit, as you would for any program that opens files from
  strangers.
- What a world says of itself (its name, its folders) cannot send codes to your terminal, nor slip a command into the
  lines that untoast suggests.
- The code is Rust without any `unsafe` of its own. `untoast-core` never touches the disk.

The web page does everything in your browser. Its content security policy only lets it talk to its own files.

If you can, still run it as the user that owns the files rather than as root.

## Report a problem

Please do not open a public issue. Use
[a private report](https://github.com/Baguetoast/untoast/security/advisories/new). We answer within a week.
