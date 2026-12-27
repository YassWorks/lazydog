# Developing

You need Windows, Firefox and a [Rust toolchain](https://rustup.rs) with the MSVC build tools.

```
git clone https://github.com/YassWorks/lazydog
cd lazydog
cargo build --release
```

The program is `target\release\lazydog.exe`.

## Tests

```
cargo test                                          # unit tests
cargo clippy --all-targets
cargo test --release --test browser                 # tests in a real Firefox, about 5 minutes
cargo test --release --test browser -- links stop   # only some groups of them
cargo test --release --test browser -- beside:links # a group while the user is in the same Firefox
cargo test --release --test browser -- play         # takes steps by hand
cargo run -- run "[\"go\",\"https://example.com\"]" see
```

- GitHub runs clippy, the unit tests and the build for every pull request. The tests in a real Firefox need a desktop, so run them on your PC before you open one.
- They copy your installed Firefox into `target` and run it with a profile of its own, so yours is not touched. Up to three groups run at the same time, each with a copy of about 430 MB. They remove what the copies leave in the registry when they end.
- Do not use the computer or build meanwhile: some groups bring windows to the front, and the group `away` opens a desktop of Windows for some seconds and goes back.
- `LAB_FIREFOX` names the folder of another browser to copy.
- `LAB_PREFS` adds settings of `about:config` as JSON: `{"layout.css.devPixelsPerPx":"1.5"}` runs the tests on pages scaled to 150 %.
- `LAZYDOG_EXE` narrows the program to a Firefox whose path contains a text. Use it to work against a second copy of Firefox with its own profile.

## Where things are

| File | What it holds |
| --- | --- |
| `src/main.rs` | MCP, the tool text, one thread for each agent |
| `src/browser.rs` | The steps |
| `src/page.rs` | Reads and renders pages |
| `src/date.rs` | Dates and times for date fields |
| `src/win.rs` | Windows, mouse, keyboard, turns, dialogs of Windows, pictures |
| `src/drag.rs` | Drag and drop |
| `src/risk.rs` | Which buttons spend money or delete something |
| `src/overlay.rs` | The pointer, the frame, the badge and the card on the screen |
| `src/paint.rs` | Draws them |
| `tests/browser/` | The tests in a real Firefox, and their pages |
| `plugin/` | The Claude plugin, without the program |
| `.claude-plugin/marketplace.json` | Tells Claude where the plugin is |
| `assets/` | The logo in all its forms |

## Releasing

Raise `version` in `Cargo.toml` and push it to `main`. GitHub then does the rest:

- It tests and builds the program.
- It puts the program and `plugin/` together into the branch `plugin`, from which Claude installs. That branch always holds one commit.
- It publishes `lazydog.exe` as a release, with a proof that GitHub built it from this source. `gh attestation verify lazydog.exe --repo YassWorks/lazydog` checks it.

A push that leaves the version as it is releases nothing.

## The icon in the program

`assets/lazydog.res` is made from `assets/icon.ico`. After a change of the icon, make it again with the resource compiler of the Windows SDK:

```
cd assets
rc /fo lazydog.res lazydog.rc
```
