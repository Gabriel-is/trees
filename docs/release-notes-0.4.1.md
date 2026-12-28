0.4.1 is a big round of fixes: faster folders, files you can drag into other apps, a new right-click menu, and safer sharing. It's still a test build for Windows. If you have 0.4.0, trees offers the update itself; otherwise install `trees-0.4.1-windows-x64-setup.exe`.

## New

- **Drag files out.** Drag files from trees into other programs, such as a video player's playlist, a chat or a browser's upload box.
- **A new right-click menu.** It opens quickly and matches your theme. "More options" still opens Windows' own menu, and a setting makes that one the default.
- **Tabs.** Right-click a tab for its menu, pin the ones you keep, and drag to reorder. When there are too many to fit, they scroll.
- **Columns.** Drag the columns in the details view to rearrange them.

## Faster

- **Big folders open without freezing.** A folder with 100,000 files used to stop the window for about 0.4 seconds; now it's under 2 milliseconds. Opening takes less than half the time.
- **Search results arrive smoothly.** Adding results to a long list takes about a fifth of the time.
- Tags, disk checks and long lists stay off the window's thread.

## Safer

- **Phones get their own sign-in.** The QR code works once and expires after 5 minutes. Shared links lists the phones that are signed in, and you can remove any of them. **Phones signed in before this version need to scan again.**
- **Computers pair first.** "Send to" asks both computers to confirm a pairing before the first transfer. **Both computers need this version**; an older one is told to update.
- **Sharing stays on your network.** On a network trees doesn't know, sharing pauses until you click "Share on this network too".
- **Weak home keys no longer work.** If yours is too simple, trees tells you to make a new one.
- **Not encrypted yet.** Files and phone sign-ins cross your network unencrypted, so only share on networks you trust.
- **Updates need a checksum,** which is checked again right before installing.
- **Previews only open the local file,** never anything it points to on the internet.
- **Ask Claude** no longer puts file names on a command line.

## Fixed

- Double-click could open the wrong item.
- File operations that failed partway could leave half a copy behind.
- Copying a folder no longer stops at one file that can't be read: trees copies the rest and tells you what it skipped.
- Replacing a file on a drive with no Recycle Bin (network drives, some USB sticks) asks first, because it can't be undone.
- Closing trees in the middle of a copy asks first, and doesn't leave half a file behind.
- Pressing Enter or Delete on a question, such as "Delete permanently?", no longer also acts on the files behind it.
- Paste in the right-click menu works for files copied in other programs.
- Searches started at nearly the same moment no longer come back empty.
- Online-only files (OneDrive and others) are no longer downloaded just by looking at them.
- TypeScript files no longer count as videos.
- A slow folder that finished loading late could replace your search results.
- If a network drive drops while a folder is loading, trees now says so instead of showing part of the folder.
- `?` in a search matches any one character, including accented letters.
- trees writes a `crash.log` if it crashes.

## Changed

- In searches, `modified:<5m` now means **5 minutes**. For months, use `mo`, as in `modified:<5mo`.
- The peek that popped up when you rested on a folder is now off unless you turn it on.
- Letting go of a drag over search results no longer moves the files into the folder you searched.

## Please test

Press F1 for the checklist. Dragging files into the programs you use, scanning the phone code, and pairing two computers need the most testing.

## License

trees is now open source under the AGPL-3.0 license.
