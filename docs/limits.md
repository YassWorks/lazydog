# Limits

- Windows 10 and 11 only.
- Tested with Firefox 162 on one screen, at 100 % and 150 % scaling. Browsers built on it (Zen, LibreWolf, Waterfox, Floorp, Mullvad Browser) are recognised but have not been tested.
- Firefox started as administrator refuses input from a program that is not.

## While you use the same Firefox

- Claude waits for a pause of half a second in your typing before it types or clicks. A letter that you press in the very moment of a click can still get lost.
- Claude's window can come to the front for a fraction of a second when it opens a window or a tab, goes to an address, picks from a drop-down list or answers a question of Firefox.
- Firefox opens no panel for a download then, so Claude is told only that a link may have been one.

## On the screen

- A custom upload button opens Windows' file dialog, and a colour field its colour dialog. They are made see-through and answered in about half a second, and the window you were in gets the front back.
- A page that Claude puts into full screen covers your screen. Claude is told so, with how to end it, and leaves full screen when it is done.
- A page in a window that is fully covered stops animating, as in any background tab. Claude's window is kept on top while it works for that reason, except over full screen games, films and presentations. The windows of other agents may cover it: Firefox goes on painting what lies under them.

## On pages

- A file dropped where the page takes none makes Firefox open that file. Claude then goes back to the page, which loads anew.
- Some code editors do not tell all they hold. Claude is told to look at a picture then.

## Over a long time

Firefox keeps a little memory for every window it opened and closed. After several hundred in one run it can crash, so agents should keep their window for the whole task.
