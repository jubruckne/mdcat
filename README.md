# mdcat

Fancy `cat` for Markdown (that is, [CommonMark][]):

```
$ mdcat sample.md
```

On a terminal, `mdcat sample.md` opens the built-in Ratatui/Crossterm viewer; `mdcat` alone opens the current directory. Piped input can also be browsed, for example `cat sample.md | mdcat`. Use `--no-browse` to render directly to the terminal. Redirected output is rendered directly, and `--paginate`, `--no-pager`, and `--watch` select their respective output modes. `--browse` (also available as `--analyzer`) explicitly requests the viewer.
Inside a Git repository, `mdcat --browse 191f7f1` opens a commit's message and diff;
short and full commit hashes work. Existing file and directory paths take precedence.
Scroll with the arrow keys or j/k, use Page Up/Down and Home/End to navigate,
and press q to close the current document. Mouse-wheel scrolling and terminal resizing are supported.
Click the up and down arrows beside the Git change count or press Option+Up and Option+Down
(Alt+Up and Alt+Down) to jump to the previous or next change. Navigation stops at the first and last changes.
Hover over a numeric column header in a Markdown table or an aligned, rule-bordered text table to compare its rows in a bar chart aligned with the table. Visible row headers match their bars' colors. Text tables need to preserve their spacing, for example in a fenced code block. The first number in each cell is charted, including its sign; the full cell text is shown alongside the bar when space permits.
Hover over a row's first cell to chart its numeric values by column; the column headers match the colors of their bars. Hover over the table's top-left header cell to see a small chart for each numeric column, with a separate scale per chart; visible row headers match the colors of their bars. With colors disabled, matching identifiers appear next to headers and chart values. A row or column needs at least two numeric values to be charted; nonnumeric cells are shown as missing (∅), rather than zero.
Click a table column header to sort its rows; click it again to reverse the order. Columns containing only numbers (optionally followed by units) sort numerically; other columns sort alphabetically. Sorting affects the current view, not the file.
When a table scrolls past its headings, the headings stay visible at the top of the document. Hovering a wrapped Markdown table row highlights all of its visible lines.
In browse mode, a Markdown table whose last two headers are `Before` and `After` gains a `(diff)` column when a row links to two existing local files. Open a `(diff)` link to compare the files in a nested window; press `q` to return. Press `v` in a file-pair diff to switch between changed sections and the full files. Rows without a valid pair have an empty `(diff)` cell. The Markdown file is not changed.
Press Ctrl+D to open the directory from which mdcat was launched in all-files mode,
even when it has Git changes; q returns to the previous document.
Drag with the left mouse button to select text; hold Ctrl when starting the drag
to select a rectangular region. Releasing the button copies the selection to the
clipboard (macOS uses the system clipboard; other platforms use terminal OSC 52 support).
Escape clears the selection. Links and foldable rows activate on a click, without dragging.
Hold the pointer beyond the top or bottom edge while selecting to keep scrolling.
Each 30 ms step scrolls 1 line for up to 99 selected rows, 2 lines for 100–512
selected rows, and 4 lines for more than 512 selected rows.
Images appear as text fallbacks in this mode.

Use `mdcat model.ttt` or `mdcat model.gguf` to open the tensor explorer. Expand
the metadata above the table to see the file header. Select a
tensor to browse values and hover over headers for statistics. Use `[` and `]`
to change slices, `n` to normalize values, and `q` to go back. Where supported,
`g` toggles the stored quantization codes.

The m4 reader supports all 45 datatypes in `m4tensor` version 3, including QX2
and QX3. The header includes axis names, offsets, byte counts and hashes.
The reader checks the header ID and byte ranges without scanning payloads
or verifying individual entry hashes. Select an embedded file to view its text
or JSON. Binary entries and entries over 32 MiB open in the hex viewer.

Files containing binary control bytes or invalid UTF-8 open in a read-only hex viewer
when no specialized reader can display them. The filename extension does not determine
whether a file is binary. Redirected output produces a hex dump with printable ASCII.

The default `x` mode shows hex and ASCII. Press `u` for unsigned integers, `i` for signed
integers, or `f` for floating point to see each group's value alongside ASCII.
Click a value to select its first byte, or use the arrow keys to move byte by byte.
A dash marks an incomplete group at the end of the file.
Use `1`, `2`, `4`, or `8` to set both the numeric width and the bytes per hex column
(floats support 2, 4, or 8). Click or drag the scrollbar to move through the file.
Press `e` to switch between little-endian and big-endian.
Press `g`, type a hexadecimal offset and press Enter to jump. Home and End go to
the first and last byte.

Open a Parquet file with `mdcat data.parquet` to see its schema and numbered records.
Scroll continuously with the mouse wheel, arrow keys or Page Up and Page Down.
A background reader keeps 15 screenfuls buffered. A `+` after the line count means
more text is available. End and Ctrl+F scan the remaining records. Decoded text
over 8 MiB spills to a temporary file. Redirecting output or using `--no-browse` streams
one JSON object per row.

Green marks in the margin and scrollbar show working-tree changes. Existing changes
start bright. As soon as mdcat detects another edit in that file, the original
changes dim. Edits mdcat observes within five minutes of the latest edit stay
bright. Restarting mdcat resets these ages.

A background thread checks text files opened during the session, even while
the terminal is unfocused. Every second it checks the visible file and up
to two other files. One background slot cycles through all visited files.
The second favors files modified in the last five minutes and otherwise
continues the same rotation. In directory view only the two background
slots are used. Directory previews alone do not add files to the
rotation. Multiple edits between checks are observed together. Outside a Git
repository, files still reload on changes but have no Git markers.

Press Ctrl+B on a tracked text file to switch the current window to Git blame. Each source
line shows its commit hash, author, date, and line number; uncommitted lines are
marked as working-tree changes. Author, date, and line number colors fade from
warm tones for recent changes through green and blue to muted tones for old changes;
working-tree changes use pink. Click a commit hash to open its diff, or use Tab
to choose a commit from the link picker. Age color bands use <1, <2, <3, <4, <7,
<10, <14, <30 days, then older changes. Hover over a hash to highlight the visible
source lines attributed to that commit. Ctrl+B, q, or Escape returns to the file.
Blame uses the original source, including local edits, even when viewing formatted
code or rendered Markdown. Narrow windows hide author/date columns to leave room
for source text. Search and mouse selection work in the blame view.

Ctrl+T opens the matching C/C++ source or header in the same directory.

Ctrl+H switches the current window to file history, following renames. The commit
list appears on the left, with the existing side-by-side diff preview on the right.
Up/Down or a click selects a commit; a working-tree entry includes local changes.
The list shows commit messages only. Space in the list or a right-click pins a
commit as the left-side reference, highlighted in the diff's before color;
the selected commit uses the after color. Selecting another commit compares it
against the reference. Pin the same
entry again to restore comparisons against each commit's parent (HEAD for local changes).
Tab or Left/Right changes focus; arrows and the mouse wheel scroll the focused pane,
and Page Up/Down scroll the preview. Ctrl+F filters commits by hash, author, or subject.
Enter opens the current comparison at full width in a nested diff window; q returns.
On narrow terminals the list fills the window, with Enter opening the diff.
Ctrl+H, q, or Escape returns to the original file view and scroll position.
Ctrl+B and Ctrl+H can switch directly between blame and history in the same window.

`mdcat --browse` (equivalent to `mdcat --browse .`) shows a directory list on the left
and a preview on the right. Text previews show up to 768 KiB. In Git repositories,
changed files also have side-by-side diffs. Select with Up/Down or a click; Enter opens
the selected file or directory normally. `f` cycles all files, changed files, and grep results (after a search);
the changed view retains the directory structure and includes deleted files.
Ctrl+G prompts for a ripgrep regular expression within the current directory and updates
results as you type. Escape restores the previous view. Matching files and their parent
directories appear on the left; all results appear on the right until a file or directory
is selected. Press `a` or click the selected row again to show all results. Click a file heading or line number to open the file or jump to that line. Enter opens the selected file or directory. `r` reruns the search.
When opened directly, directories with changes start in changed-paths mode and clean
directories show all files. Opening a subdirectory keeps the current `f` mode and
scopes any active grep search to that subdirectory. Background polling refreshes every two seconds; `r` refreshes
immediately. Refreshing preserves your current filter, selected file, and preview
scroll position when the selected file remains available.
Directory polling and redraws pause while the terminal reports the tab as unfocused,
and resume immediately on focus. Unchanged polls do not redraw the view.
Files that newly appear or change during polling get a yellow dot for one minute
after the marker is first drawn.
Raster images and SVGs fit the preview pane. Enter opens the image viewer, and
`d` opens the Git diff for a changed image.
The diff preview compares HEAD → working tree, showing staged and unstaged
changes together. Untracked files preview as additions;
clean files preview their contents. Enter on a deleted file opens its diff.
The diff's filename, comparison label, and change summary stay pinned while scrolling.
Tab or Left/Right changes focus; arrows select files or scroll the focused preview.
The mouse wheel scrolls the pane under the pointer without changing file selection.
Page Up/Down scroll the preview. Each pane has a scrollbar that supports
clicking and dragging when it overflows. `d` opens the current diff at full width;
`r` refreshes status. Returning from a file also refreshes the directory view.
Narrow windows show the file list alone; Enter opens files and `d` opens diffs.
Outside Git repositories, `f` cycles between all files and grep results after a search.

Open a local MP4 with `mdcat clip.mp4` or press Enter on its silent directory
preview to play it with sound. Space pauses, resumes, or replays at the end.
Left/Right seek five seconds, `m` toggles mute, `r` restarts, and `q` closes.
Playback pauses while the terminal reports loss of focus. Install `ffmpeg` and
`ffprobe` on PATH. Audio uses FFmpeg’s AudioToolbox output on macOS and PulseAudio
elsewhere. If audio is unavailable the video plays silently.

Open a web page with `mdcat https://news.ycombinator.com/news`, or paste an HTTP(S) URL
into the viewer. Click a link, or press Tab, type part of its text or URL, and press Enter.
Press `q` to return to the previous page. Use `--no-browse` for direct output.
The static reader requests mobile content, follows redirects and evaluates screen
width rules at 390 CSS pixels. It selects responsive images from `picture` and
`srcset`. It loads up to six same-origin stylesheets and previews up to 16
same-origin figures as you scroll. Click a figure to zoom or pan. Images from
other origins use their alt text. The reader does not run JavaScript.

When a headline and substantial paragraphs identify an article, mdcat focuses on
the story and omits navigation, share controls and related links. Press `v` to
switch between article and full page, or start with `mdcat --full-page URL`.
Listing pages normally keep their navigation.
Web pages cannot open local files. Use `--local` to disable web browsing.

Click a local file link to open it in a fixed window above the current document.
Internal section links jump within the current document.
Press Tab to open a popup listing file and web destinations in the document.
The popup uses at most 60% of the screen width and height.
Select with arrow keys, j/k, or Tab/Shift+Tab, then press Enter; clicking an entry also
opens it. Directory prefixes shared by at least three links appear once as bold
tree headers; only file rows are selectable. Page Up/Down, Home/End, and the mouse
wheel navigate longer lists; a scrollbar appears only when the list overflows.
An empty list shows a compact notice that waits 250 ms and fades out over 500 ms; Escape/q
dismisses it immediately.
Keyboard selection scrolls the document to the link;
repeated links use neighboring entries to choose the occurrence. The selected link
is underlined in the document. Heading fragments are hidden in displayed Markdown
paths while remaining part of the destination.
Escape or q dismisses the picker without closing the document. Each nested window leaves
its parent's title bar visible, with inactive borders and captions dimmed. Duplicate
filenames include enough directory context to distinguish the open documents.
Git commit hashes (7 or more hex characters) become clickable when they resolve
unambiguously to a commit in the document's repository. Clicking one opens
a side-by-side diff in a nested window. Its title shows the short commit hash,
author name, and local date/time, including the year only when it differs from the current year.
A blank line precedes the commit message. Both panes show line numbers and use
the selected syntax theme for recognized files. Red and green backgrounds mark
removed and added lines. Click a file header
to expand or collapse it; files start collapsed, with dividers between sections.
Each file header shows its change count and a green/red additions/deletions bar.
`n`/`p` selects files, Enter/Space toggles the selected file, and
`c`/`e` collapses/expands all files. Git `.diff` and `.patch` files use this view too.
Long lines wrap within each pane; very narrow terminals use a stacked diff. Commit links
also appear in the Tab picker; Escape/q returns to the document.
Hover over a local file link to underline it and show its full path relative to the
working directory in the footer. Escape or q closes only the deepest document window;
at the original document, it exits the viewer. Backspace or Left also returns to the
parent document and its previous scroll position. Relative paths resolve against the current
document; heading fragments and table-of-contents links are supported. Press Ctrl+F to search
the rendered document and highlight matches as you type. Double-click a word in the
document to open Find with that word and highlight its matches. Press Enter to finish, Left/Right or
`n`/`N` to move between matches, and Escape to clear the search. Existing file paths written as inline
code are navigable too, resolving first against
the document directory and then the nearest Git repository root. Existing path
arguments in command examples (including fenced code blocks) are clickable and
appear in the link picker too. Opening one displays the file in a nested viewer.
Press Ctrl+N to open the current file in nano; shell aliases are honored, and the viewer reloads
the file when nano exits.
Press Ctrl+O in a C/C++, GLSL, HLSL, or Metal file to toggle a formatted view:
four-space indentation, expanded statements, and same-line opening braces.
Formatting uses `clang-format` and leaves the file on disk unchanged. Press Ctrl+O
again to restore the original view; the viewer keeps approximately the same position. If clang-format is outside your PATH, set
`clang_format = "/path/to/clang-format"` at the top level of mdcat's config file.
In C/C++ source and headers, pause the mouse over an identifier to show symbol information
from `clangd`. Tooltips show formatted C++ declarations: variables and constants, multiline function
signatures, public class/struct/union members, and enum values. Aliases are followed
through related types in the same header when available. Escape dismisses the popup; use the mouse wheel over it to scroll longer
answers. Click the underlined identifier to jump to its implementation when clangd can locate it,
falling back to its declaration.
Hover also works in the Ctrl+O formatted view. `clangd` must be on PATH; it uses
the project's compile commands and `.clangd` configuration to resolve includes and types.
Without suitable compiler flags, some symbols may be unavailable. One clangd process
starts when a C/C++ file is first displayed. It prewarms parsing and tooltip support
in the background, including a hidden hover request. Cached project indexing may
overlap at background priority, using four indexing workers; foreground concurrency
is also limited to four. Hover and implementation requests share the connection
with independent reply handling. Indexing progress appears in the bottom border.
The process stops when mdcat exits. The project’s `compile_commands.json` supplies
the files and flags for cross-file implementation discovery; navigation updates
automatically as indexing completes.
Directory links open a nested listing with links to subdirectories and files. Use Up/Down to
select an entry and Enter to open it. In a Git repository, changed and untracked entries are
shown in yellow; directories are yellow when they contain changes.
Raster image files can be opened directly or from links: browse mode initially fits them within
the window's inner width and height (excluding the border and margins), scaling up or down
while preserving aspect ratio.
Click the image to expand it to the full inner width; click again to return to the fitted size.
Tall expanded images scroll vertically. Browse mode uses terminal graphics when available and
colored character cells as a fallback. In normal mode,
image files use the terminal's configured image protocol and fit within half of its width and height.

Open an SVG with `mdcat sun.svg`. Click to switch between fitting the window and fitting the
width. Use `+` and `-` to zoom and Left/Right to pan. Direct output prints the SVG source
when terminal graphics are unavailable.

Open `.html` and `.htm` files with `mdcat index.html` to read static text, follow links,
and browse headings, lists, and tables. The reader includes accessible labels for buttons
and canvases. It reads inline styles, `<style>` blocks and linked `.css` files in the HTML
file’s directory or subdirectories. It supports text and background colors, bold, italic,
underline, strikethrough, uppercase and lowercase, simple CSS variables and hidden content.
Browser layout, media queries, remote stylesheets and JavaScript are skipped.
Use `mdcat index.html:1` or
`mdcat sun.svg:1` to read the original source.

Open a standalone Graphviz DOT diagram with `mdcat /tmp/graph.dot`. Both `.dot` and `.gv`
files work directly and from local links. Click the diagram to toggle fit-to-window and fit-to-width.
Use `+` and `-` to zoom further and Left/Right to pan a zoomed diagram.
Direct output uses the configured terminal image protocol when available and prints the DOT source
otherwise. The bundled [oxidot](https://docs.rs/oxidot/latest/oxidot/) library uses the `dot` layout
and displays the first graph in each file.
Open a tab-separated file with `mdcat data.tsv`. The first row supplies the column headers,
and long cells wrap to fit. In browse mode, the header stays visible while scrolling, and
clicking a column header sorts the rows.
Attach `:172` (or `#L172`) to a path to jump to source line 172; this works with
clicks and the link picker. Line links to Markdown files show their literal source.
The initial browse argument also accepts `:line`, for example
`mdcat --browse src/metal_compile_options.mm:22`.
Line numbers beyond the file's end jump to its last line.
Missing
files and unsupported destinations show an error in the viewer. Local UTF-8 text files open here, including JSON, C/C++, headers, Python, GLSL, and Metal.
Source files use syntax highlighting (C++ rules for Metal); plain text retains its literal content.
For long source files, the viewer highlights the first 256 lines before opening and
continues in 256-line batches in the background. You can scroll and search the whole
file immediately. Lines farther down may briefly appear as plain text.
On reload, the viewer resumes from a saved syntax state before the first edit.
It reuses the remaining lines once both the text and syntax state match again.
Checkpoints are 128–160 lines apart and favor shallow scopes and block boundaries.
Web links are not launched.
Use an ordinary click, without Command, so Ghostty passes it to mdcat.
The normal less pager keeps its existing behavior.

JSON and JSON Lines (`.jsonl`, `.ndjson`) files and piped input in either format
use a structured view with distinct colors for keys, strings, numbers,
and literals. Collapsed objects preview an identifying or first string-valued property, while collapsed
arrays show their element count inside brackets. Arrays of up to four numbers always
show their values on one row and cannot be folded, for example `"shape": [128000, 2048]`. Arrays with at least ten elements
also show their count when expanded. If the expanded tree exceeds
the window height on opening, deeper containers and large first-level containers start collapsed.
JSON Lines records start collapsed and can be expanded independently.
Select rows with Up/Down
or j/k; Enter/Space or a click folds a container, Left collapses or selects its parent,
and Right expands. `c` folds nested containers; `e` expands all. Page Up/Down and
Home/End navigate the tree. File links still open in nested windows, and Tab lists
links even inside folded sections. Backspace returns to the parent document.
Field order, duplicate keys, and original value tokens are preserved. Invalid JSON
falls back to syntax-highlighted text. Source-line links open the original source.
Text (`.txt`) and log (`.log`) files also render complete JSON objects and arrays
that occupy their own lines, including multiline fragments. Surrounding log text
stays literal, and each fragment supports the same folding controls. Malformed
or truncated fragments remain literal text.

Press `?` to open a prompt popup and ask about the document. By default this uses Apple's on-device Foundation Models.
With Apple models, opening the prompt starts background prewarming of both the title and answer
sessions, including their instructions and shared prompt prefixes. Submission reuses those sessions.
Type a question and press Enter. A small floating window appears immediately with a spinner.
When the model generates a title, it types into the caption character by character;
the window expands from 5 to 64 columns over 100 ms once the title is ready.
If a rendered answer line needs more room, it then expands to 84 columns over 80 ms.
Both widths are capped by the terminal size; height grows smoothly with the answer.
Answers are rendered as Markdown with mdcat's styling and syntax highlighting,
and revealed character by character while preserving that formatting.
Drag its title bar or use arrow keys (h/j/k/l) to move it; Page Up/Down or the mouse wheel
scroll the answer. Escape or Tab closes the popup/window, and `?` asks a follow-up.
Ctrl+L in the response window clears the conversation when idle.
The Apple provider requires Apple Silicon, macOS 26+, and Apple Intelligence with its model downloaded;
building on macOS requires Xcode 26+. Select a query model with `-m`/`--model`: `apple`, `luna`
(`gpt-6-luna`), `terra` (`gpt-6.1-terra`), or `sol` (`gpt-6.1-sol`). The OpenAI models use low
reasoning effort and require `OPENAI_API_KEY`. For example, use `mdcat --browse -m luna file.md`.
Without an explicit model, Apple is the default; `MDCAT_QUERY_PROVIDER=openai` selects Luna by
default. An explicit model takes precedence. OpenAI requests send the complete line-numbered
document, question, and recent conversation to OpenAI.
Opening the prompt also sends the document and instructions in a background OpenAI cache-prewarm
request; this is billed as a cache write. OpenAI retains the cache remotely, and a failed prewarm
falls back to a normal answer request.
The Apple provider uses selected line-numbered excerpts, so relevant text can be omitted.
Its document passage budget is 18,000 characters; both providers use up to 1,500 characters
of recent conversation and 500 characters for the question. These are character budgets rather
than token counts; very large documents can exceed the OpenAI model's context limit.

![mdcat showcase with different colour themes][sxs]

mdcat in [Ghostty], with `--theme catppuccin-mocha`, `--theme dracula`,
and `--theme nord` (left to right), using [JetBrains Mono].

[CommonMark]: http://commonmark.org
[JetBrains Mono]: https://www.jetbrains.com/lp/mono/
[sxs]: ./screenshots/side-by-side.png

## Features

`mdcat` works best with [kitty] or [Ghostty] and a terminal font with italic characters.
Then it

- nicely renders all basic CommonMark syntax, plus definition lists,
- renders footnotes and inline markup in table cells,
- highlights code blocks with syntax definitions from [bat] (TOML, TypeScript, Dockerfile, Zig, Nix, and more),
  using the colour theme of your choice — including any theme [bat] supports via `$BAT_THEME`,
- renders inline and display math as PNGs through the kitty image protocol or as Unicode substitutions,
- renders [Mermaid][mermaid] diagrams (flowcharts, sequence diagrams, and more) in fenced ` ```mermaid ` code blocks,
  as PNGs through an image protocol, and as Unicode diagrams otherwise,
- renders [GFM alerts][gfm-alerts] (`[!NOTE]`, `[!TIP]`, `[!WARNING]`, etc.) with coloured borders and icons,
- shows [links][osc8], and also images inline in supported terminals (see above, where "Rust" is a clickable link!),
- ships nine built-in colour themes (`catppuccin-mocha`, `catppuccin-latte`, `gruvbox-dark`, `gruvbox-browse`, `gruvbox-light`,
  `dracula`, `nord`, `solarized-dark`, `solarized-light`) plus auto dark/light detection,
  (`gruvbox-browse` separates periwinkle-blue links from yellow inline code),
  and lets you fully customise colours, heading markers, and GFM alert icons/labels via
  `~/.config/mdcat/config.toml` (see [config.toml.example](./config.toml.example)),
- can render typographic punctuation (curly quotes, en/em dashes, an ellipsis) with `--smart-punctuation`,
- can watch a file and re-render it on every save with `--watch`, for a live preview while editing,
- can fuzzy-find a Markdown file to render, via `mdpick` (see below), if you have [fzf] installed.

| Terminal                               | Basic syntax | Syntax highlighting | Images | Math |
| :------------------------------------- | :----------: | :-----------------: | :----: | :--: |
| Basic ANSI¹                            |      ✓       |          ✓          |        |  ✓³  |
| Windows console (cmd.exe, PowerShell)⁴ |      ✓       |          ✓          |        |  ✓³  |
| Windows Terminal⁴                      |      ✓       |          ✓          |        |  ✓³  |
| [kitty]                                |      ✓       |          ✓          |   ✓²   |  ✓³  |
| [VSCode]                               |      ✓       |          ✓          |        |  ✓³  |
| [Ghostty]                              |      ✓       |          ✓          |   ✓²   |  ✓³  |
| [foot]                                 |      ✓       |          ✓          |        |  ✓³  |
| [xterm]                                |      ✓       |          ✓          |        |  ✓³  |

1. mdcat requires that the terminal supports strikethrough formatting and [inline links][osc8].
   This includes most modern terminal emulators, such as KDE Konsole or anything based on VTE, GNOME's terminal emulation library.
   But mdcat likely won't work well on old terminals that lack these features (e.g. the Linux text console).
2. SVG images are rendered with [resvg], see [SVG support].
3. On terminals with the kitty image protocol, math is rendered as PNG images.
   Otherwise mdcat uses Unicode substitutions.
4. mdcat doesn't detect Windows Terminal or the legacy console host specifically (there's no check for
   `$WT_SESSION`, for instance), so both fall back to the Basic ANSI tier,
   regardless of which shell (cmd.exe, PowerShell, or PowerShell 7) runs inside them.

The interactive viewer also supports SIXEL images on compatible terminals.

Not supported:

- Text wrapping inside table cells.

[bat]: https://github.com/sharkdp/bat
[gfm-alerts]: https://docs.github.com/en/get-started/writing-on-github/getting-started-with-writing-and-formatting-on-github/basic-writing-and-formatting-syntax#alerts
[osc8]: https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda
[kitty]: https://sw.kovidgoyal.net/kitty/
[resvg]: https://github.com/RazrFalcon/resvg
[SVG support]: https://github.com/RazrFalcon/resvg#svg-support
[VSCode]: https://code.visualstudio.com/
[Ghostty]: https://mitchellh.com/ghostty
[foot]: https://codeberg.org/dnkl/foot
[xterm]: https://invisible-island.net/xterm/xterm.html
[fzf]: https://github.com/junegunn/fzf
[mermaid]: https://mermaid.js.org

## Usage

Try `mdcat --help` or read the [mdcat(1)](./mdcat.1.adoc) manpage.

To pick a colour theme:

```console
$ mdcat --theme catppuccin-mocha sample.md
$ MDCAT_THEME=dracula mdcat sample.md
$ mdcat --list-themes  # preview every built-in theme
```

To customise colours, heading markers, and GFM alert icons/labels, or set defaults for flags like
`--margin`, `--smart-punctuation`, or `--columns`, create `~/.config/mdcat/config.toml`.
See [config.toml.example](./config.toml.example) for a fully annotated example, or the
[mdcat(1)](./mdcat.1.adoc) manpage's "Configuration file" section for the reference.

To use a [bat] syntax-highlighting theme for code blocks:

```console
$ BAT_THEME="Catppuccin Mocha" mdcat sample.md
```

To get a live preview while editing:

```console
$ mdcat --watch sample.md
```

See [sample/math.md](./sample/math.md) for math examples, [sample/mermaid.md](./sample/mermaid.md) for Mermaid
diagrams, [sample/alerts.md](./sample/alerts.md) for GFM alerts, and [sample/tables.md](./sample/tables.md) for
table rendering.

To fuzzy-find and open a Markdown file below the current directory (requires [fzf]):

```console
$ mdpick
$ mdpick docs  # search below docs instead
```

### `mdless` and `mdpick`

`mdcat` looks at the name it was invoked as (`argv[0]`) to decide how to behave:

- Invoked as `mdless`, it automatically paginates output, as if `--paginate` were given.
- Invoked as `mdpick`, it skips straight to the interactive picker described above, instead of expecting a file argument.

Both are the same binary as `mdcat`, just under a different name, so you get them for free by linking or copying the binary:

```console
$ ln -s "$(command -v mdcat)" ~/.local/bin/mdless
$ ln -s "$(command -v mdcat)" ~/.local/bin/mdpick
```

(make sure `~/.local/bin`, or wherever you put the links, is on `$PATH`). A hardlink or plain copy works just as well as a symlink.

## Installation

- [Release binaries](https://github.com/BIRSAx2/mdcat/releases/) built on Github Actions.
  - These binaries are built from Git source on Github Actions; you find provenance attestations at <https://github.com/BIRSAx2/mdcat/attestations>.
- Package managers — `mdcat` is available from several package managers:

  | Package manager | Command |
  | --- | --- |
  | [Homebrew](https://formulae.brew.sh/formula/mdcat) (macOS/Linux) | `brew install mdcat` |
  | [AUR](https://aur.archlinux.org/packages/mdcat-bin) (Arch Linux) | `paru -S mdcat-bin` |
  | [Nixpkgs](https://search.nixos.org/packages?query=mdcat) | `nix-env -iA nixpkgs.mdcat` |
  | [MacPorts](https://ports.macports.org/port/mdcat/) | `sudo port install mdcat` |
  | [FreeBSD Ports](https://www.freshports.org/sysutils/mdcat/) | `pkg install mdcat` |
  | [Void Linux](https://voidlinux.org/packages/?q=mdcat) | `sudo xbps-install mdcat` |
  | [MSYS2](https://packages.msys2.org/base/mingw-w64-mdcat) (Windows) | `pacman -S mingw-w64-x86_64-mdcat` |

  See [Repology](https://repology.org/project/mdcat/versions) for the full list of packages and their versions.
- You can also build `mdcat` manually with `cargo install mdcat` (see below for details).

`mdcat` can be linked or copied to `mdless` or `mdpick` (see [`mdless` and `mdpick`](#mdless-and-mdpick) above).

## Building

Run `cargo build --release`.

Building requires `libcurl`.

## Packaging

When packaging `mdcat` you may wish to include the following additional artifacts:

- A symlink or hardlink from `mdless` to `mdcat` (see above), and, if you want to ship the picker, likewise from `mdpick` to `mdcat`. `mdpick` additionally needs [fzf] installed to work; consider depending on it in your package.
- Shell completions for relevant shells, by invoking `mdcat --completions` after building, e.g.

  ```console
  $ mdcat --completions fish > /usr/share/fish/vendor_completions.d/mdcat.fish
  $ mdcat --completions bash > /usr/share/bash-completion/completions/mdcat
  $ mdcat --completions zsh > /usr/share/zsh/site-functions/_mdcat
  # Same for mdless and mdpick if you include them
  $ mdless --completions fish > /usr/share/fish/vendor_completions.d/mdless.fish
  $ mdless --completions bash > /usr/share/bash-completion/completions/mdless
  $ mdless --completions zsh > /usr/share/zsh/site-functions/_mdless
  $ mdpick --completions fish > /usr/share/fish/vendor_completions.d/mdpick.fish
  $ mdpick --completions bash > /usr/share/bash-completion/completions/mdpick
  $ mdpick --completions zsh > /usr/share/zsh/site-functions/_mdpick
  ```

- A build of the man page `mdcat.1.adoc`, using [AsciiDoctor]:

  ```console
  $ asciidoctor -b manpage -a reproducible -o /usr/share/man/man1/mdcat.1 mdcat.1.adoc
  $ gzip /usr/share/man/man1/mdcat.1
  # If you include mdless and/or mdpick as above, you may also want to support their man pages
  $ ln -s mdcat.1.gz /usr/share/man/man1/mdless.1.gz
  $ ln -s mdcat.1.gz /usr/share/man/man1/mdpick.1.gz
  ```

[AsciiDoctor]: https://asciidoctor.org/

## Troubleshooting

`mdcat` can output extensive tracing information when asked to.
Run `mdcat` with `$MDCAT_LOG=trace` for complete tracing information, or with `$MDCAT_LOG=mdcat::render=trace` to trace only rendering.

## License

Copyright Sebastian Wiesner <sebastian@swsnr.de> and Mouhieddine Sabir <me@mouhieddine.dev>

Currently maintained by [BIRSAx2](https://github.com/BIRSAx2).

Binaries are subject to the terms of the Mozilla Public
License, v. 2.0, see [LICENSE](LICENSE).

Most of the source is subject to the terms of the Mozilla Public
License, v. 2.0, see [LICENSE](LICENSE), unless otherwise noted;
some files are subject to the terms of the Apache 2.0 license,
see <http://www.apache.org/licenses/LICENSE-2.0>
