<p align="center">
  <img src="assets/banner.svg" width="100%" alt="Lazy Dog. The quick brown fox does the work.">
</p>

Lazy Dog is an MCP server that lets Claude work in your own Firefox on Windows, signed in as you are. You keep your mouse, your keyboard and the window you are working in.

<p align="center">
  <img src="assets/demo.webp" width="100%" alt="Claude books a trip in Firefox and asks before it pays. Then six agents work at the same time.">
</p>

## What it can do

- Read, click, type, fill in forms, drag, upload files and take pictures, in the browser you are already signed in to.
- Work behind your windows, with a pointer of its own that you can watch.
- Run several agents at once, each with its own window and colour.
- Ask you before it clicks Pay, Buy, Delete and the like.
- Stop at one click.

It is one program of 1.8 MB. No browser extension, no debug port, no second browser.

## Install

You need Windows 10 or 11 and Firefox, open. Pick one way.

As a Claude plugin, in Claude Code:

```
/plugin marketplace add YassWorks/lazydog
/plugin install lazydog@yassworks
/reload-plugins
```

In the Claude desktop app, open Plugins, choose Add marketplace and enter `YassWorks/lazydog`.

New versions come by themselves once you turn on auto-update: run `/plugin`, open Marketplaces and choose `yassworks`.

As a program, for any MCP client: download `lazydog.exe` from the [latest release](https://github.com/YassWorks/lazydog/releases/latest) and add it to your client. In Claude Code:

```
claude mcp add --scope user lazydog -- "C:\path\to\lazydog.exe"
```

The program is not signed yet, so Windows may warn you the first time. Each release carries a [proof](docs/developing.md#releasing) that GitHub built it from this source.

Then ask Claude: "Open my GitHub notifications in Firefox and tell me what needs an answer."

## Safety

Claude can do in your browser what you can do there. So a card asks you before Claude clicks a button named Pay, Delete or the like, it does not fill in password fields, and Stop ends the work. This catches mistakes. It is no wall against a page that fools Claude, so give it tasks you would watch. [What it holds and what it does not](docs/safety.md).

Found a bug? Open an [issue](https://github.com/YassWorks/lazydog/issues). For a security problem, see [SECURITY.md](SECURITY.md).

## Learn more

- [Steps](docs/steps.md): everything Claude can do, and how several agents work together
- [Settings](docs/settings.md)
- [How it works](docs/how-it-works.md)
- [Limits](docs/limits.md)
- [Developing](docs/developing.md)

## License

[MIT](LICENSE). Works with Firefox. Not made by, affiliated with or endorsed by Mozilla or Anthropic.
