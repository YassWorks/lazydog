# Settings

Lazy Dog needs no settings. These environment variables change how it behaves:

| Variable | Meaning |
| --- | --- |
| `LAZYDOG_WINDOW` | Size and place of Claude's window: `1200x800` or `1200x800+40+40`. |
| `LAZYDOG_PIN` | `working` (default) keeps Claude's window on top while it works, `always`, or `never`. |
| `LAZYDOG_ASK` | `off` lets Claude press Buy, Pay, Delete and the like without asking you on the window. |
| `LAZYDOG_PROFILE` | The Firefox profile to use when several are open. Otherwise Claude asks you. |
| `LAZYDOG_POINTER` | `off` hides the pointer, the frame and the badge. There is no Stop button then. Questions still show. |
| `LAZYDOG_KEEP_WINDOW` | `1` leaves Claude's window open when the server stops. |

## Where to set them

For the plugin, set them in Windows and restart Claude:

```
setx LAZYDOG_WINDOW 1200x800
```

For the program in Claude Code:

```
claude mcp add --scope user lazydog -e LAZYDOG_WINDOW=1200x800 -- "C:\path\to\lazydog.exe"
```

For the program in a client with a JSON configuration:

```json
{ "mcpServers": { "lazydog": {
  "command": "C:\\path\\to\\lazydog.exe",
  "env": { "LAZYDOG_WINDOW": "1200x800" }
} } }
```
