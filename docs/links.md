# Links to conversations

Code: `common/links.rs` (the address), `cli/link.rs` (the click, the way back), `cli/setup.rs`
(`link_keys`, `LinkSetup`), `cli/sleep_view.rs` (`--peek`), `serve/web.html` ("Links to conversations").
Tests: `tests/links.rs`, with a real tmux client and clicks; `tests/phone_page.js`.

`hive link <id>…` prints `[title](http://localhost:<port>/c/<full id>)`, one a line; without an id, for the
conversation that runs it. Claude writes that when it names a conversation (the mode texts and `/hive:ask`,
`/hive:spawn` say so), and its Markdown links reach tmux as real ones (OSC 8).

## The address

`http://localhost:<[web] port>/c/<id>`, the dashboard's own page. Claude renders `hive://c/<id>` as well, but nothing
else can open that one: Claude itself never does. This one also works in a browser.

**It is untrusted**: any page or file that Claude quotes can hold one, under any text.

- `links::parse` takes the exact form with a full id, and nothing else of an address is used. The id is looked up before anything happens.
- tmux asks `links::tmux_pattern` before it puts an address into a command, so no character a shell acts on gets there. It is the
  same exact form, port included: **run `hive setup` again after changing `[web] port`**.
- **A click only shows.** It starts, wakes, types and answers nothing. Nor does the page `/c/<id>`: it is the phone page,
  which then shows the conversation.

## A click in tmux

| The conversation | What a click does |
|---|---|
| has a window here, asleep ones too | the client that was clicked in goes to it, by pane id, across sessions |
| closed, frozen, or asleep with no window | its quick view in a popup: Enter reopens, thaws or wakes it and goes there, Esc closes the popup |
| unknown, on another machine, in foreman | the reason on the status line |

The popup is `hive sleep-view <id> --peek <client>`. It makes no window and changes no state, so a look at a closed
conversation leaves nothing behind. Enter runs `hive link-open`.

**Enter and the pages' Resume, Thaw and Wake share `conversations::bring_back`**: one look and what follows from it, under the lock of a
wake, held until the new Claude is seen (5 s at most). So a popup and a page that ask at once start one Claude, and the client
goes to its pane, not to whatever window is current. It refuses one that runs outside of this tmux, or whose folder is gone.

**The key is the release of the button** (`MouseUp1Pane`), measured with tmux 3.8 and Claude 2.1.358:

- tmux's bindings win also when Claude itself has the mouse (its fullscreen mode).
- A drag ends in another event, so text that starts on a link can still be selected.
- With the press instead, the client has moved when the button is let go, and the other window's Claude gets that release.
- **The program gets the press, and not the release, of a click on one of our links.** Claude opens a link that is clicked when its
  terminal is Ghostty, and with Option or Ctrl in any: the click went to the conversation and opened the browser as well. A press
  alone leaves nothing behind there: no selection, and the next click or drag is whole. Every other click goes to it as before, other
  links included.
- The same for Ctrl, Option and Shift, which are keys of their own in tmux. Cmd is in no mouse report: Cmd+click is a plain one.
  **Cmd+Shift+click never reaches tmux**: Ghostty opens the address in the browser.
- It needs tmux's `mouse on`, and a tmux that knows `mouse_hyperlink`. Without them nothing changes.
- Only what the terminal was told is a link counts. An address that a program prints as plain text is not one.

`prefix+b` goes back to the pane where the click was, and again forth. tmux has `switch-client -l` between sessions and
`last-window` inside one, and neither knows which of them a click was. So the pane is kept in a tmux server option named after the client's tty
(`@hive_back_…`), until the server ends.

`hive setup` writes the keys to `~/.hive/link-keys.tmux`, reads that into the running tmux and has `~/.tmux.conf` read it. It takes the
place of the two lines that the first version had pasted there. A key that already does something else is left alone and reported
as skipped.

**To try a click, be Ghostty.** Claude asks tmux for `#{client_termtype}`, which is what the terminal answers to `CSI > q`. A
test client that doesn't answer it gets another Claude, one that opens nothing on a plain click.

## On the pages

A tap opens the conversation in place, and Back returns to where the link was. One in no window gets a sheet that says how it
stands, with the button that reopens it. The lists leave out archived conversations and old ones in no project, so for an id they don't
have the page asks `GET /api/conversation?id=`, which gathers: never poll it. The page takes any port in the address, since it may be served from another one. Cmd+click opens a new tab.
