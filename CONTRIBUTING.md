# Contributing

Bug reports, broken worlds and pull requests are welcome.

## A world that untoast repairs badly

Open an issue with what `untoast check <world> --verbose` prints. If you can share it, add the damaged `.mca` file, before
any repair. It holds only the blocks and animals of 512×512 blocks, not your players.

## The code

```text
crates/untoast-core   the engine: reads bytes, gives bytes, never touches the disk
crates/untoast-cli    the command line: files, undo, what is printed
crates/untoast-wasm   the engine for the browser
web                   the page, plain HTML, CSS and JavaScript
tools/torture.py      damages copies of a real world, repairs them, checks the result
```

You need [Rust](https://rustup.rs). Then:

```sh
cargo test
cargo fmt --all
cargo clippy --workspace --all-targets
```

`untoast-core` has a `testkit` module that builds worlds and breaks them. A fix comes with a test that fails without it.
After a change to `repair`, also run the torture test on a healthy world of yours. It only damages copies:

```sh
cargo build --release
python3 tools/torture.py path/to/world --runs 200
```

For the page, you also need Node, `zip` and [wasm-bindgen](https://github.com/wasm-bindgen/wasm-bindgen) in the version that
`Cargo.lock` names:

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version 0.2.130 --locked
web/build.sh
npm test --prefix web
python3 -m http.server -d web
```

## The rules of the house

- A healthy chunk is never rewritten.
- A chunk whose bytes can be read is never removed by a repair, nor a file that we do not understand.
- When untoast is not sure, it leaves things as they are and says so.
- Everything that `--apply` does, `undo` can take back.
