# Agents in trees

An AI agent, or a script, can use trees the way you do: look around, search, sort files, move panels. You watch it happen in the window.

It's off until you turn it on: **Tools → Agent access**.

## Let one in

1. Turn on **Let agents use trees**.
2. Type a name and pick what it may do: look, also change, or also ask to delete.
3. Press **Copy setup command** and paste it in a terminal. That adds trees to Claude Code.

For another MCP client, run `trees.exe --agent <name>`. From a script:

```text
trees.exe --do <name> list-commands
trees.exe --do <name> go_to "folder=D:\Videos"
trees.exe --do <name> recycle "paths=D:\Videos\old.mp4" --dry-run
trees.exe --do <name> events
```

trees has to be running. In a plain terminal, add `| more` to see the output.

## What asks you first

- Deleting anything. (There is no command to empty the Recycle Bin.)
- Opening a file, since that can run a program.
- Changing files in folders that Windows or your programs use, such as `AppData`, or moving or copying a folder that has them in it, such as your whole user folder.
- Combining a folder with one of the same name.
- Changing what kind of file something is, such as `.txt` to `.exe`.
- Anything on another computer (`\\server\...`).
- Undoing the last file change, since it may be yours.

The question shows every file it's about (for undo, what is undone). While it's up, and until an agent's last copy, move or delete has ended, agents can't change any other files. If the files change anyway before you answer, you're asked again; trees can't check that on another computer, or past the first 5,000 items. Each trees window keeps to this on its own, so use one window with agents for now. No answer in 5 minutes means no. After a no, that agent can't ask for anything else for half a minute.

Other copies and moves run without asking. So do changes to a picture you have open, drawing on it or putting another picture on it, and saving it as a copy; an agent can't save over the picture itself. If a file's name is taken, trees asks you, as always, and says an agent started it.

## What agents never get

Sharing, pairing, updates and the Agent access window. They're listed, so an agent knows not to try, and always refused. Sharing keys are never in what an agent can read.

An agent sees file names, sizes and dates, not what's in the files.

## Who did what

**Agent access** lists the latest changes. The whole log is `agent/changes.jsonl` in the trees config folder.

## Panels

Drag the top edge of a side panel to the other side of the window, or use **View → Panels**. An agent can do the same with the `layout_` commands.

It's all in `layout.toml` in the config folder. It's there once you've moved something. Edit it while trees runs, and trees follows when you're back in its window. If there's a mistake in the file, trees says so, keeps the layout it had, and leaves your file alone.

## In your own app

This is the [agent-surface](https://github.com/Gabriel-is/agent-surface) library.
