0.4.2 lets AI agents use trees when you allow it, lets you move the panels around, and fixes undo and sharing. It's still a test build for Windows. If you have 0.4.0 or later, trees offers the update itself; otherwise install `trees-0.4.2-windows-x64-setup.exe`.

## New

- **Agent access.** You can let Claude Code and other agents use trees on this computer: look around, search, copy, move and rename. It's off until you turn it on, and you choose what each agent may do. Deleting, opening files and changing anything in system folders asks you first. See [docs/agents.md](https://github.com/Gabriel-is/trees/blob/v0.4.2/docs/agents.md).
- **Movable panels.** Drag a side panel by its top edge to the other side of the window, or move the toolbar and status bar to the top or bottom. "Put everything back" restores the usual layout.

## Undo

- Undoing a big copy or move no longer freezes the window.
- **Undo** on a message now undoes the change that message is about, even if you've changed other files since. If the same files were changed again, trees asks you to undo that first.
- When a simple undo fails, for example because the file is in use, you can press **Try again**.
- If moving files to the Recycle Bin stops partway, you can undo the part that worked.
- Undoing a rename that only changed capital letters works.

## Fixed

- Copies keep Windows' "this came from the internet" mark, so you still get the warning before running a downloaded program.
- If a network drive drops out during a copy, trees reports the file as failed instead of keeping a short copy.
- A copy or move that crashes no longer looks like it's still running until you restart.
- Search suggestions open above the search box when the toolbar is at the bottom.

## Sharing

- Cancelling a pairing also closes the question on the other computer. Both computers need this version for that.
- trees tells you when a pairing would replace one you already have.
- Pair and Accept wait a moment before they can be clicked, so a stray click can't press them. Esc says no.
- Opening trees' address without a key no longer counts as a wrong key.
- One device can use fewer of the connections, so others still get through.
- Files with very long names full of emoji can be received.
- Receiving works when Windows can't tell how much space is free in Downloads.

Files still cross your network unencrypted, so only share on networks you trust.
