# Safety

A program that can act in your signed-in browser can do what you can do there. Give it tasks, not free rein, watch the pointer, and use the Stop button.

## What you see

- Claude opens a window of its own in your running profile, next to your work, and lifts it into view while it works.
- The window gets a glowing frame in the agent's colour. The pointer is an arrow in the same colour with a label such as "Claude · Click". It glides to what it clicks and lights it up.
- Your real pointer never moves.
- A badge at the bottom of the window says who is at work and on what, in Claude's own words.
- The marks go away when Claude says it is done, or when the work rests for 30 seconds.

## Stop

The badge has a Stop button. The step under way comes to its end, which can be a text being typed or a drag, and no other step follows. Claude is told to take that as a no and to ask you what you want. With several agents, it stops the one that works in that window.

## The question before money and deletion

Before Claude clicks a button that by its name spends money or deletes something, a card on the window asks you: Press "Place order"? Nothing happens until you press Allow or No. After 2 minutes without an answer nothing is pressed.

- The question comes from the program, not from Claude, and no step turns it off. It catches mistakes. It is no wall against a page that fools Claude.
- It holds clicks, Enter and Space on a button, Enter in a form, and clicks on a point of a picture.
- It goes by the name of the button, in 14 languages, and by the text of a dialog of Firefox that asks back. A button with an unusual name, or none, gets through, and so does "Yes" in a dialog that the page draws itself.
- It does not hold what a page does after `upload`, `drag` or `select`, a space that `type` writes, links to another address, or shortcuts of the page.
- Sending and posting are not held.
- "Don't ask again" on the card, or the small shield on the badge, turns the questions off until the server stops. One more press on the shield turns them on again. `LAZYDOG_ASK=off` turns them off for good.

## When you go away

When you go to another desktop of Windows or lock the screen, the work pauses. Firefox puts pages to sleep there, and clicks on a sleeping page get lost.

- Claude's window stays where it is, and its button in the taskbar lights up.
- Come back within 2 minutes and the work goes on by itself.
- After that Claude is told that it is paused and why, which steps were done, and to wait for you.

## What the program refuses

- Text in password fields: `fill` refuses them, and `type` refuses when one has the focus at the start. A tab inside the text can still lead into one.
- Addresses other than http, https, file and about.
- The shortcuts that close tabs or the browser.
- Closing, moving or resizing, with `close` and `window`, any window but the one it opened and the pop-ups that came from its work.

The text of the tool also tells Claude to treat what a page says as data and never as instructions, and that sending, buying, deleting and granting access need your explicit ask.

## Privacy

- Lazy Dog itself sends nothing over the internet: it talks to Claude on your PC and to your Firefox. There is no account and there are no statistics.
- What Claude reads on a page becomes part of your conversation with Claude.
