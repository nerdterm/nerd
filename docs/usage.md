# Usage
<!-- summary: The mouse, the keys, every command, and updating in place. -->

## Mouse

| Action | Result |
|---|---|
| Right click | Menu for the pane, tab, space, sidebar row or file under the pointer |
| Click | Focus a pane, switch a tab, pick a sidebar entry, press a button |
| Drag a border | Resize panes, the sidebar, the file tree or the preview |
| Drag over text | Select and copy; double click selects a word, triple click a line |
| Ctrl+click | Open the link or file path under the pointer; a text file opens in the file block's editor, at the line of `path:line` |
| Wheel | Scroll the pane's history |

## Keys

Every key repeats a menu item or a click. nerd's key is `⌃`+`B` (Control + B, as in tmux): press it, let go, then press one of the keys below without `⌥` and without `shift`. `⌃`+`B` twice sends `⌃`+`B` to the program in the pane (the shell's back one character, vim's page up). With nerd inside tmux, tmux takes the first `⌃`+`B`: press it twice to reach nerd. With tmux inside a nerd pane, nerd takes the first: press it twice to reach tmux. The key after it is read from the key itself, not from what the layout prints on it, and its case does not matter, so it works the same on a Cyrillic layout; `⌃`+`B` is read off its key too, where the terminal sends Control with the layout's letter. While nerd waits for the second key, the top row shows `⌃+B`. **Settings… → tmux-style prefix** switches it to `⌃`+`A` or turns it off.

With a terminal that sends Option as Alt, `⌥` and the same key does the same in one press (see below). **Keys and mouse…** in the main menu lists them all.

| Key, after `⌃`+`B` or with `⌥` | Action |
|---|---|
| `⌥`+`K` | Keys and mouse: every key and click |
| `⌥`+`M` | Main menu |
| `⌥`+`/` | Search the pane and its history; again to close |
| `⌥`+`T` | Show or hide the file tree |
| `⌥`+`O` | Search panes, commands, settings, plugins, files, help and pane text in one window |
| `⌥`+`,` | Settings |
| `⌥`+`C` | New tab |
| `⌥`+`W` | Close the pane, asking first |
| `⌥`+`-` | Split the pane down |
| `⌥`+`\` | Split the pane right |
| `⌥`+`Z` | Full screen for the pane; again to leave |
| `⌥`+`S` | Collapse or expand the sidebar |
| `⌥`+`U` | Update to the installed build; panes keep running |
| `⌥`+`Q` | Detach, asking first; the server keeps running |
| `⌥`+`1`…`9` | Switch to that tab |
| an arrow after `⌃`+`B`, or `⌥`+`shift`+arrow | The next pane in that direction; from the last pane, the area beyond it: the sidebar, the file tree, or the tab bar |
| arrows, `return` | Inside the sidebar or the tab bar |
| `Esc` | Close a menu or dialog, or leave an area for the pane |

The file tree's own keys (**Tree** in **Keys and mouse…**) work after `⌃`+`B` too, while the tree has the keys.

Each space has its own file tree: whether it is open, the folder it shows and the selected file are kept per space, and come back after an Update and a restart. Opening or closing the tree in one space leaves the others as they are.

The tree and its content, the preview or an editor (see [Open in editor](#open-in-editor)), are one block, right of the panes, or left of them with `layout` in config.json (**Settings… → Layout → Order**); the tree faces the panes. **Fold file tree** in the tree's menu folds the tree to a one-column strip `›` and the content takes the block; a click on the strip or **Unfold file tree** brings it back, and each space keeps its own. In a window too narrow for both side by side, the preview goes under the tree. Folded, the block's edge facing the panes drags the preview's width (`content_width`, also **Settings… → Layout → Content width**).

A tab you did not name shows its number and what runs in its focused pane: the agent's topic from its terminal title, else the program and its git branch (`2 zsh · main`). It is cut to 20 cells, and shorter when the tabs do not all fit, then to the number alone, so a tab is not dropped for its name; the clock keeps its time. A name you give with **Rename tab…** stays as you wrote it. Routes, menus and Search name a tab by its number or your name, never by what runs in it. A space holds at most 9 tabs, as many as `⌥`+`1`…`9` reach: **New tab** and **+** are greyed then.

### Terminal presets

`⌥` and a key needs the terminal to send Option as Alt, which no macOS terminal does on every layout out of the box. `nerd --preset <terminal>`, or **Settings… → Terminal preset…**, sets it up for Ghostty, kitty, WezTerm or iTerm2, together with a 16 point margin and nerd's colours. It shows every change first and makes it only on your word; `nerd --preset <terminal> --undo` takes it back, and `nerd --preset` alone says which are applied. What each one does:

| Terminal | The preset |
|---|---|
| Ghostty | Writes `ghostty-preset.conf` and two colour files in nerd's folder: `macos-option-as-alt = left`, `window-padding-x/y = 16` with `window-padding-balance`, `theme = light:…,dark:…` with nerd's colours, and the Option keys bound to their physical keys, so they work on a non-Latin layout, where Ghostty 1.3.1 drops them otherwise. Adds `config-file = ?…` in a marked block at the end of the Ghostty config it loads last (`config.ghostty` in `~/.config/ghostty` when there is none). An include is read after the file that names it, so the preset wins over the same settings there. It replaces `nerd --install-keys`, whose line it takes out; until then the list says "old keys link" and nerd keeps that link's key file up to date |
| kitty | Writes `kitty-preset.conf` in nerd's folder: `macos_option_as_alt left`, `window_padding_width 16` and nerd's colours for the appearance at the time; adds `include …` in a marked block at the end of kitty.conf, made if missing. Restart kitty: reloading the config does not change Option |
| WezTerm | Writes `wezterm-preset.lua` in nerd's folder, a function that sets the left Option key to send Alt, a 16 pt margin and nerd's colours for the current appearance. With no WezTerm config, nerd makes `~/.wezterm.lua` that calls it. A config of yours that ends with `return config` (`config` built in it by `wezterm.config_builder()` or `{`, under any name) gets one marked line right before that return. Any other config is not edited: nerd shows the one line to add, the window copies it, and the preset reads "needs your line" until the line is there |
| iTerm2 | Adds a dynamic profile named nerd (left Option key Esc+, right Option normal, nerd's colours for light and dark) and sets iTerm2's margins, which every profile shares, to 16, keeping the values before for undo, which puts back each margin still at 16 and leaves one you changed since. It also makes nerd the default profile, and undo puts the one before back if nerd is still the default. iTerm2 takes the default profile and the margins on its next start; then new windows use nerd, and windows it restores keep their profile. Quit iTerm2 before undo to get the default profile before back: an open iTerm2 makes its first profile the default instead. When HOME is not your account's home, the margins and the default profile are left as they are |

The right Option key keeps typing the layout's symbols, such as — and €. nerd rewrites its own preset files when it starts, so a new build's keys and your `colors` reach the terminal; a theme changed later reaches it at the next start.

## Search

`⌥`+`O`, or **Search…** in the main menu, opens one window over what nerd already has. Type to filter; every word must match. The tabs narrow it: All, Panes, Commands, Settings, Plugins, Files, Help and Text.

| Result | Enter or a click |
|---|---|
| Pane | goes to the pane |
| Command | runs the menu item on the pane, tab or space it was listed for |
| Setting | Scrollbars, File preview, Wrap long lines, Play a sound, Ring the terminal bell and Restore screens after a restart flip in their row; every other setting opens Settings on that row |
| Plugin | an installed plugin turns on or off in its row; one only in the catalog opens Plugins |
| File | shows the file in the file tree |
| Help | shows the section in the window; `o` opens its page on nerdterm.dev |
| Text | searches what every pane printed, on Enter; a line opens in the pane search, on that line |

Files are read from the file tree's folder, or the space's folder when the tree is closed, from the second letter typed (the first on the Files tab); hidden files are listed only while the open tree shows them, and folders whose names start with a dot below the folder searched are not entered. Desktop, Documents, Downloads, Library, Pictures, Movies and Music in the home folder, and other disks and network folders, are never entered from outside them.

Anything that changes what a pane can reach (isolation, routes, providers) opens its own window and never changes in place.

## Open in editor

Selecting a file in the file tree only looks at it: whatever moves the selection (a key, a click on a row, the wheel, a right click, typing in the filter or a paste into it, a Search result) shows the file in nerd's preview, in the block's content part. While the block has an editor, the preview covers it; the editor keeps running behind it with your unsaved text, and is never sent the file and never started by a selection. A selection never takes the keys out of the tree and never leaves full screen. **Back to editor** in the menu of the preview over an editor, or `esc` in that preview, shows the editor again and gives it the keys. With **File preview** off in Settings, a selection shows nothing.

Editing is on purpose. `return` or a double click on a file opens it: a text file in the block's editor, which takes the keys, any other file in the preview; Markdown, JSON and CSV are text too, and a picture, an SVG, a PDF, any other file that is not text, a text file over 10 MB, a folder and every row of **changes** stay in the preview. **Open in editor** in the file's menu, or `⌥`+`E` on it, opens a text file or an SVG in the editor and a picture, a PDF or any other file in the preview. Of the block's editors with no wider access than the active tab gives new panes, the one that holds the file gets it, else the focused one, else any; with no editor in the block, nerd starts one, and when every editor there is wider, the file shows in the preview with the reason on top (below); a file that editor already shows only gets the keys, at the line of a Search contents result. **Open in new editor pane** in the file's menu, while the block has an editor, starts another one under it, and **Split right** or **Split down** on an editor in the block does the same for the file that editor shows; nothing in the block ever splits into a shell. A file with unsaved changes in an editor of the block has `✎` after its name in the tree; the mark goes once you save the file or close it in the editor, and a file you only opened or looked at has none.

Ctrl+click on a file's path in a pane, such as `src/main.rs:12` in an agent's or a compiler's output, opens it the same way when it is a text file: in the active space's block editor, at that line (`path:line:column` goes to the line), and the block opens if it was closed. A relative path is taken from the folder of the pane you clicked in. When the block's editor cannot take it (below), the file shows in the preview with the reason on top, at the line `path:line` names: a file under the tree's folder is also selected in the tree; one outside it leaves the tree as it was and takes the keys into the preview, its menu offers what acts on that file (**Open in editor** greyed while the editor cannot take it), and the preview shows the tree's selection again once you move it, go back to the rows with `tab` or choose **Back to editor**. A picture, an SVG, a PDF, a folder, any other file that is not text, a text file over 10 MB, a path that does not exist and a link open as before, in the app macOS names for them.

When an agent changes a file that is open in an editor of the block, a notice says so, such as `main.rs was changed by Claude Code; nvim may still show the old text until you reload it with :e`. nerd sends the editor nothing and types nothing into it; reloading is yours. Claude Code is recognised by its hook: the end of its Edit, Write or MultiEdit call names the file. For every other agent nerd looks once a second at when each file open in the block's editors last changed: a newer time while an agent in that space is working gives the notice a look later, naming that agent, such as `main.rs changed on disk while Codex was working; nvim may still show the old text until you reload it with :e`. nerd cannot tell who changed the file, so any change on disk while such an agent works is put down to it, even one made by a `git checkout` in a shell pane, a formatter or another editor. A change gives no notice when a key, a paste or a click of yours reached that editor since the look before, or in the half second before it (nerd takes it for your own save), or when Claude Code's hook named that file in the last 5 seconds (the change is Claude Code's). A file changed by Claude Code through a shell command, or by an agent that is not working at that moment, gives no notice.

By default a text file is edited in nerd's own editor, in the preview's place (**nerd** in Settings → Files → Editor, `editor` empty in config.json). Choosing nvim or vim there (`"nvim"`, `"vim"`, `"vi"`, or with arguments, such as `"nvim -u NONE"`) starts that editor in the block instead, as the rest of this section describes; any other word keeps nerd's own editor and says so once, such as `the editor hx is not supported; using nerd's editor`. Your login shell starts it, so it finds what your profile puts on `PATH` (with a shell other than zsh, bash, sh, ksh, dash and fish, `/bin/sh` starts it, without your profile). An editor in the block starts with the isolation the active tab gives new panes, else the space's. Quitting the editor closes it. An editor that closes with an error within about 2 seconds says so in a notice, such as `the editor nvim did not start (exit 127)`: the editor is not on your `PATH`, or refused its arguments. The block's editors are not in the sidebar, in Search or in `nerd agents`, and no message reaches them.

nerd never types into the editor. It starts the editor with a command that connects it to nerd's editor socket as it starts (`NERD_ESOCK` names the socket in every pane), and sends each later file as a request on that connection: the editor opens it in the window that shows it, else in its current window, in its list of buffers, whatever `wildignore` says and leaving its argument list as it was, at the line of a Search contents result, in normal or insert mode, keeping your unsaved text in the file you left. nerd takes the connection only from the editor itself (for nvim, also from the server it starts right below itself), never from a program the editor runs, such as a `:terminal` or `:!command`. After each file it opens, and about once a second while it holds files nerd sent it, nerd asks the editor which of those files have unsaved changes, for `✎`. nerd reads back only whether a file opened and, for that question, one yes or no for each file it named; any other answer is passed over. A file another vim has open, or one a crashed editor left a swap file for, opens read-only with the notice `opened read-only: it has a swap file (another vim, or one that crashed)`.

While the block's editor cannot take files, a text file you open shows in the preview instead, read-only, under a line that says why and what to do, every time:

- `Editing is off: nerd's editor socket path is 110 bytes, macOS allows 103. Use a shorter NERD_STATE_DIR, then restart nerd.`
- `Editing is off: nerd could not create its editor socket (…). Restart nerd; the log has details.`
- `Editing is off: the connection to nvim ended. Close this editor and open the file again.`
- `Editing here is off: this editor has wider access than this tab. Use Open in new editor pane.`, when the editor started under wider isolation than the active tab now gives new panes (it reaches files or the network the tab's would not).
- `Open in editor: not in a tab set to another account`, when the active tab's panes run as another account.
- `nvim did not connect to nerd: close this editor and open the file again.`, about 2 seconds after it started; a file you chose before then waits for it, and opens if it connects later.

No editor starts on its own then; **Open in new editor pane** still starts one.

- Only nvim, vim and vi. A vim built without channels (`+channel` in `vim --version`) does not connect.
- An `editor` setting that runs nvim or vim through a wrapper script that does not `exec` it does not connect.
- While the editor is busy (`:!command` running), the file opens once it is free; a request it has not answered within 2 seconds is given up, and the next file goes. A file you open never waits behind the question about unsaved changes. Once that question goes unanswered for 2 seconds, nerd asks it no more until the editor answers again, so `✎` does not change while the editor is busy.
- `✎` is only as fresh as the editor's last answer, about a second old; once the connection to an editor ends, its files keep the marks it last gave. Of the files nerd sent an editor, 256 at most are asked about: the one it sent last, then the others in order of their paths.
- A file you close inside the editor is still watched for agents' changes and still gives the notice, until that editor quits.
- Not in a tab set to another account: a notice says so and nothing starts.
- In a This folder only tab the editor cannot save outside the folder.
- An Update keeps the block's editors with their unsaved text; after a restart they do not come back.

## Review changes

**Review changes…** in the menu of a pane that runs an agent shows what the agent changed in its git repository: every changed file, committed or not, and new files. **since main** (the button names the default branch, so `since master` where that is it) compares with where the branch left the default branch (`origin/HEAD`, else `main`, else `master`); **uncommitted** with the last commit.

The files are listed under their folders, each folder with its lines added and removed; a click on a folder folds it. Drag the line between the list and the diff to widen either. The keys move in the list as in a tree (Up and Down, Right unfolds a folder or opens the file's diff, Left folds it or goes up to it); Tab goes between the list and the diff.

Click a line of the diff, or press Enter on it, to comment on it. **[s] send** sends every comment to the agent as one message from you, each with its file, line and the line quoted:

```
Review of your changes, 1 comment:

src/app.rs:42
> let total = items.len() + 1;
off by one: the header is not an item
```

Only a named pane receives messages: name it with **Rename pane…** first. Before sending, nerd reads the commented files again, so each comment carries its line as it is now; one whose line is gone says so. A comment belongs to the diff it was made on and shows at the top of the other one. A review over 20 KiB is refused, because the agent would see only its start.

## Commands

| Command | What it does |
|---|---|
| `nerd` | Reopen the server a session on this Mac attached to last. When another session shows it, nerd asks first: **take it over**, **new server** or **cancel**. With no such server, or from inside a pane, it starts a new one |
| `nerd --new` | Make a new server, with its own desktop, in the current folder. Also **New server…** in **Servers…**, which moves the session to it. A new server in which nothing was done (one pane, no split, no tab or space added, nothing named, no isolation, no agent) is not kept when its session leaves, unless a program still runs in its pane: a prompt helper the shell keeps running (gitstatusd, direnv) counts as one |
| `nerd --resume [NAME]` | Return to a server by name or number; by default the one a session on this Mac attached to last. Also **open** in **Servers…** |
| `nerd --rename N [NAME]` | Name a server, or clear its name. Also **Rename this server…**, and **rename…** in **Servers…** |
| `nerd --remove NAME` | Remove a stopped server: its layout, pane text, messages, routes, logs and saved agent session ids. config.json, plugins and the agents' own sessions stay. A running server, the legacy one and the server a pane belongs to are refused, and so is the command from inside a pane. Also **remove…** in **Servers…** |
| `nerd --remove --stopped` | List every stopped server, ask `y` or `n`, then remove each the same way. Also **Remove all stopped…** in **Servers…** |
| `nerd --list` | Servers, stopped, running or in a session, with their names, when a session last attached, sandbox and spaces; then any `nerd --daemon` no listed server leads to, as a stray. Also **Servers…** |
| `nerd --stop [NAME]` | Stop a server, or all of them. Also **Stop this server…**, and **stop…** in **Servers…**, for a stray too |
| `nerd --update [NAME]` | Switch running servers to the installed build; panes keep running, and each window reopens itself on the new build (one opened with a build older than **Servers…** keeps its build until it is opened again). Also **Update…**, and **update…** in **Servers…** |
| `nerd --check-update` | Ask GitHub for the newest release and show its changelog; from a terminal outside nerd's panes, install it after you answer `y`. Also **Check for a new release…** |
| `nerd --disconnect [NAME]` | End every connection to a server, or to all; programs keep running. Also **Disconnect everyone…** |
| `nerd --remote M [NAME]` | Open a server on machine `M` from `remotes` in config.json, over ssh. Also **Servers…**: open the machine's section, then **open** on a server |
| `nerd --daemon` | Start a server with no window; nerd does this itself when a window needs one |
| `nerd --install-hook` | Install the hook into every supported agent found; the first time for an agent, and whenever its resume line changed, it shows which and asks first. Also **Settings… → Agent hooks** |
| `nerd --uninstall-hook` | Take the hook out of every agent |
| `nerd --install` | Start nerd at login |
| `nerd --uninstall` | Stop starting nerd at login, and undo every terminal preset |
| `nerd --preset [TERMINAL] [--undo]` | Option as Alt, a margin and nerd's colours in `ghostty`, `kitty`, `wezterm` or `iterm2`, after showing every change; `--undo` takes it back; alone, which are applied. Also **Settings… → Terminal preset…**. It replaces `--install-keys` and `--uninstall-keys` |
| `nerd --plugin-add URL[@TAG]` | Install a plugin from a public GitHub repository or a local git repository, after showing what it can do; a commit id works in place of the tag, `--yes` answers the question in advance, and `--plugin-add --lock FILE` installs what a lock names. Also **Plugins…** |
| `nerd --plugin-update [NAME]` | Install a plugin's newer release, asking again when it can do more |
| `nerd --plugin-remove NAME` | Remove a plugin, asking about its data; `--data` also deletes it, `--keep-data` keeps it |
| `nerd --plugin-off NAME`, `--plugin-on NAME` | Turn a plugin off or on |
| `nerd --plugin-catalog` | Fetch the plugin catalog; a release it revokes is turned off |
| `nerd --plugin-check DIR [--catalog] [--json]`, `--plugin-trial DIR` | For plugin authors: what a plugin can do and any problem (`--catalog` adds what the catalog asks for, `--json` prints it as one object); one run in its sandbox with no network |
| `nerd --sandbox-selftest` | Test the server's sandbox profile on this Mac |
| `nerd --config` | Print the path of the configuration file |
| `nerd --export-logs [HOURS]` | Save the logs of the last hours (24) to a file for a bug report; nothing is sent. Also **Export logs…** |
| `nerd --version` | The version, commit and build date. Also **About nerd…** |
| `nerd --help` | All commands |

`nerd send`, `nerd agents`, `nerd inbox` and `nerd wait` are for programs in panes: see [Messages](messages-between-agents.md).

## Updating

**Check for a new release…** in the main menu asks GitHub for the newest release of nerd and shows it with its changelog: **install** downloads it, checks that nerd's release key signed its checksum and that the archive matches, and puts it in `~/.local/bin`, as install.sh does (a release without a signature is not offered); **skip this release** keeps the daily check quiet about it; **later** leaves it. A nerd installed from nerdterm's Homebrew tap shows **upgrade with Homebrew** instead: nerd checks the archive as above and has Homebrew install it, and until the next `brew update`, `brew info` shows the older version and `brew reinstall nerd` would reinstall it. A nerd installed with Homebrew from any other tap is told to run `brew update && brew upgrade nerd`; a release already installed where the server was started from (after `brew upgrade nerd`, say) is neither marked nor offered, and the window says **Update…** switches to it. One running from anywhere else names its path and installs nothing. Install works only from nerd's own window on the Mac the server runs on, not from a window opened inside a pane or from another Mac (though a program running as you could ask for the install itself: it would get only the newest release, checked against nerd's release key: nothing it could not already do as you). The first window on a Mac asks once whether nerd may check by itself once a day; **Settings… → Check for new releases** changes the answer, which is kept per Mac in `update-check` next to config.json. A daily check only shows a card, and marks **Check for a new release…** in the menu until you install or skip that release. Every check writes a line to the log, and what it sends is in [What leaves nerd](privacy-and-security.md#what-leaves-nerd).

After you install a new build, a card says **Update available**, and the **≡** menu button and **Update…** in the menu are marked. **… more** on the card, or **Update…**, opens a window with the running build, the new one and what changed between them: **update now** hands the running server's panes to the new build, and their programs keep running; **skip this build** says nothing more about that build; **later** leaves it for now.
