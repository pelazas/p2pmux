# Using p2pmux

For details beyond the README, start with [the README](./README.md) if you have not
installed p2pmux yet.

## Sessions

`p2pmux` with no arguments needs none of what follows: it puts this terminal in a session, always.
On a machine you have paired it rejoins the session your pairing recorded, so every machine you
own converges on one; on a machine with no fleet it starts a session and drops you straight into
the shell. A session someone is already sitting in is passed over rather than fought over, so a
second window on the same machine gets its own terminal instead of an error. The commands below
are for naming a specific session out loud.

`p2pmux attach` returns to a session already running here, with a name or with none at
all for the one started most recently that is not already open in another terminal.

`create` starts a session-scoped background node, then attaches the local TUI client. `join` does
the same unless its ticket names a live member this machine already has, in which case it attaches
to that member.
Ctrl+Q asks which leaving you meant: `d` detaches that client without stopping shells, Iroh, or
hosted panes, and `k` ends the session on this machine. Its panes die with it, and a session
nobody is left hosting a pane in is over. Enter is `d` and Esc backs out, so a reflex press never
destroys work. Detaching prints the exact `--resume`, `attach`, and `kill` commands needed to
return. Use `p2pmux --resume` for the
live-session picker, `p2pmux attach [name]` to attach directly, `p2pmux rename <old> <new>` to
rename a session, and `p2pmux kill <name>` to shut it down gracefully. Killing a coordinator asks
for confirmation; use `--yes` for non-interactive scripts. A rename updates the name the running
session is showing, including guests already in it; a guest whose machine already has that name
locally keeps a `-2` suffix, the same way joining does.

`p2pmux list` prints the live sessions on this machine and the names each command takes:

```text
NAME       ROLE         CODE         UP
firenze    coordinator  7REWA-P3QEQ  12m
firenze-2  member       -            11m
```

`CODE` is `-` for a session you joined rather than created, for the first few seconds of a new one,
and for a coordinator that could not reach the rendezvous and so has only a ticket. `p2pmux --version` reports the
build, which is the first thing to put in a bug report.

Every `create` automatically receives a memorable world-city session name such as `tokyo` or
`cape-town`; no session name is required. `create --session-name <name>` remains available when
you want to choose a name explicitly; it is refused when a session running here already has that
name. A joining peer uses the coordinator's session name for its
local chrome and finder record when that name is free locally; on one machine it adds `-2`, `-3`,
and so on to avoid a collision. Automatically chosen create names avoid live local session names
the same way.

There is one local client per session: a second attach is refused rather than taking over. The
finder descriptor is the only durable session data, under `~/Library/Application Support/p2pmux/`
on macOS and `$XDG_STATE_HOME/p2pmux/` (`~/.local/state/p2pmux/` unless you set it) on Linux.
The Unix socket is under `$XDG_RUNTIME_DIR/p2pmux/` where Linux provides one, and `/tmp/p2pmux-$UID/`
otherwise, which is also where macOS keeps it. Screens, PTYs, tickets, layout state, and focus are
never restored from disk. The node survives an explicit Ctrl+Q, then `d`, detach; closing the terminal ends it.
It is not managed by launchd or systemd
itself. The *fleet agent* is managed that way, only if you asked for it: `p2pmux daemon install` writes a
launchd agent on macOS or a systemd user unit on Linux, so a paired machine rejoins its home
session at boot and can be invited into sessions you start later. `p2pmux pair` offers to install
it, and remembers a no. Local IPC is intentionally versioned as an implementation detail, so restart an existing
session after upgrading when attach protocol changes are present.

Everyone in a session runs the same wire protocol. It is pinned per release and never negotiated
down, so a peer on a different one fails its join. It reports an unsupported protocol version,
naming both numbers and saying which machine is old, rather than entering a session it
only half understands. Which releases share a pin, and where it last moved, is in
[CHANGELOG.md](./CHANGELOG.md#compatibility). When two of your own machines will not talk to each
other, `p2pmux --version` on both is the first thing to check.

To dogfood the shared layout on one machine:

```text
Terminal 1: cargo run -- create
Terminal 2: cargo run -- join <the code from Ctrl+S>
```

`cargo run -- local` starts one local shell with no session at all. Press Ctrl+Q to leave p2pmux.
Its PTY grid is fixed from the terminal size at startup: larger windows leave extra cells blank
and smaller windows crop the upper-left fixed viewport.

## Driving a session from a script

`p2pmux ctl` talks to a live session without taking the TUI seat, so a fleet-agent node with
nobody attached still answers. It does not start a session: if none is running, start `p2pmux`
first. `--session` names one as `p2pmux list` prints it; omit it for the fleet session when this
machine is paired, otherwise the newest live one.

Stdout is JSON. Failures are one sentence on stderr. The six verbs:

```text
p2pmux ctl [--session NAME] machines
p2pmux ctl [--session NAME] agents
p2pmux ctl [--session NAME] spawn [--new] --machine NAME -- <command...>
p2pmux ctl [--session NAME] send <pane-id> [--] <keys>
p2pmux ctl [--session NAME] focus <agent>
p2pmux ctl [--session NAME] events
```

`machines` is the pairing-owned list, including this machine. `agents` is the same roster Ctrl+O
shows. `spawn` starts an allowlisted command on a machine you own, or a login shell when the
command is empty. Nested `p2pmux` is refused. The command waits until the pane exists. A spawn
on this machine starts in the focused pane's cwd when that pane is hosted locally and its cwd is
available; otherwise, and on any other machine, it starts in that machine's p2pmux process cwd.

Without `--new`, a live pane already titled `chat: {command}` on that host is reused; a pane that
has exited or finished is not. `--new` always starts a pane, which is what two jobs on one
machine need. The JSON includes `visible_to_guests` when someone unpaired is in the session: the
pane still opens, and anyone holding the join code can see it. Omit `--session` so ctl talks to
the fleet session; a runner that wanted a private fleet skips the spawn when that flag is true.

`send` writes the keys as PTY bytes, with no extra newline and no key names. However long the
payload, the command prints one JSON object, `{"pane_id":N}`. A long payload goes out in pieces;
if a later piece cannot be delivered, the error says how many bytes already reached the pane. It
fails if someone else holds the pane's input lease. It is typing, not a way to hand work from one
agent to another. `focus` only moves to an agent that already has a pane — `p2pmux ctl spawn` is how one
gets there. `events` prints `needs_you` / `done` / `error` as JSON lines: a snapshot first, then
each change. The `message` field is present only when this node already has it, so a laptop
watching a droplet sees the state and not the sentence.

One agent finishing so another can start: wait on `events` until that `pane_id` is `done`, then
`spawn --new` with the next command. The payload belongs on the command line (`claude -p …`),
not in `send`. `p2pmux setup` installs a skill so Claude Code and Cursor know that: list with
`ctl agents`, start work with `spawn --new`, never `send` into a live agent.

Ctl has its own pin, currently 1, independent of the peer wire pin. A client and a node that do
not share it are told both numbers and which end to upgrade. A node too old to speak ctl at all
says so after a short wait rather than hanging.

## Inviting someone

`Ctrl+S` shows the line your guest runs. Enter copies it; send it as-is:

```text
p2pmux join 4KP7Q-M2XRW
```

That is the whole invite. Ten characters, good for 6 hours, and it resolves from any machine on
any network. Your guest needs nothing else, and nothing about your setup.

Treat it like a password: it grants full shared-shell access to the session, to anyone who runs
it, for as long as the session lives. Only a coordinator can invite; a guest is told so.

It is also available from a shell and printed to stdout alone. `p2pmux code | pbcopy`,
`| wl-copy`, or `| xclip -selection clipboard` gives you something directly pasteable:

```text
p2pmux code              # the one session hosted on this machine
p2pmux code <name>       # when several are; the name is the one p2pmux list shows
```

### The ticket behind the code

The code is not a second credential. It *is* a ticket, stored where your guest can fetch it. Your
machine derives two independent values from the code: an index to store the record at, and a key
to seal it with. Only the index reaches `rv.p2pmux.com`, so the service holds an opaque handle and
a sealed blob and has nothing that would let it join. Terminal traffic never goes near it. That
is peer to peer, or over an iroh relay when NAT requires it.

You deal with the ticket directly in one case: the rendezvous being unreachable when your session
starts, which leaves no code to mint. The share panel says so and offers the ticket instead: some
170 characters, never expires, contacts no service at all. `t` copies it, `p2pmux ticket <name>`
prints it, and `p2pmux join <ticket>` works the same way from the other end. That fallback is why
an outage in a service we run cannot stop you sharing a session.

Tickets are emitted as `p2pmux-v3:`, which carries 32 independent random bytes as the join
credential. `join` still parses `p2pmux-v1:` and `p2pmux-v2:` tickets, in which the credential
*was* the coordinator's endpoint public key, a value published to discovery. Those tickets
grant a session no secret ever protected.

## When the coordinator goes away

The coordinator is the member that orders layout changes, admits joiners, and seals the ledger.
Losing it does not end the session: every pane runs on the machine hosting it, control leases are
settled there, and screen data travels peer to peer, so panes keep running and keep taking input.
What stops is everything structural: splits, new tabs, renames, deletes, and new joiners. The
footer says so rather than leaving a request to hang.

After five minutes without the coordinator, the earliest-joined survivor takes the role over and
structure works again. The five minutes start when the link is given up on, which is up to half a
minute after the last word from the coordinator. Members further down the join order wait an extra three seconds each and
follow the first takeover they see instead of starting their own, so a room settles on one
coordinator without anyone voting. A coordinator that merely blinked, from a relay hiccup or a lid
closed for a minute, keeps the role, and one peer reattaching cancels the clock. A coordinator
that comes back after the grace window rejoins as an ordinary member; it does not reclaim the
role.

That is for a coordinator that went quiet. One that ends its session with `Ctrl+Q` then `k`, or
`p2pmux kill`, says so. If nobody else hosts a pane the session is over, and every guest is told who
ended it and returned to their shell. Otherwise the earliest-joined survivor takes over at once, and
the panes that ran on the departed machine go with it.

Two consequences worth knowing before you need them:

- The join code changes. The old code is sealed under a secret only the session's creator holds,
  so the successor mints a fresh ticket and a fresh code. An invite already pasted into a chat
  stops working. Press `Ctrl+S` on the new coordinator for the current one.
- The panes of a machine that went quiet stay put as unavailable placeholders. They are not reaped
  on a timer, because removing them would rearrange the grid under people mid-sentence.

`P2PMUX_FAILOVER_GRACE_SECS` overrides both five-minute windows for a session, which is mostly of
interest to the end-to-end tests.

### When a guest goes quiet

A guest whose network drops, or whose laptop goes to sleep, keeps its place for the same five
minutes. Its shells keep running on its own machine, its panes stay in the layout, and everybody
else carries on, layout changes included. When the link is back it reattaches by itself. After five
minutes its panes are removed. A guest that leaves on purpose takes its panes with it at once.

### When the session itself ends

A session that stops while you are in it drops you back to your shell with `p2pmux node ended`,
followed by whatever the node had to say for itself, such as `box ended the session`. One that nobody
asked to end exits with status 1. The node has no terminal of its own, so it
keeps a log beside its socket: `/tmp/p2pmux-$(id -u)/<id>.log` on macOS and `$XDG_RUNTIME_DIR`
otherwise. That is where a longer story is. A session you end yourself takes the log with
it; one that ended on its own leaves it for you.

Nothing else on the machine can end a session for you. `p2pmux list`, `attach`, `ticket` and
`--resume` all read the socket directory, which every p2pmux this user runs shares whatever
`HOME` started it, and a session that is busy enough to refuse a connection used to look dead to
them. Liveness is settled with the process table now, so a test harness or a script running in a
sandbox `HOME` cannot delete a running session's record or unlink its socket.

## Control

Only one peer controls a pane while they are actively typing. After 30 seconds without
activity, the host clears the controller and the pane becomes free. The next member's ordinary key
claims the free pane and is delivered as its first input; active typing is protected, so there is
no forced takeover. Anything you type into a pane someone else is using is not sent, and the footer
says who has it. A pane's host owns its PTY, not its control lease: newly created split and tab
panes start free. Ctrl+Q answered with `d` detaches only the local p2pmux view and releases its
local control leases; F9 and F10 continue through to the focused PTY.

Shared-layout commands belong to local mux modes and never reach a PTY. `Ctrl+P` or `Ctrl+T` enters
its mode. The arrows can be pressed repeatedly; any other command runs once and ends the mode, so
what you type next goes to the pane. Press `Esc` to cancel, which is also safe straight after
opening a pane or tab, or type any normal key to leave the mode and send that key to the focused
PTY. A key held with Ctrl or Option passes through to the PTY without ending the mode. `Ctrl+F` is
`forward-char` and `Ctrl+C` is an interrupt, neither aimed at the mux. The mode still clears itself
two seconds after the last command.

## Keys

- `Ctrl+` arrows: move focus to the neighbouring pane in that direction in the current tab.
- `Option+` `<shift>` + arrows: the same thing. Kept for the muscle memory it built; some
  terminals need Shift with Option for horizontal arrows.
- `Ctrl+Alt+` arrows: *not* a focus key. Forwarded to the pane untouched, which is how you still
  send a readline word-jump now that `Ctrl+` arrows stop at p2pmux. `Ctrl+P` then an arrow is the
  other way round it.

A pane is a neighbour if it is past this pane's edge in that direction and its span overlaps this
one's. Panes that only sit past a corner are used just when nothing is properly beside you, so an
arrow never leaves sideways when there is somewhere it should have gone.
- `Ctrl+P`, then `n`: split the focused pane using its current aspect-ratio axis, or the largest
  pane that still can be split when the focused one is already four splits deep. The new PTY
  runs on the requester's machine and inherits the target pane's cwd when that pane is hosted
  locally by the requester and its cwd is available; otherwise it starts in the p2pmux process cwd.
- `Ctrl+P`, then `r` / `l` / `d` / `u`: create the new pane right / left / down / up of the
  focused pane. Its local PTY inherits the target pane's cwd under the same conditions.
- `Ctrl+P`, then `x`: delete the focused pane. Only that pane's host may delete it.
- `Ctrl+P`, then `i`: copy this session's full join ticket to the clipboard, for inviting someone
  on another machine. Coordinator only.
- `Ctrl+P`, then `k`: lock the focused pane. A locked pane accepts input only from its own host,
  and its header reads `locked by <name>` for everyone else.
- `Ctrl+P`, then `Shift+L`: lock the whole session. The coordinator then refuses any peer that
  has never joined it, telling them the session is locked rather than just dropping them. Peers
  already inside are untouched, and one that reconnects after a drop is still let back in, as is a
  member whose p2pmux was restarted on the same machine. The tab bar reads `locked` while it holds. Coordinator only; a guest is told so.
- `Ctrl+P`, then `e`: rename the focused pane for every admitted member. Enter saves; Esc
  cancels; a blank title restores `Pane #N`.
- `Ctrl+P`, then `z`: zoom the focused pane to the whole content area, and again to give the
  siblings their space back. A local view choice that no other member sees. The program inside gets
  the whole area too, when the pane is hosted here and nobody else is looking at that tab; while
  someone is, it keeps the shared size so their view is not cut off, and the footer says so. The
  bottom border reads `zoom` so a zoomed pane is never mistaken for a tab with one pane in it. Moving focus stands the zoom down, since looking
  elsewhere and hiding elsewhere cannot both be what you meant. Nothing to zoom on a tab that is
  already one pane, so the key does nothing there.
- `Ctrl+P`, then `Shift+R`: repaint the whole screen. Nothing else in p2pmux asks for this: the
  client draws only the cells that changed since the last frame, which is what keeps a busy pane
  cheap, and it works because the client knows what is on your screen. When something else has
  written there, such as a terminal that measures an emoji differently, a stray escape from a program in a
  pane, or another multiplexer outside p2pmux, that knowledge is wrong and the cells it believes are
  already right are never written again, so the stale glyphs stay. This throws that belief away.
  Purely local, like zoom: no peer sees anything happen. Resizing the window by a column has the
  same effect, which is how people used to find their way out.
- `Ctrl+P`, then arrows: move focus.
- `Ctrl+T`, then `n`: create a tab with a local PTY on the requester's machine.
  Its shell inherits the focused pane's cwd when that pane is hosted locally and its cwd is
  available; otherwise it starts in the p2pmux process cwd, the same rule a split follows.
- `Ctrl+T`, then `x`: delete the current tab only when the requester hosts every pane in it.
- `Ctrl+T`, then `e`: rename the current tab for every admitted member. Enter saves; Esc cancels;
  a blank title restores `Tab #N`.
- `Ctrl+T`, then left/right: switch tabs.

The final pane in a tab must be removed by deleting its tab; the final tab cannot be deleted. When
a pane shell exits, p2pmux preserves its final screen and marks the pane exited for everyone.
Exited panes accept no input or control claims; only the pane host can close one with `Ctrl+P`,
then `x`.

## Chrome

The tab bar's right edge reports the session's connectivity: `direct 55ms` when traffic is
peer-to-peer, `relayed 120ms` when it is going through a relay server, and `×N` when more than one
peer is connected. A member who detached stops counting, unless a pane here is running on their
machine. The number shown is always the worst path, since one peer stuck on a relay is
the thing worth noticing. A peer nothing has arrived from for eight seconds shows as `no reply 12s`,
and its panes are dimmed and marked `not responding` until it answers. `locked · direct 55ms` when the session is locked.

Nested ratio-controlled splits go four deep, at most 8 panes per tab and at most 9 tabs. Each pane
title shows `Pane #N host: <name> control: free|<name>|…`. A pane being driven by a member is
drawn in that member's own color, the same color as their tab dot, so the border says who
holds it, and every member sees that pane the same color. A free pane you are focused on is
white; red-orange is left for a controller who has since dropped out of the session. Pane mode
gives the locally focused pane a red border; Tab mode dims inactive tab labels. Click tab labels
to switch tabs without claiming control or sending input.

The dark contextual footer uses red key accents: normal mode is
`Ctrl+ <p> PANE   <t> TAB   <q> QUIT   <↑↓←→> FOCUS    type to claim when free`;
pane mode is
`PANE MODE  <←↓↑→> FOCUS   <e> RENAME   <n> NEW   <r/l/d/u> SPLIT   <z> ZOOM   <x> CLOSE   <k> LOCK   <L> SESSION   <R> REDRAW   <Esc> BACK`, dropping SESSION and LOCK first, then longer pane actions, while REDRAW and BACK stay named at a typical 100-column terminal. The bar sheds whole clauses rather than clipping mid-word, and below its floor the hints vanish;
tab mode is `TAB MODE  <←→> SWITCH   <e> RENAME   <n> NEW   <x> CLOSE   <Esc> BACK`.

## Presence

Presence shows where every other member is looking. Each member gets a color from their slot in
the session's member list, and that color identifies them everywhere: a dot per member on each tab
they are on, their initial on the bottom border of the pane they are watching, the border of any
pane they are driving. Watching is not controlling. A watcher only ever leaves an initial on the bottom
border, and the member holding the control lease is drawn as a reversed chip.

Presence is silent when nobody moves. A member publishes their focus only when it changes, the
coordinator caches the latest one per member and replays it to joiners, and there is no heartbeat
or timer in the path. Detached members report no location rather than leaving a marker behind.

## Mouse

Clicking a pane focuses it locally without taking control or sending input. When p2pmux runs
inside Zellij, Zellij may swallow mouse events; try Zellij with mouse mode disabled or a locked
passthrough configuration.

Drag inside a pane's terminal content to select text; releasing the mouse copies it to the system
clipboard: `pbcopy` on macOS, and `wl-copy`, `xclip` or `xsel` on Linux, whichever is installed.
Over `ssh` or in a bare TTY, where none of those exist, p2pmux asks the terminal emulator itself
via OSC 52; terminals that do not implement it drop the request silently, so a copy can be
reported that did not land.

A program in a pane can copy too, such as an editor or `tmux` inside it, if you allow it: set
`program_clipboard = true` under `[ui]` in `config.toml`. It is off by default, because printing a
file somebody else wrote is enough to send the sequence (OSC 52), and what it copies is what you
paste next. The setting covers panes on your own machine only. A program can never read the
clipboard, and a program on somebody else's machine can never write to yours.

Dragging out through the top or the bottom of a pane scrolls it, and keeps scrolling while you hold
the pointer there, so a selection is not limited to what fits on screen. Both ends stay on the lines
they were placed on rather than on the rows they happened to land on, so what you copy is every line
between them, including the ones that scrolled past on the way. A row that exists only because the
pane wrapped the text to fit is copied as part of the same line, not as a second one. Out through a
*side* scrolls nothing: that is reaching for the pane next door.

Drag a shared pane border to resize its split. Corner drags lock to one axis after a
short motion threshold, preview locally, and commit one shared ratio on release. The affected pane
hosts then resize their own PTY and VT screen and publish their local grids.

When the focused pane's program turns on xterm mouse reporting, such as an editor, a pager, or a coding
agent's input box, clicks, drags, and the wheel go to that program instead, so clicking moves its
text cursor. Hold `Shift` to select and copy as usual. The mux keeps every event such a program
should not see: presses on borders, tab labels, and the footer, presses on a pane that is not yet
focused (which focus it instead), and anything over a pane scrolled into history. A plain shell
prompt does not report mouse, so nothing changes there.

## Scrollback

A pane keeps the last 10,000 lines that scrolled off it. Closing the pane drops that history,
and so does closing its tab. Starting a scroll freezes the history for that browse session, so output
can continue at the live edge without changing what is being read.

A pane on another machine scrolls the same way. Its lines stay on that machine until somebody
scrolls back, and then come over a page at a time, as far as you scroll and a little further. The
first notch waits for the network; the ones after it do not. Both machines need a version that can
do this, and the footer says so when the other one is older.

That means everybody in a session can read back through any pane in it, including lines from before
they joined.

A resize, a split or a reconnect ends that browse session because a reflow rewrites the grid the
frozen window was taken against. It does not touch the pane's history. The next notch of the
wheel starts a fresh browse session over the rows that were always there. A zoom that gives the
program more room does the same, and one that is only a view leaves the browse where it is. Retained
rows keep the width they were written at, so a pane that got narrower clips them rather than losing them.

Alternate-screen applications have no scrollback to browse at all.

A pane being browsed shows no cursor: it is not displaying where its program's cursor is, and a
caret left blinking on a row of history says otherwise. Typing returns the pane to its live edge
and the cursor with it, and so does anything that ends the browse session, such as a resize or a node
answering that the rows are gone.

Slow viewers may receive coalesced screen deltas and then a fresh snapshot to recover. Resizing an
outer terminal reflows locally hosted panes: the host resizes its PTY and VT screen and commits any
changed host-owned grids. Guests only receive the resulting commit and screen snapshot.

## What a pane's terminal answers

A pane is a real PTY, and programs interrogate the terminal behind one. A query is a blocking
round trip: the program writes it and reads until an answer arrives. An unanswered query does
not degrade a program, it stops it. A pane answers:

| Query | Answer |
| --- | --- |
| `CSI 6 n` (cursor position) | `CSI row ; col R` |
| `CSI ? 6 n` (DECXCPR) | `CSI ? row ; col ; 1 R` |
| `CSI 5 n` (status) | `CSI 0 n` |
| `CSI 18 t` (text area) | `CSI 8 ; rows ; cols t` |
| `CSI c`, `CSI > c` (device attributes) | a VT100 with the advanced video option |

The answers come from the machine hosting the pane, so a pane on another member's laptop is
answered by their node, about their grid. That is the only correct answer.

That covers the common way a program measures its terminal: park the cursor far past the end with
`CSI 999 ; 999 f` and ask where it landed. p2pmux treats `f` (HVP) as the `H` (CUP) it is, so the
cursor really moves and the reported size is the pane's own.

p2pmux does not answer colour queries. `OSC 10` and `OSC 11` ask for the terminal's foreground and
background, and no p2pmux process can see the terminal you are looking at. A pane hosted
elsewhere has no single such terminal at all. An invented answer would make an application pick a
palette against the wrong background, so these stay silent. Programs that use them for light/dark
detection fall back to their default.

## The inbox

`Ctrl+O` opens the inbox. So does bare `p2pmux` whenever it rejoins a session that already
exists rather than creating one. It is one screen listing every supported coding agent
running on every machine in the session, sorted by which one is blocking you, with a miniature
window of every pane in the multiplexer beside that list. A page of those windows is four across
and two down. Supported agents
are Claude Code (`claude`), Codex (`codex`), Cursor Agent (including its `agent`/Node argv), Pi
(including Node-based launches), and OpenCode (`opencode`).

```
p2pmux (paris) │ inbox 2 │ Tab #1 · Tab #2

 Agents · 2 need you
›● desktop    claude     needs you    2m14s  ┌ tab 1 · pane 2 ─┐ ┌ tab 2 · pane 1 ─┐
   wants to run: rm -rf node_modules         │ claude          │ │ cargo test      │
   work/api · tab 1 · pane 2                 └─────────────────┘ └─────────────────┘
 ✗ laptop     codex      error        1m02s  ┌ tab 3 · pane 1 ─┐
   cargo test --all exited 101               │ opencode        │
                                             └─────────────────┘
 Machines
 ● laptop   this machine · 2 agents
 ● droplet  ready
 a  add a machine
 enter open · a add machine · n new terminal · q quit
```

Agents sit in the left column, machines directly under them, and every pane in the session
occupies a small window in the rest of the screen. A page is four across and two down; more
panes turn the page rather than shrinking the tiles. Click a window to land on that tab and
pane. A terminal too narrow or too short to hold the grid keeps the lists full width, as it did.

Each agent gets a card: a status dot, the machine it is on, the agent, its state and how long it
has been in that state; then its own words at whatever length it said them; then the repository it
is in and the tab and pane `Enter` will put you on. Cards sort blocked → done → running → idle: an
agent that needs you never appears below one that does not, and that is the point of the screen.

The list is paged rather than scrolled, at most eight agents to a page, and the count beside the
title is of the whole list, so a page you cannot see is never hiding something that needs you.
A terminal too short for cards drops the location line, and then falls back to one line per agent.

Opening a row puts you on the tab that agent lives on, focused on its pane, with the rest of that
tab drawn around it. The focused pane's border says which one you landed in, so there is nothing
to hunt for, and the panes it shares the tab with stay where you left them. Use `Ctrl+P` then `z`
if you want the agent alone on screen.

| Key | Does |
|-----|------|
| `Ctrl+O` | The inbox, from anywhere including inside a live terminal |
| `Ctrl+A` | The same, kept for the muscle memory the old agents overlay built |
| `Enter` | Go to the selected agent's tab and focus its pane |
| `a` | Add a machine to your fleet |
| `n` | New terminal on this machine |
| `↑` `↓` | Move the selection |
| `h` `l` | Turn the page, when there is more than one |
| `q` | Quit |

`Esc` is deliberately not the way back. Claude Code interrupts on it and vim needs it
constantly, so swallowing it would break the terminal you just opened. Inside a pane every
unmodified key belongs to the program running there.

Left-clicking a card opens it. Left-clicking a machine opens a terminal there, the same as
Enter with the cursor on that row. Left-clicking a preview tile opens that pane. The mouse
wheel over the agent list turns the agent page; over the grid it turns the pane page. To retain
readline's beginning-of-line shortcut, press `Ctrl+A` twice within 200ms to forward one Ctrl+A
to the focused PTY instead.

### Agents in another session

The inbox lists every agent on every machine in the session, not only the ones in panes this
client is showing you. A `claude` started in iTerm is on the list, and so is one left behind in a
p2pmux session you detached last Tuesday. The rows say which of the two each one is.

An agent in another p2pmux session is drawn dim, and neither the cursor nor the pointer stops on
it. Its last line carries the way in instead:

```
 ● laptop     claude                  needs you
   permission: write to /etc/hosts
   another p2pmux session · p2pmux attach dakar
```

What it is doing is read from this machine, not from the session it is in: its hooks leave a
record next to the session sockets, and every p2pmux you run reads that back. So the state is as
true here as it is over there. An agent with no hooks installed still says `state unknown: no
hooks`, in that session and in this one alike.

Run that from a terminal, not from a pane in here. Reaching it from inside would mean a whole
second p2pmux nested in a pane of this one. That takes the prefix key from the mux around it
and, on a session that already has a terminal, ends at `already attached` and leaves an empty
shell. `p2pmux` refuses to open one from inside a pane for that reason. Unset `P2PMUX_PANE_ID`
to force it. The row stays on the list because it is the only record of where that agent went.

It does not feed the `inbox N` badge either. Going to an agent is what answers its summons, and
there is no going to that one from here, so a count including it could only ever rise. The row
still says `needs you` in its own state column, where it is true.

### The machines list

Every machine you have paired with is listed under the agents for as long as the inbox is
up: whether it is answering, whether it accepts work from your machines, and how many agents it is
running. A machine that is paired but not in the session is one you own that is not answering, and
it says `asleep` rather than disappearing.

On a wide terminal the list sits under the agent cards, one line per machine, so the pane grid
can use the rest of the screen. A terminal too narrow for that grid puts the same table under the
agents instead, and one too narrow for that falls back to a line of names and ticks, which still
answers "is my fleet up", which is what earns it the space.

`a` adds one, without leaving the screen:

```
╭─ Add a machine ────────────────────────────────────────────╮
│                                                            │
│  On the machine you want to add, run:                      │
│                                                            │
│  p2pmux pair 4KP7Q-M2XRW                                   │
│                                                            │
│  Not installed there yet? First run:                       │
│  curl -fsSL https://p2pmux.com/install.sh | sh             │
│                                                            │
│  ⠹ waiting for it to join…                                 │
│  Anyone who runs it gets a full shell here.                │
│                                                            │
│ <c> COPY   <Esc> CLOSE                                     │
╰────────────────────────────────────────────────────────────╯
```

The panel stays up and reports the machine arriving, so the half of pairing that used to mean
running something else somewhere else happens on the screen you started from. It is the same
invite `Ctrl+S` hands out, so it carries the same warning: anyone who runs that line gets a full
shell on this machine. Only the machine hosting the session can offer one; a member is told so.

It records the session's ticket in `pairing.toml`, which is what makes bare `p2pmux` rejoin on
both machines afterwards. It does not answer the accepts-work question. That is asked once, by
`p2pmux pair`, and its answer is default-deny.

`m` moves the cursor into the machine list, and the arrow keys walk it from there; `m` again or `Esc`
hands the cursor back to the agents. With it on a machine, `enter` and `n` both mean "a terminal
*there*". A click on a row does the same. One machine is one row however many p2pmux it has run, because a peer id belongs to a
process and the row is about the box.

The `inbox` badge in the tab bar carries the count of agents blocked on a human, in amber, so it
stays visible while you are deep inside a terminal. It never shows a zero: absence is quieter and
means the same thing. Going to an agent's pane answers its summons and drops it from the count.
the badge means "somebody is waiting on you and you have not been", so standing in front of the
question answers it. The next question from that pane counts again: answering one is not muting
the pane. An agent that blocks in a pane you left focused and walked away from still counts, which
is the case the badge exists for.

Working directories are shared with every member as part of the existing trusted shared-shell
model, so do not use a session with people who should not see repository paths. What the agent
*said* is not: that line reaches your own inbox and stops there, because a session is shared with
everyone holding the ticket. A row for a pane hosted by another member shows their agent's state
but never its words.

Known gap: a remote row reads `needs you` with nothing after it, so you have to press Enter to
find out what the agent wants, on exactly the rows where knowing first would save
the trip. The fix is not to broadcast the words to the session, which would hand them to any human
collaborator holding the code; it is to send them only to machines you have *paired* with, which
is a distinction the wire cannot currently draw. Until it can, the inbox stays quiet rather than
generous.

### Every state comes from a hook

p2pmux does not guess what an agent is doing. It used to infer `working` and `done` from how long a
pane had been quiet, and that could not work: silence looks identical whether an agent is thinking,
waiting on a permission prompt, or finished. The guess fired completions mid-task and could never
once report `needs you`, the state that actually costs you time.

The process scan answers one question, *which* agent is running in a pane, and the agent's own
hooks answer the rest. Watching processes may report `running` or `idle` and nothing else; only a
hook may ever say `needs you`. Until a hook reports, the row says so in its own description column:

```
 ○ desktop   cursor   running     state unknown — no hooks              7m
```

The label is per row rather than a banner over the list, so the warning sits exactly where the
doubt is. When nothing at all is reporting, the inbox adds one line under the rows:

```
Run `p2pmux setup` to see which agents need you.
```

Row text is the agent's own words, never a model-written summary. A richer sentence that can lie
about what an agent did would defeat the entire point of not reading the terminal yourself.

This holds for an agent p2pmux never started, too. A `claude` you left running in another terminal
has no pane to report for and no node socket to report over, so its hooks leave one small record in
your private runtime directory instead, named after the agent's own process; the same scan that
found the process reads it back. Nothing else expires those records. A loose agent *is* its
process, so a `needs you` from one that has been waiting an hour is still waiting, and the row goes
when the process does.

### Wiring up an agent

```
p2pmux setup                 # every agent this build knows how to wire
p2pmux doctor                # check they are wired
p2pmux setup claude          # or name one
p2pmux setup opencode --uninstall
```

Two agents have a hook surface today: Claude Code and OpenCode. `setup` with no agent named wires
both and reports each on its own line. That is the form the inbox's nudge tells you to run, and a
machine whose agents are unreported should not then have to pick which of them to fix. One agent
failing does not stop the other.

#### Claude Code

`setup` writes seven marker-owned entries into `~/.claude/settings.json`, one per lifecycle event,
through a temporary file and a rename. Every entry it writes carries `"owner": "p2pmux"`, so
installing replaces exactly its own entries and removing takes exactly those: your own hooks on the
same events (a completion chime on `Stop`, say) survive both untouched. Running it twice is the same
as running it once. It refuses to rewrite a `settings.json` it cannot parse rather than clobber it,
and `--dry-run` says what it would do.

It also writes `~/.claude/skills/p2pmux/SKILL.md` (and `~/.cursor/skills/p2pmux/SKILL.md` from
`setup cursor`), the cookbook for `ctl agents` / `spawn --new` / `events`. Uninstall deletes that
file only when it still says `owner: p2pmux`.

Each hook pipes its payload to `p2pmux notify`, which writes one line to the pane's session and
exits. Outside a p2pmux pane it writes the same status to a record named after the agent's own
process instead, so an agent you started in any other terminal still reports; either way it fails
silently and never errors into the agent, so it is safe to leave registered everywhere. A
`SessionStart` hook that *is* in a pane prints a short additionalContext pointing at `ctl agents`;
every other hook still prints nothing, including Cursor's `sessionStart`. Restart any running
Claude Code sessions to pick the hooks up.

An entry written by a p2pmux old enough to predate the `owner` marker still counts as ours:
`doctor` reports it as wired, and `setup` replaces it rather than installing a second copy beside
it.

#### OpenCode

`p2pmux setup opencode` writes one file, `~/.config/opencode/plugin/p2pmux.js`, and uninstalling
deletes it. OpenCode has no hook list to merge into. A plugin is a file it imports, so ownership
is a line inside the file rather than a marker on an entry: a `p2pmux.js` p2pmux did not write is
refused rather than overwritten or deleted.

The plugin subscribes to the four events that say who a turn is waiting on: `tool.execute.before`
and `message.updated` report `running`, `permission.asked` reports `needs you` and names the command
it is asking about, `session.idle` reports `done`, and `session.error` reports an error. A
permission event the plugin cannot name raises nothing at all, for the same reason Claude's
placeholder notification is dropped: a row that says an agent wants *something* is a row you learn
to ignore. Restart any running opencode sessions to pick the plugin up.

#### What a hook may say

A turn that ends by asking a question reports `needs you` rather than `done`, since a green row on
a turn that is actually waiting reads as safe to ignore. A hook only ever reports for the pane it
runs in, on the machine it runs on; the node refuses a pane it does not host itself. Your prompts
and the tools being run are read to decide the status and never leave the process. A pushed state is
dropped 20 seconds after its pane returns to a shell prompt, so an agent killed mid-turn stops
asking for attention.

Dropping the inference also made the mux cheaper: the process scan no longer refreshes every
process on the machine once a second, only once every five.

## Pairing machines

Pairing associates two machines you own, once and permanently. After it, bare `p2pmux` rejoins on
either with no code typed again.

```text
On the new machine:   p2pmux pair
                      → pairing code: 4KP7Q-M2XRW
                      → Let your other machines start work here? [y/N]

On your laptop:       p2pmux pair 4KP7Q-M2XRW
                      → paired: desktop
```

Both machines need a p2pmux that shares a protocol pin. Run `p2pmux --version` on each, and use
[CHANGELOG.md](./CHANGELOG.md#compatibility) for which releases go together. The code is good for
ten minutes, and it admits exactly one machine: the window closes on the first arrival and expires
on its own, so a second machine needs a second `p2pmux pair`.

`p2pmux machines` lists the fleet and whether each part of it is answering:

```text
NAME         STATUS   ACCEPTS WORK   RUNNING
laptop       ready    no             2 agents      (this machine)
desktop      ready    —              1 agent
oldbox       asleep   —              —
```

A machine is `ready` when it is in a live session here and `asleep` when it is paired but not
answering: off, sleeping, or without a node running. `p2pmux unpair <name>` forgets one.

This machine is always in the list, so a fresh install shows a fleet of one rather than an empty
table, with the pairing nudge under it:

```text
NAME         STATUS   ACCEPTS WORK   RUNNING
laptop       ready    no             —             (this machine)

No other machines paired yet. Run `p2pmux pair` to add one.
```

`accepts work` is asked once, during pairing, and defaults to no. It means *accepts work from your
other machines*, never *from anyone with the join code*. Otherwise handing out a code would be
handing out remote code execution. It reads `—` for a machine that has never answered the question,
because the answer is given on the machine it is about and there is no channel back; printing `no`
would show a refusal nobody made.

Pairing is stored in `$XDG_CONFIG_HOME/p2pmux/pairing.toml`. It holds the shared session's ticket
and the names of the paired machines, and no keys of its own.

### When a machine will not join

In the order they actually happen:

- If `could not reach the session host` appears while both machines are up and on the network, check
  `p2pmux --version` on each. Two p2pmux on different sides of a protocol pin cannot share a
  session; a recent one says so outright, an older one reports it as a reachability failure
  because the refusal arrives in a protocol it cannot read.
- If the code was typed more than ten minutes after it was printed, or another machine used it
  first. Print a fresh one with `p2pmux pair` and type it within the window.
- If `p2pmux pair --token` says this machine is not in a fleet, a token is an invitation to a fleet
  that already exists, and a fleet begins with one human pairing two machines. Run `p2pmux pair`
  between two of yours first; use a token for the third and every one after it.
- If a machine that paired is `asleep` in `p2pmux machines`, it is paired but nothing is running
  on it. A box with somebody at it rejoins with bare `p2pmux`; one without needs the fleet agent:
  `p2pmux daemon install` on that machine, once.
- If a machine of yours keeps dragging you somewhere unexpected, your machines invite each other
  into every session they are coordinating, and a session left running on a box nobody looks at
  goes on inviting for as long as it is up. `p2pmux list` on that machine says what it is running,
  and `p2pmux kill <name>` ends it.

### Adding a machine nobody is sitting at

`p2pmux pair` is a code one human types on one machine within ten minutes. That is right for two
laptops and unusable from a provisioning script, so a VM gets a token instead, using the same command
with `--token`. It needs a fleet to invite the machine *into*, so pair two machines by hand first;
a token cannot create one.

```text
On a machine already in the fleet:   p2pmux pair --token
                                     → p2pmux pair p2pmux-enrol-v1:… --name <name>
                                     → and the cloud-init line to paste it into

On the new machine:                  p2pmux pair p2pmux-enrol-v1:… --name build-box --accept-work
                                     → enrolled as build-box
```

Printing the token twice gives the same token, so an image built from last week's paste still
works. `p2pmux pair --revoke` withdraws it; machines already in the fleet stay, and `p2pmux unpair`
is how one leaves.

`p2pmux enroll` is what `p2pmux pair --token` used to be called, and still works: those tokens live
in machine images written months before anything runs them. It is no longer in `--help`. There is
one command for adding a machine, and this is the flag that says whether a person is there to type
it.

Enrolling puts the machine in the fleet for as long as it stays up. Surviving its next reboot is a
second step, and on a box nobody logs into it is the one that matters:

```text
On the new machine:   p2pmux daemon install
                      → fleet agent installed: …
```

That writes a launchd agent or a systemd user unit which rejoins the home session at boot, so the
machine is there to be invited into sessions you start later. `p2pmux daemon status` says whether
it is installed, and `p2pmux daemon uninstall` removes it.

It is a credential, and worth being plain about: anyone holding it can put a machine in your fleet
until you revoke it. What that buys them is *membership*, which starts nothing on its own. A
machine that presents a withdrawn token can still join the session, because the ticket
inside it is a session invitation and revoking an enrolment is not revoking that; `p2pmux machines`
lists it under `IN THIS SESSION, NOT YOURS`, which is the difference the heading exists for.

### What your machines may start here

Closed by default, and opened by answering one question. `p2pmux pair` asks whether your other
machines may start work here; yes allows a login shell, everything this user account can do.
and `p2pmux work` prints what stands.

```text
p2pmux work                 # what this machine allows, and what to run to change it
p2pmux work allow           # a login shell — everything this user account can do
p2pmux work allow claude    # one named command, matched in full
p2pmux work deny claude
p2pmux work confirm         # ask here before each remote pane; --off stops asking
p2pmux work off             # refuse everything, keeping the list for later
```

Commands are matched whole, so `claude` and `claude --dangerously-skip-permissions` are separate
decisions. There is no blocklist, because a blocklist on an interactive shell is a guardrail
against accidents and not a boundary: allow a shell and you have allowed everything that user can
do, and the allowlist says so in those words rather than pretending otherwise.

Underneath there are two records, whether this machine accepts work at all and what it accepts,
and every command here writes both, because either one alone permits nothing. When a machine
refuses a terminal, the machine that asked is told the command that lifts it and where to run it:

```text
droplet refused — run `p2pmux work allow` on droplet
```

## Configuration

Set a peer-visible display name once with `p2pmux config set name pelazas`; inspect it with
`p2pmux config get name`. It is stored in `$XDG_CONFIG_HOME/p2pmux/config.toml` (or
`~/.config/p2pmux/config.toml`). `create` and `join` accept `--name <name>` to override and save
the value for that run and future sessions.

Run `p2pmux config init` to create a fully commented configuration template; it refuses to
overwrite an existing file. A key p2pmux does not know is ignored with a warning that names it and
the closest one that exists, and `p2pmux doctor` repeats it.

### Dimming

Set `dim_unfocused_panes = true` under `[ui]` to draw the panes nobody is reading at reduced
intensity, so a glance across a split finds the one you are in without reading the border colors.
It is off by default, because reduced intensity is SGR 2 and how hard that renders is your
terminal's decision rather than p2pmux's.

"Nobody is reading" is narrower than "not focused", and deliberately: the pane under the pointer,
a pane scrolled back through its own history, a pane a peer is driving, and a pane whose agent is
working or waiting on you all stay at full strength. Like the theme below, the setting is
client-local: which pane *you* are in is not a fact about the session, and no peer sees it.

### Theme

Local TUI chrome colors live under `[ui.theme]`. Every theme key is optional, and omitted keys
retain today's built-in colors; the template documents every key and its default. Colors accept
lowercase named values (`white`, `yellow`, `gray`, `dark_gray`) or case-insensitive `#RRGGBB`
values. The theme is client-local and is never synchronized over P2P; detach and reattach after
editing the file to reload it.

`NO_COLOR` in the environment does not blank this chrome. Most of what p2pmux puts on screen is
the output of the programs in your panes, which inherit the variable and answer it themselves;
overriding their answer is not p2pmux's call. Set the theme keys above to shape the chrome.

`member_colors` under `[ui.theme]` is a list of up to eight colors, one per member slot in join
order, used for the presence dots and chips. Listing fewer than eight overrides from the front and
leaves the rest at their built-in color. The first slot, the session host, defaults to a vivid
red-orange so the host is easy to pick out; the rest are cool hues on purpose, because the
remaining warm colors are reserved for the active tab, for a chord-armed pane, and for a pane whose
controller has left, so a member tinted like any of those would read as an alert.

### Notifications

A pane is marked unread, the `*` on its title and its tab, when its agent arrives at a state that
wants you: `done`, `needs you`, or `error`, reported by a hook, while you are looking somewhere
else. Focusing the pane clears the mark, and that does not re-arm it for work you have already seen.

There is no completion sound. p2pmux used to play one, driven by the output-timing inference that
could not tell a finished turn from a quiet one, so it fired mid-task; the `[ui.notifications]`
config block that tuned it is gone with it. A hook-reported completion is already unmissable in the
overlay and the unread mark, and an agent that should make a noise can do it from its own `Stop`
hook, where it knows it has actually finished.

A program that rings the terminal's bell in a pane on this machine rings the terminal you are looking
at it from, whichever pane you are in. The bell of a pane on somebody else's machine stays there.

### Updates

p2pmux checks once a day whether a newer release exists, and says so on its own line at the bottom
of the inbox, with the one command that fits how this copy was installed:

```
p2pmux 0.1.18 is out — you have 0.1.17. `brew update && brew upgrade p2pmux`
```

Click that line, or arrow onto it and press Enter, to copy the command. Paste it in a
shell that is not this session, then quit and start again so the new binary is the one
that runs. The session you are in keeps the binary it started with until you do.

`p2pmux doctor` asks the same question and answers it either way, which is the one to run when you
want to know now. Doctor prints the command as a line to type.

What it does not do is install anything. Replacing the binary you are running, under whichever
package manager put it there, is not a thing to do behind a `y/n` prompt as the session
comes up, and not a thing to do from a tab inside the process being replaced.

The check is a `HEAD` request to `github.com/pelazas/p2pmux/releases/latest`, whose redirect names
the newest tag. It runs on its own thread from the moment a client starts, so nothing waits for it;
a machine with no network simply never shows the line. The answer is cached with the time it was
fetched in `~/.config/p2pmux/update-check.json`, so ten sessions in a day make one request. Delete
that file to ask again immediately.

#### When two installs disagree

Updating one channel does not update the others, and the shell runs whichever copy comes first on
your PATH, not the one installed most recently. A Homebrew copy sitting ahead of a curl install is
the usual shape, and while it lasts, every fix that ships looks unshipped.

`p2pmux doctor` lists every `p2pmux` on your PATH, in the order the shell tries them, with the
version each one reports and a mark on the one that runs:

```
p2pmux on PATH
  /opt/homebrew/bin/p2pmux          0.1.11    <- runs as `p2pmux`
  /usr/local/bin/p2pmux             0.1.18
  /Users/you/.cargo/bin/p2pmux      unknown
```

`unknown` means that copy did not report a version, usually a build old enough to exit non-zero on
`--version`. When the copy that runs is behind one that is installed, doctor says so and names the
command that replaces *that* copy, which is not always the one that installed the newer file.

The installer says the same thing at install time: if something else on your PATH will win, it
names it before it finishes, and the install still succeeds. `P2PMUX_INSTALL_DIR` chooses where it
writes if you would rather it wrote somewhere that wins.

## Performance logging

Set `P2PMUX_PERF=1` to write optional local performance timing logs. By default they append to
`std::env::temp_dir()/p2pmux-perf.log`; set `P2PMUX_PERF_LOG` to override that path. Logging is
best-effort and remains silent if the destination cannot be opened.
