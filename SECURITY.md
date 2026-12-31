# Security

## What untoast protects against

A host may run untoast, sometimes as root, on a world that a stranger sent. So untoast treats a world as untrusted:

- It opens the world folder once and looks up every path from there. No link can lead out of it, even one put in place
  while it works. Links inside a world are listed, never followed.
- It only writes files that Minecraft itself could have written: region files, `.mcc` files, `level.dat`, player and
  other data files.
- An undo folder is checked as strictly as a world: its journal cannot name a file outside the world next to it.
- Sizes, depths and lengths are bounded, so a crafted file cannot exhaust the memory or the stack.
- The code is Rust without any `unsafe` of its own. `untoast-core` never touches the disk.

The web page does everything in your browser. Its content security policy only lets it talk to its own files.

If you can, still run it as the user that owns the files rather than as root.

## Report a problem

Please do not open a public issue. Use
[a private report](https://github.com/Baguetoast/untoast/security/advisories/new). We answer within a week.
