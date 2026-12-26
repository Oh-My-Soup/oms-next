# Terminal UI

Run `oms-next` or `oms-next tui`. Startup options are listed in the [command line reference](cli.md#agent).

```bash
oms-next         # start a new session
oms-next -c      # go on with the last one
oms-next -r      # choose one from a list
oms-next -r 12   # go on with session 12
```

## Slash commands

Type `/` to open the command list. `/help` shows all commands in groups.

### Sessions

Every session is saved while you work. Its number is what `-r`, `/resume` and `oms-next session list` use.

| Command | Action |
| --- | --- |
| `/resume` | Choose a saved session from a list |
| `/resume <number>`, `/resume last` | Go on with this session, or with the last one besides the open one |
| `/new`, `/fresh` | Start a new session |
| `/rename <title>` | Name the session |
| `/branch` | List the branches of the session |
| `/branch new` | Copy the conversation into a new branch, and go on there |
| `/branch <number>` | Go on with another branch |
| `/fork [title]` | Copy the conversation into a new session, and go on there |
| `/tree` | Show what the session was forked from, its forks and its branches |
| `/rewind` | Put the text of an earlier prompt back into the composer |
| `/session` | Show the number, title, branch and age of the session |
| `/export [path]` | Write the session into a new file of the workspace |

An opened session shows its stored messages, up to the last 1000 of them or 2 MiB of text. The model still gets all of them. If the session was last used in another workspace, a warning says so. It belongs to the current workspace from then on. If a session or branch does not open, the prompts and commands that you have already sent for it are not run, and a notice shows them.

`/export` writes `oms-session-<number>.md` unless you give a path. A name that ends with `.jsonl` gives the whole session in the format of [`session export-v4`](cli.md#sessions). If other agents have written to this one, that waits until the program has ended, because the file would have the code in it that marks their messages. The other format leaves the code out. An export never replaces a file, and refuses a path outside of the workspace or through a symlink.

### Model and agent

| Command | Action |
| --- | --- |
| `/model [target]` | Show the active model, or switch. The target is a model ID, `provider/model[:effort]`, or an effort level |
| `/provider [name]` | List providers, or switch to one, with its model in the config or else its default one |
| `/effort [level]`, `/think [level]` | Show or set the reasoning effort. `/effort <level> save` also writes it into the config |
| `/modelpreset [name]`, `/preset [name]` | List the [model presets](cli.md#model-presets), or use one. `/modelpreset set <name> <provider/model[:effort]>` saves one and `/modelpreset rm <name>` removes it |
| `/mode [name]` | Show or set the mode: `normal`, `plan` or `explore`. Plan and explore restrict the agent to read-only access |
| `/plan` | Switch between plan and normal mode |
| `/goal [text]` | Show or set the session goal. `/goal clear` removes it |
| `/retry` | Run the last turn again. If a tool may have changed something, its prompt runs as a new turn |
| `/btw <question>` | Ask a side question without adding it to the session |

Effort levels are `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`.

### Context and workspace

| Command | Action |
| --- | --- |
| `/context` | Show how full the context window is, and what is in it |
| `/compact` | Shorten the context sent to the model |
| `/shake` | Shorten the context, with old tool output first. It changes nothing below 80% of the context window. Requires the `middleware` module |
| `/notes` | List the notes of the session. `/notes add <text>`, `/notes rm <id>` and `/notes clear` change them. The model gets them with every request, also after the context was shortened |
| `/usage`, `/stats` | Show turns, tool calls, tokens and speed |
| `/memory [query]` | Show memory status, or search memory |
| `/tools` | List active and available tools |
| `/beads` | Show a task summary and the next ready tasks. Requires the `board` module |
| `/board` | Show the status of the shared board. Requires the `board` module |
| `/worktree`, `/wt` | List the [worktrees](cli.md#git). Requires the `worktree` module |
| `/ttsr` | List the loaded TTSR rules. Requires the `middleware` module |

`/beads` and `/board` only show information. Use [`oms-next beads`](cli.md#tasks) to change tasks.

### Other agents

These commands also work while the agent works. `/swarm` and `/irc` require the `mesh` module, and `/forum` the `board` module.

| Command | Action |
| --- | --- |
| `/swarm` | Show all members of the [swarm](cli.md#subagents) and its channels. `/mesh` is the same command, also with everything below |
| `/swarm add <name> <task>` | Start a subagent. In front of the task you can give a `--model`, a `--role` and a `--channel` |
| `/swarm steer <name> <text>` | Interrupt a subagent with an instruction |
| `/swarm kill <name>` | End a subagent |
| `/swarm wait [name]` | Say so when the next message to you arrives |
| `/swarm peers`, `/swarm policy`, `/swarm token` | Show the [other machines](cli.md#other-machines), what they may do, and the credential of this one |
| `/swarm help` | Show all commands, also those for channels, rules, invitations and services |
| `/irc` | Show the channels, and the latest messages in `#main` |
| `/irc #channel <text>`, `/irc @name <text>` | Write to a channel, or to one member. `@main` is the agent that you talk to |
| `/irc read [#channel]` | Read a channel |
| `/irc who` | Show who is there, and what they do |
| `/irc join`, `part`, `create` | Show the messages of a channel here, hide them, or open a new channel |
| `/forum [order] [sub-board]` | List what agents have written to the shared board: `hot` (default), `best`, `top`, `new`, `controversial` or `pitfalls` |
| `/forum subboards` | List the sub-boards |
| `/forum thread <number>` | Show a thread with its replies |
| `/forum recall <words>` | Search for what has worked and for mistakes to avoid |
| `/forum upvote <post>`, `/forum downvote <post>` | Vote on a post |
| `/forum karma [name]` | Show how others have voted on what an agent wrote, or who has the most karma |

The transcript shows in short lines who starts and ends, their results, and what they write. After 60 such lines in a minute it only counts them. What your own subagents on this machine answer to you or your agent is always shown. Messages to you have a limit of their own, 20 in a minute, and `/swarm read` shows the latest ones. Every line of such a message begins with `│`. A subagent with the name `you` is shown as `` agent `you` ``.

A command that needs another machine does not keep you waiting. Its answer appears when it arrives. At most 8 such commands can wait, and they end when the runtime ends, for example when you change the model.

When a subagent is done while the agent has nothing to do, the agent goes on by itself with the result. After `Esc`, and after ten such turns in a row, it waits for your next prompt.

`Esc` does not stop subagents. They end with `/swarm kill` or with the session, and also when you change the model, the mode or a setting that the agent depends on.

### Program

| Command | Action |
| --- | --- |
| `/settings` | Open the [settings](#settings) |
| `/setup` | Choose provider, model, modules, tools and looks step by step. It only adds modules. The provider and model hold for new sessions, and the rest at once |
| `/security`, `/permissions` | Show when you are asked, the [tool rules](cli.md#tool-rules), how far the [swarm](cli.md#subagents) reaches, and the sandbox of the system |
| `/forget-approvals` | Ask again for what you have allowed for the session |
| `/status` | Show the model, mode, memory, observer, approvals and session |
| `/doctor` | Show modules, provider, tools and session details |
| `/reload` | Read the config file again. The session, its goal, the options of the command line, the mode from `/mode`, and the provider, model and server in use stay. To use another provider or endpoint from the config, choose it with `/provider <name>`. The effort comes from the config again, unless the model was chosen with one. Changes from `/settings` that could not be saved stay too. The answer names the model, effort and mode in use |
| `/restart` | Start the runtime of the session again |
| `/theme [name]` | Change the theme |
| `/shape [name]` | Change the composer shape |
| `/copy` | Copy the last answer. With `code`, `cmd` or `link` behind it, choose a code block, a command or a link to copy |
| `/open` | Choose a link of the transcript, and show its whole address |
| `/expand` | Show or hide full tool output and reasoning |
| `/clear` | Clear the screen. The saved session is not changed |
| `/hotkeys` | List keyboard shortcuts |
| `/help` | List commands |
| `/quit`, `/exit` | Exit |

`/copy` uses `wl-copy`, `xclip` or `xsel` on Linux, `pbcopy` on macOS and `clip.exe` on Windows. Without one of them, or over SSH, it asks your terminal to copy (OSC 52), which not every terminal allows.

## Settings

`/settings` opens a list. A change takes effect at once, or when the active turn ends, and is saved in the active config file. The session stays open.

| Name | Values |
| --- | --- |
| `approval` | [`default`, `prompt-all` or `yolo`](cli.md#tool-rules) |
| `sandbox` | `workspace` or `off`, for shell commands |
| `browser-subresources` | `true` or `false`, see [browser origins](cli.md#ssh-hosts-and-browser-origins) |
| `effort` | An effort level |
| `mode` | `normal`, `plan` or `explore` |
| `tools` | `standard`, `safe`, `full` or `none`. By name also a list, such as `files,board` |
| `memory` | `mnemopi`, `local` or `off` |
| `observer` | `observational` or `off` |
| `theme`, `shape` | See [below](#themes) |
| `symbols` | `unicode`, `nerd` or `ascii` |
| `status-preset` | `default`, `compact`, `detailed` or `minimal` |
| `viewport` | `fullscreen` or `inline`, which keeps the history of the terminal |
| `vim` | `on` or `off`, for editing the draft with the keys of Vim |
| `collapse-reads` | `on` or `off`, to show reads in a row as one line |
| `expanded` | `on` or `off`. Not saved |

The list also shows the default provider and model, the path of the config file, the denied tools and restricted paths, and the addresses for [other machines](cli.md#other-machines). Change those in the file, then run `/reload`.

`/settings <name> <value>` changes a setting without the list, `/settings <name>` explains it, and `/settings list` prints all of them.

A value from the command line, for example from `--yolo`, holds only for one run. The settings then say what the config has. `--auto-approve` cannot be saved.

The status bar shows `ASK-ALL`, `YOLO` or `AUTO-APPROVE` while you are asked more or less often than by default.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Enter`, `Ctrl+M` | Send |
| `Ctrl+J`, `Alt+Enter`, `Shift+Enter` | Insert a new line |
| `Shift+Tab` | Next effort level |
| `Ctrl+O` | Show or hide full tool output and reasoning |
| `Page Up`, `Page Down` | Scroll the transcript |
| `Ctrl+Home`, `Ctrl+End` | Go to the start or the end of the transcript, when the draft is empty |
| `Alt+/` | Search in the transcript |
| `Ctrl+R` | Search in earlier prompts |
| `Alt+M`, `Alt+P` | Choose a model, and save it as the default or not |
| `Alt+O` | Choose a link, as with `/open` |
| `F5`, `Alt+R` | Run the last turn again, as with `/retry` |
| `Esc` | Cancel the active turn, when the draft is empty |
| `Ctrl+C` | Clear the draft. Without one, cancel the active turn, or exit when none runs |
| `Ctrl+Q` | Exit. While a turn runs, a draft is queued instead |
| `Ctrl+Enter` | Queue the draft |
| `Alt+Up`, `Shift+Up` | Take the newest queued message that still waits back into the composer |

While `Esc` can cancel the turn, the progress row shows `esc to cancel`. The session stays open and keeps what the turn has recorded. Queued prompts still run, in their order, when the active turn has ended.

`Shift+Enter` only works in terminals that report it separately from `Enter`. Terminal on macOS does not, and `Alt+Enter` (`Option+Enter`) works there only with "Use Option as Meta key" in its settings. `Ctrl+J` works everywhere.

### Editing

| Key | Action |
| --- | --- |
| `Up`, `Down` | Previous or next prompt in history |
| `Left`, `Right` | Move the cursor |
| `Home`, `Ctrl+A` | Start of line |
| `End`, `Ctrl+E` | End of line |
| `Backspace`, `Ctrl+H` | Delete the previous character |
| `Delete`, `Ctrl+D` | Delete the next character |
| `Ctrl+W`, `Ctrl+Backspace`, `Alt+Backspace` | Delete the previous word |
| `Ctrl+K` | Delete to the end of the line |
| `Ctrl+U` | Clear the draft |
| `Ctrl+G` | Edit the draft in the program from `$VISUAL` or `$EDITOR` |
| `Alt+V` | Turn the keys of Vim on or off |

Pasting text with several lines inserts it without sending. The Windows console reports pasted text as key presses, so there OMS takes keys that arrive much faster than anybody types as a paste.

### Command list

| Key | Action |
| --- | --- |
| `Up`, `Down` | Move the selection |
| `Tab` | Complete the selected command |
| `Enter` | Run the selected command |
| `Esc` | Close the list |

### Session list and settings

| Key | Action |
| --- | --- |
| `Up`, `Down`, `Ctrl+P`, `Ctrl+N` | Move the selection |
| `Page Up`, `Page Down`, `Home`, `End` | Move further |
| Any text | Filter the list |
| `Backspace`, `Ctrl+W`, `Ctrl+U` | Delete a character, a word or the whole filter |
| `Enter` | Resume the session, or go to the next value |
| `Left`, `Right` | Previous or next value |
| `Space` | Next value, when the filter is empty |
| `Esc` | Close the list. At the start this begins a new session |

An approval prompt hides an open list until you have answered it.

### Approval prompts

| Key | Action |
| --- | --- |
| `Y` | Approve once |
| `S` | Approve, and do not ask again for the same call in this session. Calls that change something or start a program are asked again each time |
| `N`, `Esc` | Deny |
| `Up`, `K` and `Down`, `J` | Move the selection |
| `Page Up`, `Page Down` | Scroll the request text when it does not fit |
| `Enter` | Confirm the selection |

Pasted text and held keys never answer a prompt. Neither does a key that arrives within 0.7 seconds after the prompt appeared, or after a paste or a key that the prompt does not use. While there is text in the input, `Y`, `S`, `J` and `K` do nothing. So you cannot approve a request by typing on.

The prompt shows the tool name, permissions and arguments, with known secrets redacted. If a subagent asks, its name stands in front. Long arguments are cut to 4 KiB in total, with a note after each cut one. At most 64 arguments are shown. A request that is not answered within five minutes is denied.

## Themes

`dark` (default), `light`, `alabaster` and `amethyst`. Terminal on macOS shows them in 256 colors unless it sets `COLORTERM=truecolor`.

## Composer shapes

| Shape | Description |
| --- | --- |
| `band` (default) | Status band above the prompt, no frame |
| `box` | Status line in the top border |
| `claude` | Full-width rules above and below, status line at the bottom |
| `pi` | Framed rules, status line at the bottom |
| `borderless` | No borders, status line at the bottom |
| `rule` | One rule above, with the status on it and below |
| `field` | Filled field with accent end caps |
| `rail` | Filled field with one accent rail |

Using `/theme`, `/shape` or the settings saves the new theme or shape to the active config file. The `--theme` and `--shape` options alone do not change it.
