# Contributing

Thanks for helping Lazy Dog.

## Where to start

- Found a bug? Open an [issue](https://github.com/YassWorks/lazydog/issues/new/choose) and fill in the template.
- Found a security problem? Report it in private, as [SECURITY.md](SECURITY.md) says.
- Have a small fix? Open a pull request.
- Want a new step, a new dependency or another behavior? Open an issue first, so we agree on it before you build it.

## Pull requests

- [docs/developing.md](docs/developing.md) says how to build and test, and where things are in the code.
- Keep one change per pull request.
- Run the browser tests for the part you changed, on your own PC. GitHub cannot run them.
- For a bug, add a test that fails without your fix.
- When a step changes, change the tool text in `src/main.rs` and [docs/steps.md](docs/steps.md) too.
- Name commits and pull requests like `fix: stop waiting when Firefox asks something`.
- Leave the version in `Cargo.toml` as it is. Raising it publishes a release.

## What must stay true

- Lazy Dog never takes the user's mouse, keyboard or focus.
- It needs no browser extension, no debug port and no second browser.
- It asks before it spends money or deletes something, and Stop ends the work.
- It sends nothing over the internet itself.
