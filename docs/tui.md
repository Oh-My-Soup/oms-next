# Terminal UI

Run `oms-next` or `oms-next tui`. Startup options are listed in the [command line reference](cli.md#agent).

## Slash commands

Type `/` to open the command list.

| Command | Action |
| --- | --- |
| `/model [target]` | Show the active model, or switch. The target is a model ID, `provider/model[:effort]`, or an effort level |
| `/provider [name]` | List providers, or switch to one with its default model |
| `/mode [name]` | Show or set the mode: `normal`, `plan` or `explore`. Plan and explore restrict the agent to read-only access |
| `/plan` | Switch between plan and normal mode |
| `/goal [text]` | Show or set the session goal. `/goal clear` removes it |
| `/btw <question>` | Ask a side question without adding it to the session |
| `/compact` | Shorten the context sent to the model |
| `/tools` | List active and available tools |
| `/memory [query]` | Show memory status, or search memory |
| `/beads` | Show a task summary and the next ready tasks. Requires the `board` module |
| `/board` | Show the status of the shared board. Requires the `board` module |
| `/doctor` | Show modules, provider, tools and session details |
| `/status`, `/session` | Show the session, model, mode, memory, observer and goal |
| `/theme [name]` | Change the theme |
| `/shape [name]` | Change the composer shape |
| `/expand` | Show or hide full tool output and reasoning |
| `/clear` | Clear the screen. The saved session is not changed |
| `/help` | List commands |
| `/quit`, `/exit` | Exit |

`/beads` and `/board` only show information. Use [`oms-next beads`](cli.md#tasks) to change tasks.

Effort levels are `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`.

## Keyboard shortcuts

| Key | Action |
| --- | --- |
| `Enter`, `Ctrl+M` | Send |
| `Ctrl+J`, `Alt+Enter`, `Shift+Enter` | Insert a new line |
| `Shift+Tab` | Next effort level |
| `Ctrl+O` | Show or hide full tool output and reasoning |
| `Page Up`, `Page Down` | Scroll the transcript |
| `Esc` | Cancel the active turn, when the draft is empty |
| `Ctrl+C`, `Ctrl+Q` | Cancel the active turn and exit |

While `Esc` can cancel the turn, the progress row shows `esc to cancel`. The session stays open and keeps what the turn has recorded. Queued prompts still run.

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

Pasting text with several lines inserts it without sending. The Windows console reports pasted text as key presses, so there OMS takes keys that arrive much faster than anybody types as a paste.

### Command list

| Key | Action |
| --- | --- |
| `Up`, `Down` | Move the selection |
| `Tab` | Complete the selected command |
| `Enter` | Run the selected command |
| `Esc` | Close the list |

### Approval prompts

| Key | Action |
| --- | --- |
| `Y` | Approve once |
| `S` | Approve once (session approval is not remembered yet) |
| `N`, `Esc` | Deny |
| `Up`, `K` and `Down`, `J` | Move the selection |
| `Page Up`, `Page Down` | Scroll the request text when it does not fit |
| `Enter` | Confirm the selection |

Pasted text never answers a prompt. Neither does a key that arrives within half a second after the prompt appeared or after another key, so you cannot approve a request by typing on.

The prompt shows the tool name, permissions and arguments, with known secrets redacted. Long arguments are cut to 4 KiB in total, with a note after each cut one. At most 64 arguments are shown. A request that is not answered within five minutes is denied.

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

Using `/theme` or `/shape` saves the current theme and shape to the active config file. The `--theme` and `--shape` options alone do not change it.
