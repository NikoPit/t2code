# Controls

This reference covers the keyboard and mouse controls available in t2code. `Ctrl` means the Control key. `Cmd` means the Command key on macOS.

Dialogs and pickers handle their own controls while they are open.

## Global controls

| Key | Action |
| --- | --- |
| `q` | Quit from the threads screen. |
| `Ctrl+C` | Copy the active conversation selection. With no selection, press twice within two seconds to quit. |
| `Cmd+C`, `Cmd+Shift+C` | Copy the active conversation selection on macOS. |

The first `Ctrl+C` shows a quit warning. Input before the second press cancels the pending quit.

## Threads screen

| Key | Action |
| --- | --- |
| `Up`, `Down` | Move the selected thread. |
| `k`, `j` | Move the selected thread up or down. |
| Mouse wheel | Move the selection three rows per wheel event. |
| `Enter`, `Right`, `l` | Open the selected thread. |
| `n` | Create a new thread. |
| `m` | Open the model and reasoning effort picker for new threads. |
| `w` | Toggle worktrees when worktrees are available. |
| `a` | Show all threads in each directory, or collapse the overflow again. |
| `d` | Open the delete confirmation for the selected thread. |
| `Esc` | Dismiss visible notifications. |

### Delete confirmation

| Key | Action |
| --- | --- |
| `y` or `Y` | Delete the selected thread. |
| `Esc` | Cancel deletion. |

## Model and reasoning effort picker

Open the picker with `m` on the threads screen. In a conversation, enter `/model` and press `Enter`.

| Key | Action |
| --- | --- |
| `Up`, `Down` | Move through the current list. |
| `PageUp`, `PageDown` | Move by one page. |
| `Home`, `End` | Jump to the first or last item. |
| `j`, `k` | Move down or up when search is inactive. |
| `Ctrl+N`, `Ctrl+J` | Move down. |
| `Ctrl+P`, `Ctrl+K` | Move up. |
| `Ctrl+F`, `Ctrl+B` | Move down or up by one page. |
| Mouse wheel | Move through the list. |
| `Enter` | Select the highlighted model or reasoning effort. |
| `1`–`9` | Select the corresponding item in the current list. |
| `/` | Start searching the current list. |
| Printable keys | Add text to an active search. Pasting text also adds it to the search. |
| `Backspace` | Remove the last search character. |
| `Esc`, `Ctrl+C` | Clear an active search. With no active search, return to the previous picker stage or close the picker. |
| `Left`, `h` | Return from the reasoning effort list to the model list. |
| `r` | Retry loading models when the picker displays a load error. |

When search is active, number keys edit the search query. Selecting a model with multiple reasoning efforts opens the effort list before applying the choice.

## Conversation screen

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt, or send a follow-up while a run is active. |
| `Shift+Enter` | Insert a newline without sending. |
| `Tab` | Complete a matching slash command, or accept the highlighted command suggestion. |
| `Up`, `Down` | Scroll history by one line when the prompt is empty. Otherwise, move the prompt cursor. These keys also move through command suggestions when suggestions are visible. |
| `PageUp`, `PageDown` | Scroll conversation history by five lines. |
| `Left` | Return to the threads screen when the prompt is empty. |
| `Esc` | Clear an active text selection. Otherwise cancel an active run, dismiss notifications, or return to the threads screen. |
| `Ctrl+T` | Toggle full activity details. |
| `Ctrl+Shift+T` | Expand or collapse grouped activity entries. |
| `Ctrl+V` | Paste an image from the clipboard. On macOS, `Cmd+V` also pastes an image. |
| `Backspace` | Remove the most recent pending image when the prompt is empty. Otherwise edit the prompt. |
| `Ctrl+C`, `Cmd+C`, `Cmd+Shift+C` | Copy the selected conversation text. |

The available slash command is `/model`. Type `/mo` or another matching prefix to show suggestions, then use `Up` and `Down` to choose one and `Tab` or `Enter` to complete it.

### Prompt editing

Keys that are not application controls are passed to the prompt editor. Its editing shortcuts include:

| Key | Action |
| --- | --- |
| Printable keys | Insert text. |
| `Ctrl+M` | Insert a newline. |
| `Delete`, `Ctrl+D` | Delete the next character. |
| `Ctrl+H` | Delete the previous character. |
| `Ctrl+K`, `Ctrl+J` | Delete from the cursor to the end or beginning of the line. |
| `Ctrl+W`, `Alt+Backspace`, `Alt+H` | Delete the previous word. |
| `Alt+Delete`, `Alt+D` | Delete the next word. |
| Arrow keys | Move the cursor. |
| `Ctrl+N`, `Ctrl+P` | Move the cursor down or up. |
| `Ctrl+F`, `Ctrl+B` | Move the cursor right or left. |
| `Ctrl+A`, `Home` | Move to the beginning of the line. |
| `Ctrl+E`, `End` | Move to the end of the line. |
| `Alt+F`, `Ctrl+Right` | Move forward by one word. |
| `Alt+B`, `Ctrl+Left` | Move back by one word. |
| `Alt+<`, `Ctrl+Alt+P`, `Ctrl+Alt+Up` | Move to the beginning of the prompt. |
| `Alt+>`, `Ctrl+Alt+N`, `Ctrl+Alt+Down` | Move to the end of the prompt. |
| `Alt+]`, `Alt+N`, `Ctrl+Down` | Move forward by one paragraph. |
| `Alt+[`, `Alt+P`, `Ctrl+Up` | Move back by one paragraph. |
| `Ctrl+U` | Undo. |
| `Ctrl+R` | Redo. |
| `Ctrl+X` | Cut. |
| `Ctrl+Y` | Paste from the prompt editor clipboard. |

### Approval prompt

When a harness asks for approval, the prompt accepts these controls:

| Key | Action |
| --- | --- |
| `y` or `Y` | Allow the requested action. |
| `n` or `N` | Deny the requested action. |
| `PageUp`, `PageDown` | Scroll the approval details. |

### Mouse controls

| Mouse action | Action |
| --- | --- |
| Wheel up or down | Scroll the conversation by three lines. |
| Move over a link | Show the link destination. |
| Left-click a link | Open it with the system handler. |
| Left-click and drag in the transcript | Select conversation text. |
| Left-click a pending image preview | Remove that pending image. |

