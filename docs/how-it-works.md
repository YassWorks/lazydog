# How it works

Lazy Dog is one program that speaks MCP over standard input and output. It uses what Windows and Firefox already offer: no extension, no debug port, no restart of Firefox, no second browser.

## Reading

- Reading goes through Windows UI Automation, which Firefox implements natively. One call returns the whole visible page with every property needed. On a page with 8,500 elements a reading takes about 90 ms.
- Firefox leaves dialogs and tooltips out of what it tells assistive software when they only turn from see-through to solid. Lazy Dog looks for those itself.
- Pictures come from the window's own surface, so they work while other windows cover it.

## Clicking and typing

- Input is window messages given straight to Firefox's window: mouse buttons, moves, keys and characters. Firefox turns them into ordinary trusted events, with pointer events and user activation. The real mouse and keyboard are not involved.
- Each message is handed over and waited for, so clicks and keys arrive in the order they were given.
- By default a UI Automation client focuses an element before it acts on it, which pulls Firefox in front of you. `IUIAutomation2::AutoSetFocus = false` turns that off.
- The click goes out once Claude's pointer has arrived. If the element moved meanwhile, the pointer follows it. If it is gone, nothing is pressed and Claude is told.
- Hover menus stay open because Claude's pointer enters the window with a button held, beside the page. Firefox then does not ask Windows whether the real mouse has left.
- Drag and drop runs in a loop that Windows starts inside Firefox. The loop learns from messages where the mouse is, so posted ones steer it.
- A text goes into a rich text or code editor without being typed, so the editor adds no indents or brackets of its own: it is dropped there, or takes the place of a single letter.

## Waiting

- Many pages show their buttons before their scripts listen to them. The first action on a new page waits until Firefox's processes come to rest, at most 1.5 seconds.
- A page that is stuck in a script of its own goes on showing the old text. Lazy Dog notices that by the processor time of the page, waits up to 4 seconds for the end, and otherwise tells Claude not to repeat what it did.

## Several agents

One Firefox has one mouse and one keyboard focus for all its windows. So agents take turns: an agent holds a lock for the length of a click, a text or a drag. Firefox is told which window is active, which changes nothing outside it.

## Windows on the screen

- A new window opens through the hidden window by which Firefox accepts links from other programs. No second Firefox process starts, so no pending update gets applied behind your back.
- The new window stays see-through until it has its size and place, so it shows up once and does not jump.
- The pointer and the frame are a see-through, click-through sheet that never takes the focus and stays directly above Firefox, so whatever covers Firefox covers it too.
