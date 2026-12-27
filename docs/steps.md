# Steps

Lazy Dog gives Claude one tool, `firefox`. It takes a list of steps and runs them in order:

```json
{ "steps": [
  ["go", "https://github.com/notifications"],
  ["click", "link:Pull requests"],
  ["fill", "input:Search", "is:open review-requested:@me", { "enter": true }]
] }
```

- Elements are found by role and name, as assistive software finds them, not by pixel.
- A step waits for the page that the one before it led to.
- The list stops at the first step that fails. `{"maybe":true}` on a step lets the rest go on.
- After steps that act, the reply says what changed on the page: `~` changed, `+` new, `-` gone. No second call is needed to look.
- The reply also names new windows, downloads and questions of Firefox, such as a page that asks for your location.

```
clicked checkbox "Accept terms"
changed on the page:
~ [5] checkbox "Accept terms" (on)
+ [12] button "Continue"
```

## Targets

A target says which element a step is about:

- a number from `see`: `7`
- a role and a name: `button:Save`
- a name: `Save`
- a role: `slider`
- the id that the page gave the element: `#save`

`{"near":"text"}` picks the match in the same row, card or section as that text.

## Read

| Step | What it does |
| --- | --- |
| `see`, `["see","regex"]` | The visible page as text, controls numbered. `{"all":true}` adds what is scrolled out of view, `{"browser":true}` reads Firefox's own toolbars and prompts. |
| `["read"]`, `["read","regex"]` | The plain text of the whole page. |
| `["links","regex"]` | Links with their addresses. |
| `["wait","regex",seconds]`, `["gone","regex",seconds]` | Until a text is, or is no longer, on the page. |
| `url`, `tabs`, `windows`, `profiles` | Where Claude is, and what is open. |
| `shot` | A picture of the page or of one element. `{"marks":true}` writes the numbers of the controls on it, `{"file":"C:/x.jpg"}` saves it. |

## Act

| Step | What it does |
| --- | --- |
| `["click",target]` | Options: `button`, `count`, `near`, `invoke`. |
| `["fill",target,value]` | Any field: text, rich text and code editors, checkbox, switch, date, slider, colour, list. `{"enter":true}` submits. Refuses password fields. |
| `["form",{"Email":"a@b.c","Country":"Japan"}]` | Several fields in one step. |
| `["select",target,"choice"]` | Picks from a drop-down list. `["a","b"]` picks several in a list that takes them. |
| `["type","text"]`, `["key","Ctrl+A"]` | Keys for whatever has the focus. `type` refuses when that is a password field. |
| `["hover",target]` | Opens a hover menu and keeps it open. |
| `["scroll",5]`, `["scroll",target]` | Scrolls the page or an element. |
| `["drag",from,to]` | Sliders, sortable lists, boxes that take a drop. |
| `["upload",target,"C:/file"]` | Onto a file field, a drop zone, or a button that asks for a file. |
| `["mouse",x,y]`, `["mouse",x,y,x2,y2]` | Clicks a point of the last picture, or drags between two, for a canvas or a map. |

## Get around

| Step | What it does |
| --- | --- |
| `["go",url]`, `["open",url]` | Opens an address, or opens it in a new tab. |
| `["tab",n]`, `back`, `forward`, `reload`, `close` | Tabs and history. |
| `["use","title"]`, `["use","new"]`, `["use","own"]` | Works in a window you have open, in a pop-up that a step opened, or in Claude's own again. |
| `["profile","name"]` | Chooses the profile when several are open. |
| `["window",{"width":1200}]` | Moves Claude's window or keeps it on top. |

## Talk to you

| Step | What it does |
| --- | --- |
| `["say","text"]` | Tells you on the window what Claude is doing. |
| `["show",target,"text"]` | Points something out on the page. |
| `done`, `["done","close"]` | Takes the marks away, or closes the window too. |

## Several agents

Each agent passes its own short name with every call:

```json
{ "agent": "prices", "steps": [["go", "https://example.com/shop"]] }
```

- Every name gets its own window, pointer, colour and corner of the screen. There are ten colours.
- Calls under different names run at the same time. Calls under one name run one after the other.
- It works the same for several Claude sessions, each with a server of its own.
- No agent can take over a window that another one works in.
