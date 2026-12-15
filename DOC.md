# General Software Architecture

## Events

Each instance of rustinput can emit and receive events, where
an event is either a mouse or keyboard event for now.

The general Architecture is shown in the following flow chart:
```mermaid
graph TD
    A[Wayland Backend] -->|WaylandEvent| D{Input}
    B[X11 Backend] -->|X11Event| D{Input}
    C[Windows Backend] -->|WindowsEvent| D{Input}
    D -->|Abstract Event| E[Emitter]
    E -->|Udp Event| F[Receiver]
    F -->|Abstract Event| G{Dispatcher}
    G -->|Wayland Event| H[Wayland Backend]
    G -->|X11 Event| I[X11 Backend]
    G -->|Windows Event| J[Windows Backend]
```

### Input
The input component is responsible for translating inputs from a given backend
to a standardized format and passing them to the event emitter.

### Emitter
The event emitter serializes events and sends them over the network
to the correct client.

### Receiver
The receiver receives events over the network and deserializes them into
the standardized event format.

### Dispatcher
The dispatcher component takes events from the event receiver and passes them
to the correct backend corresponding to the type of client.


## Requests

// TODO this currently works differently

Aside from events, requests can be sent via a simple protocol.
For this, a simple tcp server is listening on the same port as the udp
event receiver and accepts requests for connecting to a device or to
request the keymap of a device.

```mermaid
sequenceDiagram
    Alice->>+Bob: Request Connection (secret)
    Bob-->>-Alice: Ack (Keyboard Layout)
```

## Problems
The general Idea is to have a bidirectional connection by default, meaning
any connected device can not only receive events but also send events back.

This way when connecting e.g. a PC to a Laptop, either device can be used
to control the other.

It needs to be ensured, that whenever a device is controlled the controlled
device does not transmit the events back to the original sender.
Otherwise events are multiplied and either one of the instances crashes.

To keep the implementation of input backends simple this needs to be handled
on the server level.

## Device State - Active and Inactive
To solve this problem, each device can be in exactly two states:

Either events are sent or received.

This ensures that
- a) Events can never result in a feedback loop.
- b) As soon as a virtual input enters another client, rustinput will stop receiving events,
which ensures clients can only be controlled directly and not indirectly through other clients.


## Handshake and optional features

Lan Mouse up to 0.11.0 closes a connection when it receives an event type it
does not know. Newer events are therefore never sent blindly:

```mermaid
sequenceDiagram
    Connect side->>+Listen side: Ack(HANDSHAKE_PROBE)
    Note right of Listen side: old versions ignore this
    Listen side-->>-Connect side: Hello(commit), Capabilities(flags)
    Connect side->>Listen side: Hello(commit), Capabilities(flags)
```

The probe is an ordinary `Ack` with a reserved serial, which every version
ignores when it comes from the connect side. A listener that knows the probe
answers with its build and its capability flags, and only then does the connect
side send its own. A peer that never sends `Capabilities` has no optional
features.

RustInput specific event types start at `0x80` to stay clear of event types
added upstream.

## Clipboard

Clipboard synchronization is an optional feature (`CAP_CLIPBOARD`) and follows
the pointer:

- the controlling device sends its clipboard once the client acknowledged
  `Enter`,
- the controlled device sends its clipboard when control ends, that is when it
  sends or receives `Leave`.

A device only announces the capability to peers whose certificate fingerprint
it has authorized, and ignores clipboard frames from everyone else.

Contents do not fit into the fixed size events, so they travel in clipboard
frames (`0x81` to `0x84`) of up to `MAX_DATAGRAM_SIZE` bytes over the same DTLS
connection. As that connection is datagram based, a transfer is a small
reliable stream:

```mermaid
sequenceDiagram
    Sender->>Receiver: Offer(transfer, kind, size, hash)
    Receiver-->>Sender: Ack(transfer, 0)
    loop until everything is acknowledged
        Sender->>Receiver: Data(transfer, offset, bytes)
        Receiver-->>Sender: Ack(transfer, received)
    end
```

The receiver only accepts data in order and acknowledges the number of
contiguous bytes it holds. The sender keeps a window of unacknowledged data in
flight and goes back to the last acknowledged byte when the receiver repeats an
acknowledgement or stays silent. A receiver that already has the offered
content (same hash) answers with `Cancel`.
A receiver remembers the last transfer it completed per peer and answers a
repeated `Data` or `Offer` of it with `Ack(transfer, size)`, so a lost final
acknowledgement does not make the sender time out.

The local clipboard is read once per change: the thread keeps its snapshot
(files, HTML, text or image, in that order) with its hash and shortened peek
until the watcher reports a copy (without a watcher it reads every time), and
`read`, `peek` and `record` are all derived from it.

Text is sent as UTF-8, images as PNG (8 bit RGBA). The hash of an image is taken
over its pixels, so an image read back from the clipboard is recognized no
matter how it was compressed.

Formatted text (kind `Html`) goes only to peers that announced
`CAP_CLIPBOARD_HTML`, as older ones refuse a kind they do not know; the others
get its plain text. The payload is the length of the HTML (big endian u32),
the HTML and the plain text, all UTF-8. Formatted text wins over plain text
and images when the clipboard offers several, unless the HTML has no text at
all (browsers copying an image offer it as an `<img>` too); without plain
text the receiver gets the text of the HTML without its tags.

## Pointer position across devices

Like Synergy and Deskflow, the pointer keeps its relative position along the
edge it crosses: leaving the top of the left edge of one device enters the top
of the right edge of the next one. Every device treats all of its monitors as
one rectangle, so screens of different sizes map proportionally.

This is an optional feature (`CAP_CURSOR_POSITION`):

- the controlling device sends `EnterAt(position, fraction)` instead of
  `Enter(position)`, where `fraction` is where along its edge the pointer left,
  from 0.0 (top or left end of its desktop) to 1.0;
- the controlled device puts its pointer at the same fraction of its own edge,
  one pixel inside, on the first `EnterAt` of an entry (`Enter` is repeated
  until it is acknowledged);
- when the pointer leaves the controlled device through the edge, it answers
  with `LeaveAt(fraction)` instead of `Leave`, and the controlling device puts
  its pointer at that fraction of the edge it captured.

When both devices list each other as clients, the capture of the controlled
device is still active while the pointer is on the controlling one (it is how
the pointer went there). Entering it again therefore first releases that
capture and only then places the pointer: placed while it is still grabbed, the
capture would take the jump for a motion, forward it, and park the pointer
again, and releasing it afterwards would send the pointer back to where it last
left the device.

Releasing with the release bind still returns the pointer to where it left.
Placing the pointer is implemented for X11 and Windows; the other backends keep
the previous behavior.

## File channel

Copied files are an optional feature (`CAP_FILES`, which needs
`CAP_CLIPBOARD`). They do not travel over the DTLS connection of the input
channel: a large transfer would hold up mouse and keyboard, and DTLS over UDP
is not meant for bulk data. Instead every pair of devices shares a TLS 1.3
connection over TCP, on the same port number as the input channel:

- the connecting side of the input channel opens it as soon as the peer
  announced `CAP_FILES`, and reopens it when it drops;
- both sides present the certificate of the input channel. The accepting side
  only lets in authorized fingerprints, the connecting side only talks to the
  fingerprint it saw on the input channel;
- both sides send the magic `RIF1` first, then frames: a type byte, a big
  endian u32 length and the payload, which starts with the transfer id.

```mermaid
sequenceDiagram
    Sender->>Receiver: Offer(id, entries)
    Receiver-->>Sender: Accept(id) or Decline(id, reason)
    loop every file, in the order of the offer
        Sender->>Receiver: Data(id, bytes)
    end
    Receiver-->>Sender: Complete(id)
```

The entries of an offer list every file and folder with its path inside the
transfer (components separated by `/`), its size and its modification time.
Data frames carry the contents of the files in order, a chunk never spans two
files, so the receiver knows where every byte goes without further framing.
Transfers to a device run one after the other on its connection.

Either side can give up: the sender with `Cancel(id)`, the receiver with
`Abort(id)`, which the sender answers with `Cancel(id)` once it stopped
sending. The receiver then removes what it wrote.

The receiver writes a transfer into a folder of its own, refusing paths that
would leave it and adjusting names its file system does not accept. When the
transfer is complete, the clipboard points at its top level items as cut
files, so pasting moves them out of that folder and nothing is left behind:
on X11 in the GNOME format (`x-special/gnome-copied-files`, starting with
`cut`; the GTK file managers only paste that one) along with
`application/x-kde-cutselection` and `text/uri-list`, on Windows as `CF_HDROP`
with "Preferred DropEffect" set to move. The service watches the folder: once
all items are gone it reports the transfer as pasted and removes the folder.
Unpasted files go ten minutes after newer ones replaced them on the clipboard,
when the service starts, or when the user asks.

### Sending files

Files go out in two ways:

- **"Copy to RustInput"** in the menu of a file manager runs
  `rustinput send-files <paths>`, which hands them to the running service over
  its local socket (`FrontendRequest::SendFiles`). The service sends them right
  away to every connected device that takes files, once per device (two
  devices listing each other are connected twice). Explorer runs the command
  once per selected item, so what arrives within 700 ms becomes one transfer.
  The menu items are a Nemo action, a Nautilus script and a verb in
  `HKCU\Software\Classes\AllFilesystemObjects\shell`, written when the
  service starts (`file_manager_menu`).
- With `send_copied_files`, files copied in a file manager go along with the
  pointer like the rest of the clipboard. Without it (the default), crossing
  sends neither the files nor their paths as text, so the clipboard of the
  other device keeps what it has.

### What did not go or come (0.39.0)

- The scan of the copied files records what it leaves out, with a word
  for why (`rustinput_ipc::LeftOut`, `LEFT_OUT_*`): `link` (a link to a
  folder), `special` (neither a file nor a folder), `unreadable` (with the
  error). `OfferResumable` carries the list, so the receiver shows it too.
- In a resumable transfer a file that can not be sent as it was is skipped
  with `Skip(id, file, why, detail)` instead of ending the transfer: it can
  not be opened (`gone`, `unreadable`), it got shorter (`changed`), or its
  size or modification time is not that of the offer any more before its
  last chunk goes (`changed`, also when it grew). The receiver removes what
  it has of that file (the current one, or one already complete) and goes
  on with the next. Both count the bytes that will not come as done, so the
  progress still ends at the end. With an older peer a file that changed
  ends the transfer as before. Going on after a lost connection, a file that
  changed since it was copied is had from its start, which skips it.
- The receiver adds the entries whose own name it changed (`renamed`, with
  the new name in `detail`, see `safe_name`).
- `TransferInfo::left_out` carries the list to the windows; they show it
  under the transfer, and names through `visible_name`, which writes the
  characters that change the direction of the text and other control
  characters as `⟨U+202E⟩`. So does the log of the transfers.

### Large copies and free space (0.38.0)

- Before taking an offer, the receiver checks the free space of the file
  system of the received folder (`statvfs`, `GetDiskFreeSpaceExW`): the
  bytes still to come plus a margin (2 % of the file system, between
  256 MiB and 2 GiB) must be free, or the offer is declined with "not
  enough free space there: … needed, … free". A resumable transfer only
  needs what is not kept yet, and what was kept stays.
- `OfferResumable` carries `automatic`: the files went along with the
  pointer because `send_copied_files` is on, not because the user chose to
  send them. Such an offer, the first time (not `continued`), larger than
  `ask_before_receiving_mb` (`FileOptions::ask_above_mb`, MiB, 1024 by
  default, 0 never), waits for the user: the reader asks the service
  (`files::Ask`), which sends `FrontendEvent::AskTransfer` to the windows
  and answers with `FrontendRequest::AnswerTransfer`. Without a window
  connected the answer is no right away; without an answer within
  `ASK_TRANSFER_SECONDS` (120) it is declined as well. A window that
  connects meanwhile gets the open questions with `Sync`.
- Frames are read by a task of their own and handed to the reader, so that
  an offer waiting for the user does not hold up the rest of the
  connection (a `Cancel` of it, the frames of the other direction).

### Going on where it stopped (0.37.0)

With a peer that announced `CAP_FILE_RESUME` (which implies `CAP_FILES`), a
transfer is offered with `OfferResumable(id, key, entries, continued)`
instead of `Offer`. `key` is the hex of a SHA-256 of the local paths and of
the entries (paths, sizes, modification times): the same files, unchanged,
always get the same key. Older peers never see the new frames, and get
`Offer` as before.

```mermaid
sequenceDiagram
    Sender->>Receiver: OfferResumable(id, key, entries, continued)
    Receiver-->>Sender: AcceptAt(id, file, offset, tail) or Decline(id, reason)
    Sender->>Receiver: Start(id, file, offset)
    loop the rest of the files, from there
        Sender->>Receiver: Data(id, bytes)
    end
    Receiver-->>Sender: Complete(id)
```

- The receiver writes `<folder>.resume` next to the folder of the
  transfer: the fingerprint of the sender, the key and the entries. When the
  connection is lost the folder stays (a non-resumable transfer is removed
  as before). Offered the same key by the same fingerprint with the same
  entries, it finds the folder and answers where the data goes on: every
  file before `file` (counting files only) is complete, and `offset` bytes
  of that one are there, found from the sizes on disk; `tail` is the
  SHA-256 of the last bytes before `offset` (up to 4 MiB). Files after it
  that are there are removed, a longer file is had again, and so is the
  empty file created when the one before it was complete. A kept folder
  with a link where one of its folders was is not gone on with: it is
  removed and the files come again. A new transfer answers
  `AcceptAt(0, 0)`.
- The sender checks that file: unchanged (size and modification time of the
  offer) and with the same last bytes, it begins there; with different last
  bytes it begins at the start of that file; a changed file ends the
  transfer. `Start` says where it begins, and the receiver takes only the
  position it asked for or the start of that file.
- The sender does not give up a resumable transfer when its connection is
  lost: it waits (`TransferState::Interrupted`) and offers it again, with
  `continued`, on the next connection to that device, in either direction.
  The input channel usually times out too, which removes the peer, so the
  side that opened the file channel keeps its address while a resumable
  transfer with that device waits (`standby`) and connects again every
  5 seconds for 2 minutes, then every minute, without waiting for the
  pointer to cross. The receiver shows the transfer as interrupted, and the
  same entry goes on when it is offered again. The same files go to the
  same device one transfer at a time, and a device that came back without
  `CAP_FILE_RESUME` gets a plain `Offer`.
- A receiver still holding the transfer on another connection (a dead one
  it has not noticed, as after a sleep) closes that one and takes the
  offer. Offered again by itself after it had arrived (its `Complete` was
  lost), it is declined with "already received", which the sender takes
  for `Complete`; the receiver hands the files to the clipboard before it
  answers `Complete`.
- Cancelled on the receiver while interrupted (also with "Cancel all" and
  "Remove unpasted files"), what arrived is removed and an offer with
  `continued` of that key from that device is declined for the rest of the
  run; one without (the user sent the files again) is taken. Partial folders outlive restarts and are removed by the cleanup at
  startup once their `.resume` was not touched for 7 days.
- The daemon may write as SYSTEM in the folder of the user: files kept to go
  on with are opened without following links (`O_NOFOLLOW`,
  `FILE_FLAG_OPEN_REPARSE_POINT`), and a link found in their place is
  removed and had again.
- A window that connects to the service gets the list of the transfers
  with `Sync` (0.37.0), so interrupted ones show although nothing moves.

Every transfer is written to a log (`transfers.log` in
`$XDG_STATE_HOME/rustinput`, `%LOCALAPPDATA%\rustinput` or
`~/Library/Logs/rustinput`) with its files and sizes.

### Limits on what comes (0.58.0)

An authorized device sends files the user accepts; it should still not be
able to fill the disk, freeze the daemon or take more than the files. From
the security audit:

- The total of an offer is `wire::total`, a checked sum: summed without
  checking (release builds wrap), two entries of 2^63 bytes added up to 0
  and got past `no_room`. An offer whose sizes do not add up is refused as
  it is read, and so is one of more than `MAX_ENTRIES` (1,000,000) items; at
  most `MAX_LEFT_OUT` (10,000) items it says did not come are kept. The
  sending side refuses to offer more than that itself (`manifest::scan`).
- `Receiving::finish` listed the top items with a `Vec` searched for each
  entry: a million entries took hours on the only thread of the daemon. A
  set now.
- `safe_path` takes at most `MAX_DEPTH` (128) components: a file 16,000
  folders deep made `create_dir_all` nest that many calls.
- A transfer kept to go on with that a new offer puts aside is told like an
  interrupted one (`Internal::Replaced`, `put_aside`): it was dropped
  silently, its folder unseen by the user for 7 days.
- A second `Accept` while the files stream started a second stream, which
  a cancel did not stop: only an offer waiting for its answer streams.
- The TCP port takes `MAX_OPEN_FROM` (16) connections at once from an
  address and `MAX_OPEN` (128) in all, before any certificate: anyone could
  hold descriptors until the daemon had none left.
- Texts of the other side (`Decline`'s reason, `Skip`'s why) lose their
  control characters as they are read: they reached `daemon.log` and
  `transfers.log`, where a new line made a line of its own. `transfers.log`
  is for this user alone (0600, also one an older version made).
- Inside a folder sent, a link goes only to a file of that folder
  (`LEFT_OUT_LINK_OUTSIDE`): one planted in a folder (`notes ->
  ~/.ssh/id_ed25519`) sent that file with it. A link the user picked is
  sent.

### Off the thread of the input (0.68.0)

The file task runs on the thread that also forwards the input, so what it
does there must be short. `report` (every 250 ms) builds the list for the
window only when something changed (`dirty`, set by every request and
event) or while a transfer moves; the finished ones are kept built
(`history_cache`), and a data frame only moves the counters of the snapshot
a receiving connection shares (`Incoming::update_counters`). Deleting
(`cancel`, `remove_received`, `retire`) and finishing a received transfer
(`Receiving::finish`: the times of the folders) run on `spawn_blocking`,
still as the user; `retire` changes the state first and the result comes
back as `Internal::Removed`. `stream` reads each chunk with a `std::fs::File`
on `spawn_blocking` straight into the frame. `start_next` builds an offer
only when the connection has room for it (`try_reserve`), `scan` stops as
soon as it passes `MAX_ENTRIES` and keeps at most `MAX_LEFT_OUT` as it goes,
and the sets of refused and received tags keep the last 1024 (`Recent`).

## The Clipboards tab (0.34.0)

The tab shows what every computer copied, one card each (`rustinput-gtk/src/window/clipboard.rs`).
While it is shown (the stack shows `clipboards` and the window is visible) the window sends
`FrontendRequest::PeekClipboards` every 2 s, `all: true` when it starts asking; nothing is asked
otherwise. The service (`src/service/clipboard_view.rs`) asks its own clipboard and, over the TCP
port, every client (`arrangement::peek`, `Message::Peek { known }` on the RIA1 channel), at most
one question per computer at a time. `known` is the hash of what the computer held the last time:
an unchanged clipboard answers `Peeked { seen: None }`, a few bytes, and the window hears only what
changed (`FrontendEvent::Clipboard`).

What travels is short (`ClipboardPeek`, `clipboard/local.rs::peek`): the start of a text (4 KiB at
a whole character), its characters and lines, whether it is formatted; an image as its size and a
thumbnail of at most 320 pixels each way (each pixel the average of those it covers, as PNG after
the JSON message, `attachment` bytes, at most 4 MiB); the first 12 names of copied files with their
number. The hash is the one the clipboard synchronization uses (`Content::hash`, `files_key`), so
"Copy here" (`FrontendRequest::BringClipboard { hash }`, `Message::Fetch`) gets exactly what was
shown or "the clipboard changed meanwhile". Text and images come after `Message::Fetched` (at most
64 MiB, 120 s) and are written with the hash checked; files go as a file transfer to the asker
(`Fetched::Files`, the peer with its fingerprint in the clipboard task), which needs the two
computers connected. Either way the content is recorded as synced with that peer, so moving the
pointer there does not send it back.

Reading an image can take seconds (arboard gives up after 4), longer than the tab takes to ask
again. The clipboard task reads for one question at a time and answers every question that came
meanwhile with that read (`start_peek`); a question whose asker gave up (the answer waits 8 s) is
dropped before reading.

Who sees what: only authorized devices are answered (like Describe and Lock), and the asker
believes only a certificate authorized on its side, the one the client described itself with or
the first one it answered with (`clipboard_fingerprints`). `show_clipboard = false` (Preferences,
"Show this clipboard to the other computers") answers `Hidden` and refuses `Fetch`. Passwords: a
password manager adds a format of its own next to what it copies (`clipboard/secret.rs`):
`x-kde-passwordManagerHint` (KeePassXC, KDE) is looked for in the TARGETS of the owner of the X11
clipboard, `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore` and
`CanIncludeInClipboardHistory` = 0 on Windows (KeePass, 1Password, the clipboard history of
Windows). Such a text is shown as `Secret`: the hash travels, the text does not, and "Copy here"
still brings it, as the pointer would. Not recognized on Wayland and macOS yet.

### The history (0.35.0)

Every computer keeps what was copied on it while RustInput ran (`clipboard/history.rs`), the
latest first, in memory only: at most `clipboard_history` copies (30, at most 200, 0 for none)
and 64 MiB, the oldest going first; a copy over 32 MiB is not kept. The same content copied again
(same hash) moves to the top. It needs to know when something is copied (`clipboard/watch.rs`):
XFixes on X11 (`SetSelectionOwner` on CLIPBOARD, which every copy sets, also by the same
application), the sequence number of the clipboard on Windows and the change count of the
general pasteboard on macOS, looked at every 400 ms, through `clipboard-win` and the Objective-C
runtime. Not on Wayland yet (`HistoryAnswer::Unsupported`). 300 ms after a copy the clipboard
task reads it once (`LocalClipboard::record`): the content as the synchronization would send it,
and a shortened view (the start of a text up to 1 KiB, a thumbnail of 128 pixels, the names of
files). A secret of a password manager is not read at all. A copy made while reading is read
again afterwards.

It travels with the questions of the tab: `Peek` carries `history`, the version the asker knows
(0 for none), and `Peeked` the history unless it is still that version
(`HistoryAnswer::Unchanged`), its thumbnails after the one of the current content, their sizes in
`attachments` (at most 8 MiB together). Both fields are `#[serde(default)]`: 0.34.0 asks without
them and ignores them in the answer, and an answer without `history` tells the asker that the
other computer is older (`ClipboardHistory::Older`). `Fetch` takes a hash of the history as well
as the current one, so "Copy here" on an older copy works without anything new on the wire. On
this computer `BringClipboard { handle: None }` puts a copy of its history back on its
clipboard (`ClipboardMsg::Restore`); copied files are not put back, as that would offer them to
be moved (they are copied again in the file manager). `ClearClipboardHistory` forgets it, and
`SetClipboardHistory` switches it on or off (Preferences, "Keep a history of the copies").

The window shows the history of each card under what it holds now, without that one, 5 copies
until "Show all"; `clipboard-history.sh` (end to end) checks the order, bringing an old copy,
putting one back here, a copy again moving up, a password not kept, the thumbnail of an image,
clearing and switching off.

The window grew to 1200 pixels wide by default, so the five tabs fit with their names in every
language. `clipboard-view.sh` (end to end) checks text, image, a password (with `clip_owner.py`
as the password manager), files and switching it off; `clipboard-shot.sh` takes pictures of it.

## Finding the computers on the network (0.40.0)

`src/discovery.rs`, only while `discovery` is on (off by default: it tells
the network the name of the computer). JSON datagrams on UDP port 4241
(`RUSTINPUT_DISCOVERY_PORT` for tests):
`{"magic":"RID1","kind":…,"name","fingerprint","port","version","os"}`.

- `announce` to the broadcast address when it starts, every minute and when
  the port changes; `query` to the broadcast address every 5 seconds while a
  window shows the Computers tab (`FrontendRequest::Discover`), answered with
  `answer` to the sender alone; `bye` when switched off or closing.
- Two sockets: one bound to port 4241 with `SO_REUSEADDR`, shared with other
  programs on the computer, for the broadcasts, and one of its own on any
  port, which sends and gets the answers to its questions (with the port
  shared, an answer to it could go to another program).
- Names are cut at 64 characters without control characters; messages of
  other programs and of itself are ignored; a computer not heard of for
  3 minutes is forgotten. The service marks each one as authorized (its
  fingerprint is) and added (a connection has its address or name) and sends
  the list with `FrontendEvent::Discovered`.
- `FrontendRequest::AddDiscovered` adds a connection with its name, address
  and port, switched off like one added by hand. The fingerprint a computer
  claims is never authorized by this: anyone on the network can send these
  datagrams. The code of the pairing does.

## Pairing

Two devices can authorize each other from the controlling one (see
`src/pairing.rs`). When a device refuses an input connection from an unknown
certificate, it makes a six digit code for that fingerprint and shows it with
the authorization request. The user enters it on the device that tried to
connect, which then opens a TLS connection to the TCP port of the other one
(the port of the file channel) and starts with the magic `RIP1` instead of
`RIF1`. The accepting side takes any client certificate in TLS and decides
afterwards: file channels only for authorized fingerprints, pairing for
anyone, which needs the code.

Messages are length prefixed (big endian u32) JSON:

```mermaid
sequenceDiagram
    Connecting->>Accepting: Request(name, SPAKE2 message A)
    Accepting-->>Connecting: Challenge(name, SPAKE2 message B, proof B) or Refused(reason)
    Connecting->>Accepting: Confirm(proof A)
    Accepting-->>Connecting: Accepted or Refused("wrong code")
```

Both sides run SPAKE2 (Ed25519 group) with the code as password, the
fingerprint of the connecting side as identity A and that of the accepting
side as identity B, each taken from the certificate seen in TLS. The proofs
are SHA-256 over a label for the side and the derived key. A device in between
sees other certificates on each side, so the identities and thus the keys
differ and the proofs fail. A code allows three tries, counted when the
challenge goes out, and lasts ten minutes; a used up code is replaced and the
new one shown. On success both devices add each other to
`authorized_fingerprints`, named with the name the other one sent (its host
name, without control characters, at most 64 characters).

### The rest of the group (0.41.0)

After a pairing succeeds, each side tells the clients it has authorized
about the other one with `Message::Introduce { name, fingerprint }` on the
arrangement channel (a client that did not describe itself yet is asked
`Describe` first, so its fingerprint is known and checked), and the side
that started the pairing also tells the new device about every other
fingerprint it has authorized. The receiving side takes an introduction
only from an authorized device, ignores what it already authorizes (or
was told no about in this run), and asks the windows with
`FrontendEvent::Introduction { by, name, fingerprint }`, answered with
`FrontendRequest::AnswerIntroduction`. Open questions are sent again to a
window that connects. Names from other devices go through `plain_text`
(no control characters nor those that turn the text around, at most 64
characters, cut between characters), as in pairing, discovery and the
descriptions.

## Keyboard shortcuts (0.42.0)

`src/hotkeys.rs` is a state machine fed with key presses and releases
(`hotkeys::Key`: AltGr, the right Shift, digits, the arrows, the rest; the
left Ctrl never counts, as Windows sends it with AltGr). A shortcut fires
when every key of it is up and nothing else was pressed since the first
went down; the right Shift alone fires on its release when it was held 3 s
(home) or tapped twice within 400 ms (next).

- With the pointer on this device, the thread of the radial menu feeds it
  (X11: XI2 raw events, the keycode minus 8 is the evdev code; Windows: the
  low level hook, by virtual key) and sends `radial::Action::Hotkey`. It
  runs when the wheel or the shortcuts are on (`radial_menu`, `hotkeys`);
  with the wheel off only the shortcuts are watched.
- With the pointer on another device, the capture feeds it with the keys it
  forwards (every system), and sends `ICaptureEvent::Hotkey`. The keys still
  go to the other device.
- The service turns a shortcut into a target: the n-th active client by
  handle, this device (`Capture::release`), or the next or previous one in
  [this device, clients…]. `CaptureRequest::Switch` enters a client also
  from another one (it releases that one first). Nothing moves while
  paused.

## Hiding the tray icon (0.62.0)

`tray_icon` (on by default) is kept by the service like `theme`: `FrontendRequest::SetTrayIcon` writes it and
answers every window with `FrontendEvent::TrayIcon` (also in `Sync` and when the file is edited by hand). The
frontend takes the value at start too (`rustinput_gtk::run`), so no icon flashes. `Tray::set_enabled` drops the
platform handle (ksni on Linux, the tray thread on Windows), which removes the icon at once, or spawns it again and
`refresh` gives it the paused, update, transfer and computer state the `Tray` keeps. Nothing else stops: the
service, the clipboard and the capture go on.

With the icon off, closing the window only hides it (`Tray::hides_on_close`); the application is held, so no
window does not end it. With the icon on and no system tray on the desktop, closing still quits. The option is not
shown on macOS, whose menu bar item stays.

To get the window back, start RustInput again. On Linux GApplication has the second launch activate the first one
over D-Bus, and `build_ui` presents the window it has. On Windows that depends on a D-Bus the install may not have,
so `windows_frontend` takes the named mutex `Local\io.github.felipemarques.RustInput.frontend`; a second launch that
does not get it sends `FrontendRequest::ShowWindow` to the service, which becomes `FrontendEvent::ShowWindow` for the
running window (as the radial menu does), and exits. A restart after an update gives the mutex up first.

## Where the windows open (0.65.0)

GTK4 cannot place a window, so the window manager does, and Muffin (Cinnamon) puts a window shown again (the main
window from the tray, the transfers window that only hides on close) exactly at the corner of its monitor, with the
title bar under the panel of a lower monitor. On X11 `placement::center_when_shown` therefore centers the windows
RustInput builds (main, transfers, introduction, ask transfer, authorization) each time they are mapped, on the
monitor with the mouse pointer. In the `map` handler, which runs after GDK queued the map request, it reads the real
size with `XGetGeometry` (the surface still says 1x1 at the first map), picks the monitor of the pointer from
`XQueryPointer` (the monitor of the surface when the pointer is on none), sets `PPosition | USPosition` in the
normal hints so the window manager does not place the window again, and calls `XMoveWindow`, all on the Xlib
connection of GDK: from another connection, or from `notify::mapped`, the move raced with the placement of the
window manager and lost. Windows with a parent, maximized or fullscreen ones, Wayland and macOS are left to the
system.

At the first map the X window may still be 1x1 (0.65.1): GDK's resize goes through the window manager, which had not
applied it 2 times in 5 under Muffin, and centering 1x1 left the window toward the bottom right. Then the centering
waits for the first `layout` of the surface (about 90 ms later, before the first frame) and runs once with the real
size.

On Windows (0.66.0) GDK places the window itself, each time it is shown: at the spot Windows gave it when it was
created (`CW_USEDEFAULT`, near the top left corner of the main monitor), only kept inside the work area; it centers
only windows with a parent, over it. There the `map` handler runs after `gdk_win32_toplevel_present` has resized the
window and shown it, so the size is already right: it takes the HWND with `gdk_win32_surface_get_handle` (declared
by hand: GDK is in the GTK library, and the `gdk4-win32` crate would need a `gtk4-win32.pc` the cross-checks from
Linux do not have), the monitor of `GetCursorPos`, its work area (without the taskbar) from `GetMonitorInfoW`, and
moves the window with `SetWindowPos`. On a monitor with another scale GTK may resize the window right away, during the
move (then it is centered again with the new size), or at its next frame: when the monitor changed, a `layout` with
another size in the next second centers it once more.

## The window and the service (0.69.0)

`main` starts the service (or finds it running, or the Windows service starts it) before `rustinput_gtk::run`,
so the window no longer spawns a daemon of its own: that one raced the one `main` had just started, and its
`Child`, dropped, stayed a zombie. `build_ui` tries the socket once and otherwise waits on a thread
(`connect_timeout`, 10 s) with the application held, so the main loop never blocks; when the service does not come,
it logs why and quits, instead of an invisible process holding the application id while every new launch handed
over to it. The reader thread (`pump_events`) skips an event that does not parse (a newer service, right after an
update) and stops only at the end of the connection or an I/O error; then, and on a broken pipe when writing, the
window quits the normal way (`app.quit()`), so `main` stops the service: it waits 5 s for it after the `SIGINT`
(`wait_or_kill`) and kills it then.

While the window is hidden or minimized (`Window::in_sight`) the per-second link statistics only go into their
history, the Clipboards tab and Discovery do not poll, and the transfers window keeps the last list to show when it
is mapped again. The clipboard history keeps 64 decoded images by hash and rebuilds its rows only when the items or
the search changed; the arrangement keeps its layout and the computers the pointer cannot reach until the model
changes, and rebuilds its link rows only when the selection or the links changed (a change of "The whole edge" alone
updates the row in place, so the switch being clicked stays). The tray sends a new menu only when its summary
changed.

## Scrolling, releases and the configuration file (0.71.0)

Scrolling into X11 (`input-emulation/src/x11.rs`) keeps a remainder per axis (`ScrollAccumulator`): an
`AxisDiscrete120` adds its value and gives one button 4/5 (6/7) click per 120 it holds, keeping the rest and
dropping it when the direction changes; an `Axis` is in pixels, 15 to a click (`value * 8`, as wlroots, the macOS
and the layer-shell captures send them). Before, any value was one click: a Windows precision touchpad (15 or 30
at a time) scrolled 4 to 8 times too far, a fast wheel (240 and more) too little. The Windows emulation reads
`Axis` the same way (it took the pixels as wheel units, 1/8 of a click), injects what is queued with one
`SendInput` (consecutive relative moves added up, a warp first sending what came before it) and, after Windows
refused the input (the secure desktop), drops what comes for 250 ms before trying again. The Windows capture
never drops a release: when the channel is full, key and button releases wait in a queue of their own (256)
sent first at the next event or tick of the watchdog, while motion and presses may still be dropped.

On X11 the capture selects `XI_RawMotion` only while a zone exists and the pointer is not grabbed
(`update_raw_motion`), waits 100 ms after a grab another client refused (`GRAB_BACKOFF`) instead of asking at
every motion, and asks XKB for the state of the modifiers only for a modifier or lock key (from
`get_modifier_mapping`, again at `MappingNotify`) and at `begin`. `config.toml` is written to `config.toml.new` and
renamed over the file (through a link to the file it points to, its permissions kept); `changed` waits 150 ms
for a write to finish, ignores an empty file and also takes a rename (an editor that saves that way).

## status, go and home (0.46.0)

`rustinput status`, `go` and `home` (`rustinput-cli`) connect to the service
like a window: a new connection gets everything with `Sync`, which ends
with `FrontendEvent::PointerAt`, so they read up to it. `go` numbers the
active clients by handle, as the keyboard shortcuts do, or takes the first
whose name is the one given (else starts with it), and sends
`FrontendRequest::GoTo`. `status --waybar` stays connected and writes a line
of JSON at every change (`text`, `tooltip`, `class`, `alt`), and while the
service does not run one with the class `off` every 5 seconds until it does.
These commands, `send-files` and `cli` do not watch the configuration file.

## Searching the copies (0.45.0)

The search above the cards of the Clipboards tab only filters what the
window has: each card shows the copies of its history whose text start (up
to 1024 characters, `CLIPBOARD_HISTORY_TEXT`) or file names have the words,
without regard to case, all of them while searching. Nothing is asked of the
service for it.

## The clipboard only when asked (0.44.0)

`clipboard_along` (on by default) decides whether this computer sends its
clipboard by itself at the three moments it does: when the pointer goes to a
client (`ClientAcknowledged`), when the pointer leaves this device while it is
controlled (`Leave`), and when it goes back to the device controlling this
one (`CaptureBegin` of an incoming connection). Off, it only goes when asked:
`Hotkey::Clipboard` (AltGr + right Shift + C) pushes it to the client the
pointer is on, and with the pointer here brings the clipboard of the client
it was on last (`came_from`): `Peek` for its hash, then `Fetch`, as the
Clipboards tab does. Each device decides for what it sends.

## The tray icon and where the pointer is (0.43.0)

The window keeps the active clients (`Window::active_computers`) and where
the pointer is (`FrontendEvent::PointerAt`) and hands them to the tray:
the menu lists this computer and the active clients as check items, and
picking one sends `FrontendRequest::GoTo(Option<ClientHandle>)`, which the
service carries out like a keyboard shortcut (`Capture::switch`, or
`Capture::release` for this computer). While the pointer is on a client
the icon has a blue sign with an arrow at the bottom right (where the pause
sign goes; paused, the pointer is always here) and the tooltip names the
client.

## Radial menu

Holding Ctrl and the left Alt alone for 250 ms shows a wheel of actions (see
`src/radial`). It is local to each device, nothing of it goes over the
network: the device the pointer is on shows it, because the keys go there.

- The keys are watched without taking them from applications: raw XInput 2
  events on X11, a low level keyboard hook that passes everything on on
  Windows. Another key pressed with Ctrl+Alt (a shortcut) keeps the wheel from
  opening, or closes it. Windows reports AltGr as Ctrl plus the right Alt,
  which does not count.
- A device whose capture is active (the pointer is on another device) does
  not show it: that device gets the keys and shows its own.
- The wheel is an override-redirect window with an alpha channel on X11 (cut
  round with the shape extension when no compositor runs) and a layered
  window on Windows, drawn with tiny-skia and ab_glyph in a font of the system.
  The pointer is confined to it (a pointer grab, `ClipCursor`) and goes back
  to where it was when it closes.
- "Go to" asks the capture to start for that client as if the pointer crossed
  its edge at its current height (`Capture::enter`, X11 and Windows).
  "Keep the pointer here" makes the capture release every capture right away,
  except one asked for with "Go to".
- "Pause RustInput" pauses (see Pausing); while paused the wheel has only
  "Resume RustInput" and "Open RustInput".
- "Lock <name>" (one for each client, like "Go to") and "Lock all
  computers" lock screens (see Locking the screens). "Turn auto-send on/off"
  left the wheel in 0.30.0: it is in the tray menu and in Preferences.
- The slices keep their order, so that pointing becomes a habit: the
  clients to go to, the clipboard, the files, keeping the pointer, pausing,
  the clients to lock, locking all, the transfers, the clipboards (0.36.0:
  the window on its Clipboards tab, `FrontendEvent::ShowClipboardsTab`), the
  window. Beyond eight
  slices the wheel grows (up to half as large again, `draw::size`), so each
  label keeps its room.

## Locking the screens

`src/lock.rs` locks the screen of this device: `LockWorkStation` on Windows
(the daemon runs in the session at the screen), `SACLockScreenImmediate` of
the login framework on macOS (else `pmset displaysleepnow`), and on Linux
and the BSDs the screen locker of `XDG_CURRENT_DESKTOP` (Cinnamon, MATE,
XFCE, LXQt), then `loginctl lock-session`, then `xdg-screensaver lock`, each
given 5 s. `loginctl` succeeds even when nothing follows it, so it comes after
the lockers of the desktops that do not.

"Lock <name>" sends `Lock` to that client over the arrangement channel (see
Arrangement); "Lock all computers" sends it to every active client and locks
this device. A device asked to lock releases its capture first (a screen
locker can not take a mouse grabbed by RustInput, nor while the wheel holds
it, hence `LOCK_DELAY`, 300 ms), locks, and only then answers
`Locked { error }`. Errors come back to the window as
`FrontendEvent::ScreenNotLocked`. A paused device still locks: pausing keeps
the mouse and keyboard, locking only protects.

Windows refuses the input of RustInput on its lock screen (another desktop,
which the daemon does not reach yet). `lock::screen_locked` reads it from
`WTSQuerySessionInformationW(WTSSessionInfoEx)`: while it shows, the listen
side answers `Enter` with `Leave` (the other device keeps its pointer), and
every 500 ms of input it looks whether a device controlling this one should
get its pointer back (`Leave`), rather than lose it on a screen that takes
no input. Elsewhere the screen locker takes the emulated input like any
other, which unlocks it from the other keyboard.

`e2e-tests/lock.sh` checks it with two instances that have each other as
clients and stand-ins for the screen lockers (`e2e-tests/lib.sh`, so no test
locks the real screen): locking B from A, locking both, locking A from the
wheel of B while A controls B (A brings its pointer back first), a paused B
still locking, and the reason given when no locker works.

## Pausing

`FrontendRequest::SetPaused` (the tray icon, the window, the radial menu)
pauses RustInput on this device, kept as `paused = true` in `config.toml` and
told to the windows with `FrontendEvent::Paused`:

- The capture (`Capture::pause`) releases a client being controlled and
  releases every capture right away, also one asked for with "Go to": the
  mouse and keyboard stay here.
- The listen side (`Emulation::pause`) lets go of the devices controlling
  this one (their pressed keys are released here, and they get `Leave`),
  answers `Enter` with `Leave`, drops input, and answers `Ping` with
  `Pong(false)`, followed by `Paused(true)` (0x88) for peers with
  `CAP_PAUSE`. A `Pong(true)` ends the pause for the peer.

The connect side keeps it in the client state (`ClientState::paused`, also
in the arrangement view), which the window shows; the service tells the
window once a second about clients whose answering or pausing changed. A
client that is connected but takes no input (`Pong(false)`: paused there, or
without input emulation) is a wall: the capture releases at once instead of
sending `Enter` and coming back. Older peers get `Pong(false)` only, which
they already treated so.

`e2e-tests/pause.sh` checks it with two instances: paused, A does not cross
and keeps the pause in its configuration; resumed, it crosses again; B
paused is seen by A as paused and is a wall; pausing B while A controls it,
and pausing A while it controls B, gives the pointer back to A.

## Switched off in the list

The switch of a computer in the list of connections works both ways (since
0.53.0; before, it only kept the mouse and keyboard of this computer from
going there, and any authorized computer could still control this one):
switched off, that computer neither controls this one nor is controlled by
it, does not fill its clipboard, and does not get its sound. It stays
authorized: switched on again, it works at once.

The service works out which computers of the list are switched off
(`Service::compute_switched_off`) whenever a client changes, describes itself
or the arrangement changes, and hands them to the listen side
(`Emulation::switched_off`, a `listen::SwitchedOff`): their certificates,
from the description of the client or its computer in the arrangement, and
their addresses, for a client whose certificate is not known (and a new
certificate of that computer). A computer switched on keeps its certificate
out of it, also when it connects from the address of one switched off. The
listen side then:

- lets go of a computer switched off that controls this one (its pressed
  keys are released here, it gets `Leave`, and its way back through the
  edge is removed);
- answers its `Enter` with `Leave` and drops its input;
- drops its clipboard frames (it copies just before crossing, before it
  knows it will not enter), and sends the clipboard of this one back only to
  a computer that was let in;
- answers its `Ping` with `Pong(false)`, followed by `SwitchedOff(true)`
  (0x89) for peers with `CAP_SWITCHED_OFF`. A `Pong(true)` ends it.

The other computer keeps it in its client state
(`ClientState::switched_off`, also in the arrangement view): its window
says "That computer switched this one off" and the edge is a wall, like for
a paused one. Older peers get `Pong(false)` only, which they already treat
so. A computer listening for the sound of one that has it switched off is
refused ("it has this computer switched off in its list"), and the sound
stops going to a listening computer as it is switched off.

`e2e-tests/switched-off.sh` checks it with two instances that have each
other in their lists: B switching A off while A controls it lets go of A;
A then does not cross, sees that B switched it off and has a wall; a new A
crossing at once is refused, its clipboard too; B knowing the certificate
of A still refuses it; switched on again, A crosses and its clipboard
arrives; switching off just before A crosses keeps the clipboard of B.

On the channel of the arrangement too (0.57.0). Up to 0.56.0 only the sound
there was refused: a computer switched off sent one `Arrange` placing
itself next to this one, `apply_layout` found its client and `place_client`
switched it back on, so it controlled this one again; it could also look at
the clipboard and its history (`Peek`, `Fetch`), lock the screen or show the
numbers of the monitors. `Identify`, `Lock` and `Peek` now carry the
certificate of the asker, like the others, and `handle_arrangement_event`
refuses every request whose asker `switched_off.refuses` (`asker`, `refuse`:
a lock or a fetch gets the reason, a look gets a hidden clipboard), and an
introduction from a certificate switched off. `Describe` is still answered
(this computer describes the one it switched off, too), and a computer may
always stop listening. An arrangement sent by a third computer still places
and switches on the clients next to this one: that is the user arranging
from another window. `switched-off.sh` checks that A, switched off, sending
an arrangement that puts it next to B is refused, not applied, and does not
switch it on, and that its look at the clipboard of B shows nothing.

### Taking an authorization back (0.57.0)

The certificate was checked once, as a connection opened. A device the user
removed (`RemoveAuthorizedKey`, often because it is not trusted any more)
kept its connections: it went on entering, typing, sending and taking
clipboards, and its file channel went on taking files. Now the map of
authorized keys is looked at again while a connection lasts:

- the DTLS listener (`listen::read_loop`, through `Admission`) at every
  datagram: the connection is closed, and the emulation lets go of the keys
  it held when it stops answering (1 s);
- the connecting side (`connect::ping_pong`) before every ping, twice a
  second: no input goes on to a device no longer authorized, and the next
  connection to it is refused as for any stranger;
- the file channel (`files::read_loop`) at every frame: a transfer under way
  stops there;
- the sound sent to it stops at once (`remove_authorized_key`).

`e2e-tests/revoke.sh` checks both sides: B removing A while A controls it
closes the connection and its mouse no longer moves B, A cannot cross again
and its files do not arrive; removed in the middle of a large transfer (over
`net_proxy.py` at 40 MB/s), the file channel closes and the file stops
there; A removing B closes its connection and nothing more goes to B.

## Latency and network usage

Every connection of the input channel, made or accepted, is wrapped in a
`MeteredConn` (`src/netstats.rs`) that counts the bytes of the datagrams it
sends and receives, plus 65 bytes each for the DTLS record (header, nonce and
tag of AES-GCM), the UDP and the IPv4 header.

The latency needs nothing new on the wire. The connect side already sends a
`Ping` every 500 ms to notice a dead connection (`connect::ping_pong`), and
every version answers with a `Pong`. The meter notes when a ping leaves and
times the next pong against it; a ping still waiting when the next one leaves
counts as lost. Pings carry no serial, so a pong more than 500 ms late would
be timed against the following ping: fine on a local network, where a round
trip takes a millisecond or two. The listen side answers pings and sends none,
so it measures traffic only.

Once a second the service adds up the meters per address of the other device
(the connection each way between two devices that have each other as a
client) and sends `FrontendEvent::LinkStats` to the frontends: per device the
client handle (`None` for a device that is not a client here), the average
round trip time of the pings answered in that second, the lost pings, the bytes
per second each way and the totals since the connections were made. The
window keeps the last 60 reports of each client for its charts. The file
channel is not counted: its transfers have their own progress.

Events to the frontends are queued per frontend and written by a task of its
own (`rustinput-ipc/src/listen.rs`), so a frontend that stops reading never
holds up the service; one with 1024 events waiting is disconnected.

## The arrangement of the computers

An arrangement (`rustinput_ipc::layout::Layout`) places every computer like a
monitor in the display settings of a desktop: the top left corner of its
desktop and its size in pixels, with its monitors, its system and how to reach
it (name, addresses, port). A computer is known by the fingerprint of its
certificate (or, until it described itself, by a stand-in on the computer that
arranged it). `Layout::neighbors` derives what each computer needs from it:
for every computer touching it (edges within 2 pixels and sharing more than a
point), the edge it is at and an `EdgeLink` (`input_event::edge`): the part of
the edge of this computer that leads there (`own`, a `Span` of fractions of
the edge) and the part of the edge of the other one it arrives on (`peer`). A
pair listed in `whole_edges` meets over both whole edges, the place along them
in proportion, as without an arrangement, unless one of the two edges is
shared with a third computer.

### At the edges

Each client has its `EdgeLink` (`config.toml`: `edge` and `peer_edge`, the
whole edges when missing). The capture keeps to the spans: X11 and Windows do
not begin a capture outside of them (the edge is a wall there); other backends
begin and the capture is released at once (`CaptureEvent::Outside`). Where
several clients share an edge, `InputCapture` gives the capture to the one
whose span the pointer crossed, to all of them where spans overlap (the old
behavior with whole edges), or to the one asked for (`enter_client`). Clients
on the same edge stay active together when their spans do not overlap.

Fractions on the wire are along the edge of the computer they arrive at, as
before: the controlling computer maps where the pointer left it onto the part
of the edge of the other one (`EnterAt`, `EdgeLink::to_peer`) and maps back
what it gets (`LeaveAt`, `EdgeLink::to_own`). The controlled computer must
also know which part of its edge leads back, or the pointer would go back
anywhere along it: `EnterSpan` (0x87, after the capability `CAP_EDGE_SPAN`)
is `EnterAt` with that part (`lo`, `hi` as `f32`, 18 bytes, within
`MAX_EVENT_SIZE`). The controlled computer gives its incoming capture that
span. A peer without the capability gets `EnterAt` and keeps whole edges on
its side.

### Keeping it the same everywhere

`src/arrangement.rs` runs on the TCP port of the file channel, in TLS, like
pairing, starting with the magic `RIA1`, one question per connection, and
answers authorized computers only:

- `Describe`: the name, the system and the monitors of the computer
  (`input_capture::desktop::monitors`, RandR on X11, the display settings on
  Windows, CoreGraphics on macOS) and the revision of its arrangement. The
  window asks every client when it opens, to draw each at its size.
- `Arrange { layout, you }`: take this arrangement, in which you are `you`.
- `Identify` (0.28.0): show the numbers of your monitors. An older RustInput
  does not know the message and closes the connection, which the asking
  computer reports as "older RustInput".
- `Lock` (0.30.0): lock your screen, answered `Locked { error }` once it did
  or could not (see Locking the screens); an older RustInput closes the
  connection, as for `Identify`.

Applying an arrangement in the window (`FrontendRequest::Arrange`) gives it
the next revision, applies it here and sends it to every other computer of
it, pinning the certificate when its id is a fingerprint. Applying it
(`Service::apply_layout`) finds each other computer among the clients (by the
fingerprint it described itself with, the stand-in, its name, its addresses,
or the address the arrangement came from), creates a client for one it did
not know (with the addresses it came with, or where the arrangement came
from), puts each neighbor at its edge with its link and switches it on, and
switches off a client of the arrangement that touches nothing. An arrangement
older than the one kept is ignored. It is kept in `config.toml` (`[layout]`).

The window shows the arrangement as the service sends it
(`FrontendEvent::Arrangement`, again as the clients describe themselves),
proposes one from the connections as they are when there is none (whole edges,
nothing changes until it is applied), and keeps what the user moved and did not
apply when the view comes again. `FrontendEvent::PointerAt` tells which
computer the keyboard and mouse of this one are on.

Over a computer the pointer is a hand, while dragging it is the closed hand
("grab", "grabbing"); on Windows the hand ("pointer") and the arrows to move
("move"), because GTK on Windows has no "grab" and makes a cursor without an
image for a name it does not know, so the pointer disappeared over the
arrangement (0.27.0) and a fallback cursor is never used.

### Numbers of the monitors

`rustinput_ipc::layout::monitor_numbers` numbers the monitors of a computer
as text is read: sorted by the middle of their height, a monitor joins the
row of the one before when the middle of either is within the height of the
other, rows from the top and monitors from the left within a row. The order
depends only on where they are, so the window (which numbers the monitors a
computer described) and the computer itself (which numbers its own monitors,
read again) agree. "Identify monitors" (`FrontendRequest::IdentifyMonitors`)
shows the numbers here (`src/identify/`) and sends `Identify` to every client;
a client that does not show them comes back to the window as
`FrontendEvent::MonitorsNotIdentified`. Each number is a card in the middle
of its monitor, drawn with tiny-skia and the fonts of the radial menu, for
four seconds: on X11 an override-redirect window with a 32 bit visual (its
corners cut with the shape extension when no compositor blends it), drawn
again on `Expose`; on Windows a layered window, topmost and never activated,
in physical pixels (per monitor DPI awareness on its thread), the positions
coming from the display settings like the capture. A click hides them. On
other systems the request only logs that it is not available.

`e2e-tests/identify.sh` checks it with A as two stacked monitors (RandR
monitors made with `xrandr --setmonitor` in Xephyr) and B: the cards show on
both monitors of A and on B, go after four seconds, and B shows nothing once
it no longer authorizes A, which A reports.

`e2e-tests/arrangement.sh` (outside the repository, see its `LEIA-ME.md`)
checks it with two instances: the arrangement goes from A to B, B creates its
client for A, the upper half of the edge of A is a wall, the lower half leads
to B at the same height in the arrangement, and back from B only through its
part of the edge.

## Languages

The texts are written in English in the code and translated through
`rustinput-i18n`, which the service and the GTK frontend share:

- In Rust, `tr("…")` gives a text in the current language and `trf("…", &[("name", &value)])`
  one with values: a value is a name in braces in the text (`"Arrangement sent to {name}"`),
  so a translation can put it wherever the language needs it. `trn(one, other, n, …)` gives
  the form for a number (`{count}`): two forms in English, one in Chinese and Japanese, three
  in Russian, six in Arabic, as the `Plural-Forms` of gettext. `mark("…")` only marks a text
  whose translations are looked up in every language (the Nemo action).
- In the `.ui` files, the elements with `translatable="yes"`.

The translations are gettext PO files, `rustinput-i18n/po/<language>.po`, with the template
`rustinput.pot`. Nothing of gettext runs: the build script of `rustinput-i18n` reads the PO
files (`src/po.rs`) and compiles one sorted table per language into the program, looked up by
binary search. The build script of the GTK frontend puts the translations into the `.ui`
files and compiles one resource bundle of windows per language; the frontend registers the
one of its language before the first window is made, so the composite templates come out
translated. A single executable therefore has every language and needs no files beside it,
on Windows and in the binary for Linux alike.

`cargo run -p rustinput-i18n --example update-po` extracts the texts from the code
(`src/extract.rs`: the calls above with a string literal, the translatable elements outside
comments), writes the template, and keeps in each PO file the translations of the texts still
used, adding new texts untranslated. The tests of `rustinput-i18n` fail while the template
does not match the code, or a language lacks a text, has it fuzzy, misses forms for numbers
or has other names in braces than the English text.

The language is `language` in `config.toml`, else the first of the languages the system
prefers that RustInput speaks (`sys-locale`, and `LANGUAGE` on Linux): any Portuguese is
Brazilian Portuguese, any Chinese simplified Chinese, the rest English. The frontend takes it
when it starts and RustInput starts again (`app.restart`, `exec` on Linux and macOS) to show
another one; the service takes a new one at once, for the radial menu and the item of
Explorer. In Arabic GTK lays the windows out from right to left; the arrangement draws the
computers where they are and only mirrors the inside of each box.

The radial menu draws its labels itself. Its fonts follow the language (fontconfig with
`:lang=`, or the fonts of Windows for Chinese and Japanese), with a second one for what the
first lacks, read with ab_glyph only for the glyphs drawn: a font with all of Chinese costs
no time and no memory at start. Arabic is joined (`ar-reshaper`) and put in the order it is
drawn (`unicode-bidi`) before its glyphs are placed one after the other.

## Looking for new versions

The service asks only when `check_updates = true`, which the window sets when the user
answers its question (or the switch of the preferences): `src/update.rs` sends one HEAD
request for `https://github.com/felipemarques/rust-input/releases/latest` over TLS with the
certificates of the system (`rustls-native-certs`) and reads the version from the redirect
to `/releases/tag/vX.Y.Z`. No API, no JSON, no limit of requests. First 2 minutes after the
start (the network may come up after RustInput at login), then every 12 hours, every hour
after a failure, and at once for **Check now**. `FrontendEvent::Updates` tells the windows:
whether to ask, asking, the latest version, whether it is newer, the error. A newer one shows
in a line under the header bar (until "Later", for that version) and in the tray menu.
**Update now** on Windows starts `update-rustinput.ps1` from the folder of `rustinput.exe`
(the installer puts it there), which asks for administrator rights and installs; elsewhere
**Download** opens the page of the release.

### The shared sound (0.52.0)

`src/sound/`. `control.rs` keeps what the service decides: while
`sound_listen`, every 5 s (`OFFER_PERIOD`) each client switched on gets
`Message::Sound { port, stream, key }` on the channel of the arrangement
(`arrangement::sound`, with the fingerprint expected: a client not yet
described is described first, and one not authorized here gets nothing).
The answer is `SoundOn`, or `Refused` with why (sending off there, it
listens itself, it sends to another one, recording failed in the last 60 s).
A sending computer (`ArrangementEvent::Sound`) starts a `Sender` towards the
IP of that connection and `port`, retargets it at each new offer, and drops
it after 16 s without one (`OFFER_LIFETIME`) or on `SoundStop`.

The threads are outside tokio: `Sender` reads 5 ms (240 frames, 48 kHz,
stereo, s16le) from the backend and sends `wire` datagrams (`RIS1`, stream,
number; ChaCha20-Poly1305 of ring with the stream and the number as nonce,
the head as associated data). `Listener` binds UDP `sound_port` (IPv6 with
IPv4 mapped), opens the datagrams of the streams it handed out and pushes
them into a `jitter::Jitter` each; its playing thread pops one turn of
every stream, mixes with the volumes and writes to the backend, whose
blocking write paces the turns, and lets the output go after 2 s of
nothing. Backends: `linux.rs` (libpulse: the silent sink `rustinput_sound`
made the default, its module arguments carrying `rustinput.restore=<sink>`
so `clean_up` at the next start puts the output back after a crash;
`pa_simple` to record its monitor and to play) and `win.rs` (cpal/WASAPI
loopback of the default output and playback, with a linear resampler for
other rates; `IAudioEndpointVolume` mutes the output, with a marker file in
`%LOCALAPPDATA%\RustInput` written first so only a mute RustInput made is
undone). macOS has no backend.

A new key at every offer (0.56.0). Up to 0.55.0 a client kept the stream
and key of its first offer for as long as it stayed in the list, while a
`Sender` numbered from 0 every time it started (speakers kept or not,
sending switched off and on, 16 s without an offer, a failure, the sending
daemon started again): the same nonce under the same key, so whoever
captured the datagrams got the XOR of two sounds and could forge datagrams
(Poly1305 with a repeated nonce). Now `offers_due` draws a new stream and
key for every offer; the `Offer` keeps the last two (`KEPT_STREAMS`), the
answer says which one it was for, and the `Listener` receives the last two
of each computer (`Source` by handle, its `streams`), so the datagrams still
on the way under the one before play. `retarget` changes the key without
starting again, its numbers go on, and one jitter takes them across the
change; a `Sender` started anew is always on a stream never used. Against a
listening computer older than 0.56.0, which hands out the same stream again,
`SoundControl::numbers` keeps the number each stream got to and a new
`Sender` goes on from there (not across a restart of the daemon). Each
stream also takes a number once (`wire::Replay`, a window of 64 below the
highest, only for datagrams that opened): before, a stream that went quiet
took any number again, so datagrams recorded on the way could be played
into the headphones after a short gap.

Off the thread of the service (0.67.0). Stopping a `Sender` or a `Listener`
joins its threads (and puts the speakers back) on a short-lived
`sound-teardown` thread; the next `Sender::start` or `Listener::start`, and
the drop of `SoundControl`, wait for it first (`await_teardowns`), so the
speakers are back and the port free before anything starts again. Since
`finish` no longer waits for the sending thread, the numbers are handed over
in one step: the thread takes each one with a compare-exchange (`claim`) and
`finish` swaps in `CLOSED`, so whatever is still sent was numbered below the
number handed on. The playing thread waits on a `Condvar` the receiving
thread notifies, not every 5 ms, while nothing plays; an output that fails
(to open or to write) is asked again after 10 s (`Retry`), its failure told
once per text and period (`Report`), and the error in the window goes once
the sound plays again (`Listener::played_after`). A `Listener` that could
not bind its port is tried again every 10 s from `tick`, and the `Sender`
binds a socket of the other family when it is retargeted across IPv4 and
IPv6.

The window gets `FrontendEvent::Sound(SoundState)` and sends
`SetSoundListen`, `SetSoundSend`, `SetSoundKeepSpeakers` and
`SetSoundVolume { handle, volume, muted }`; the volumes are kept by
fingerprint in `[sound_volumes]`. `e2e-tests/sound.sh` gives each instance a
private PipeWire (`audio_stack.sh`: its own runtime folder, D-Bus and
WirePlumber without the monitors of devices), and `lib.sh` points every
instance's `PULSE_SERVER` at its own, so no test ever reaches the sound of
the session.

Into a microphone (0.63.0). With `sound_microphone` the `Listener` plays
into a microphone instead of the speakers (`Output::Microphone`), for calls
and recordings in other programs. Its playing thread owns everything: it
makes the backend's `Microphone` when the output changes to it and keeps it
while it stays, also in silence (a program that chose the microphone would
fall back to another one if it went away), drops the `Player` before the
`Microphone` (a stream left on a sink that goes away moves to the speakers),
and plays nothing at all while there is no microphone yet, so that what is
meant for it never comes out of the speakers. A failure is asked again every
10 s and shown in the window (`MicrophoneState`, `SoundState::microphone_input`,
`needs_cable`). On Linux the microphone is a null sink
`rustinput_microphone_in` RustInput plays into and a `module-remap-source`
of its monitor, `rustinput_microphone`, described as "RustInput" (a monitor
is hidden by browsers and many call programs; a remapped source is not);
both carry `rustinput.pid`, so `clean_up` removes those of a RustInput that
is gone and never those of a live one, and the default output and input are
put back if the sound server moved to them. Windows makes no microphone
without a driver: `cable.rs` picks the output of an installed virtual audio
cable (VB-CABLE first, then Virtual Audio Cable, then Voicemeeter, or
`sound_microphone_device`) and names its other side for the window, and
`Player` plays on that output. The offer carries `microphone`
(`skip_serializing_if` false, so older computers get what they always got
and ignore it when true): a sending computer then keeps its speakers playing
whatever `sound_keep_speakers` says, since nobody hears the sound where it
goes, and starts its `Sender` again when that changes.

The microphone too (0.64.0). With `sound_send_microphone` the sending computer
mixes its microphone into the 5 ms datagrams before sealing them, so the
listener gets one stream with the sound and the voice. The default microphone
is used (or `sound_send_microphone_device`): on Linux the default source,
never a monitor nor the microphone of RustInput itself; on Windows the default
recording device, never a virtual cable nor "Stereo Mix". It is held 20 to
60 ms, because the microphone and the recording follow two clocks. Switching
it changes what is sent at once, without stopping the `Sender`. It is off by
default because it sends your voice.

### Installing a new version on Linux (0.51.0)

`src/self_update.rs`. The release job of `release.yml` writes `SHA256SUMS`
of the files for Linux and macOS (not those of Windows, which SignPath may
replace afterwards) and signs it with `openssl pkeyutl -sign -rawin` and the
repository secret `RELEASE_SIGNING_KEY` (an Ed25519 key in PEM), checking
that its public half is `build-aux/release-key.pub` (32 bytes in hex, built
in with `include_str!`). The private key was made on 27/11/2026 with
`openssl genpkey -algorithm ed25519`; its owner keeps a copy offline. A new
key means updating that file, and the RustInput already installed then
needs one update by hand.

What the signature proves, and what it does not (0.55.0). It proves the
checksums were signed by the release job, so replacing the files of a release
is caught. Only a release of a version gets the key (`prerelease` false): a
development release of any branch is not signed, so its checksums cannot
stand in for those of a release. The signed checksums say nothing of their
version by themselves, and the plain executable has none in its name, so
those of an older release, put in the place of a new one's, would install
that older one: `of_version` requires the line of the Debian package of the
version installed (`rustinput_<version>_<arch>.deb`, in every release) and
that version newer than the running one. The third-party actions of the
workflows are pinned to commits, as one in the job with the key could read
it. Whoever can run the release workflow (push a tag, run it by hand) can
still get anything signed; a GitHub environment with a required reviewer
would stop that, at the price of approving each release.

`kind()` decides what replaces this RustInput: `own_appimage()` (`$APPIMAGE`,
only when this executable runs from inside it, under `$APPDIR`: a RustInput
started from the terminal of another AppImage inherits its variables) when
it is in a folder the user may write; the package of Debian when it is
`/usr/bin/rustinput`, `/var/lib/dpkg/info/rustinput.list` exists and so does
`pkexec`; else its executable, when its folder is writable and its name
starts with `rustinput`; nothing in Flatpak. `UpdateState::installable` tells
the window, which then says **Update now** and sends
`FrontendRequest::InstallUpdate`; the service reports `UpdateState::install`
(`Install::Downloading`, `Checking`, `Installing`, `Installed`, `Failed`).
The downloads use the HTTPS of `update.rs` (rustls with the certificates of
the system), follow GitHub's redirect to its storage, read sized and chunked
answers, and fail after 60 s without data. The file is written beside its
target as `.<file>.part` and renamed over it, the old one kept as
`<name>.previous`. The package is downloaded into a folder of this user
alone (0700) and installed with `/usr/bin/pkexec /usr/bin/apt-get`, not
whatever the PATH finds. `restart()` in `main.rs` starts `self_update::program()`:
the AppImage, or the executable without the " (deleted)" Linux appends once
it is replaced. Debug builds take `RUSTINPUT_TEST_RELEASES` (a plain HTTP
server) and `RUSTINPUT_TEST_RELEASE_KEY` (hex) for `e2e-tests/self-update.sh`;
release builds take neither.

### The MCP server (0.50.0)

`rustinput mcp` (`rustinput-cli/src/mcp.rs`) answers JSON-RPC 2.0 on stdin
and stdout, one message per line (also batches): `initialize` (protocol
2025-06-18, or the older one the client asks for), `ping`, `tools/list` and
`tools/call`; notifications get no answer. Each tool opens its own IPC
connection, reads what the service sends a new client (as `rustinput
status` does, `where_now_with`) and asks with the requests of the window
(`GoTo`, `SendFiles`, `CheckUpdates`). Tool failures are results with
`isError`, an unknown tool is -32602. There is deliberately no tool to pair,
authorize, type or read a clipboard. Logs go to stderr, never stdout.

### What is new, and the version of each computer (0.48.0)

`CHANGELOG.md` has a section per version (`## 0.48.0`), which a test of the
workspace requires for the version of `Cargo.toml`. The window has it built
in; the service sends `whats_new_seen` of the configuration with `Sync`
(`FrontendEvent::WhatsNewSeen`) and the window shows the sections after it
up to its own version, then answers `FrontendRequest::WhatsNewSeen`. A new
installation (no clients, nothing authorized) counts as having seen this
version. `Description` carries the version of RustInput (empty from older
ones); the view of the arrangement passes it on, and the row of each client
compares it with this one.

### The sign on the tray icon and the notification (0.32.0)

The tray icon shows a new version too: `tray::icon::new_version` draws a green disc with a
white arrow up at the top right of the logo, with a thin transparent gap around it so it
stands out of the orange monitors (`icon::look` combines it with the pause sign, which is at
the bottom right). The tooltip gets the line "RustInput 0.32.0 is out" and the menu the item
that gets it. On Linux `ksni` gets the four looks of every size at once; on Windows the icon
changes when the look does.

A notification of the system tells it once per version: `notification::to_tell` tells a
version newer than this one, looked for because the user wants it (`check_updates`), not
being asked about right now, and not told about yet. The service keeps the version told about
in `config.toml` (`update_notified`, through `FrontendRequest::UpdateNotified`, sent back in
`UpdateState::notified`), so starting again does not tell it again, and a newer version is
told about again. When the window is in front (visible and active) there is no notification,
as the window says it already, but the version counts as told.

- **Linux and macOS**: `gio::Notification` through the `GApplication`, so the notification
  service of the desktop (`org.freedesktop.Notifications` on Cinnamon, KDE and the others, the
  portal in a sandbox, `org.gtk.Notifications` on GNOME) or the notification center of macOS.
  The icon is the themed `software-update-available` (the freedesktop backend of GLib sends it
  as `image-path`) and the name "RustInput" (`glib::set_application_name`). Clicking it runs
  `app.show-window`, its button (**Download**) `app.install-update`.
- **Windows**: GLib has no notifications there, so it is a balloon of the tray icon
  (`Shell_NotifyIconW` with `NIF_INFO`, `NIIF_RESPECT_QUIET_TIME`), which Windows 10 and 11
  show as a notification of the app. tray-icon does not offer balloons: the icon is told
  apart by its window (`TrayIcon::window_handle`) and a number tray-icon counts from 1, so the
  first number for which Windows takes `NIM_MODIFY` is it. A subclass of that window sees
  `NIN_BALLOONUSERCLICK` in the callback message of tray-icon (`WM_USER_TRAYICON`, 6002 in
  tray-icon 0.26: check it when updating tray-icon) and shows the window. A test on the
  Windows runners of CI shows a balloon when there is a taskbar.

Opening the release page with the window never shown (RustInput started into the tray with
`RUSTINPUT_HIDDEN=1`) crashed GTK on X11, which asked the window without a surface for its
handle: `Window::open_uri` gives GTK a parent only while the window is on screen. The tray
item of 0.27.0 had the same crash.

Tested end to end by `update-notice.sh` (in the folder of the end-to-end tests), with a fake
notification service that logs the notifications and clicks them, and a fake browser. Debug
builds take the latest version from `RUSTINPUT_TEST_LATEST` instead of GitHub.

## Capture on Windows

The Windows backend watches the input with low level hooks on a thread of
its own (`input-capture/src/windows/event_thread.rs`). Windows waits for every
hook with every key press and mouse movement, skips a hook that answers late
and, after a while, removes it without telling. So the hooks never wait for
the service: an event that does not fit into the channel to it is dropped
(and counted in the log), and when even the start of a capture does not fit,
the pointer stays and the next movement tries again. The thread runs at a
high priority, and the process asks Windows not to slow it down to save
energy (`SetProcessInformation` with `ProcessPowerThrottling`).

Windows does not hand the hooks the input that goes to a program run as
administrator, unless RustInput runs as administrator too: the keyboard while
such a program is in front, the mouse while the pointer is over one of its
windows. A watchdog looks at the pointer four times a second:

- not capturing, the pointer moved but the mouse hook was not called: over a
  program run as administrator this is logged with its name; otherwise the
  hooks were removed and are installed again;
- capturing, the pointer moved although the mouse hook keeps it in place:
  Windows passes the mouse by the hook, so the capture ends with
  `CaptureEvent::Released`. The service then releases it as if the other
  device had left: the keys still held there are let go and `Leave` is sent.

The same happens when a program run as administrator comes to the front
while capturing, because what is typed would go to it.

Keys and mouse buttons held down on Windows when the pointer leaves are
released on Windows, not on the other device, which never saw them pressed.

## Keys of media and of starting programs

Keys travel as Linux key codes (`input-event/src/scancode.rs`), which Windows
translates from and to its scancodes. The keys of media and of starting
programs (volume, play, calculator, mail, browser, search...) go to Windows
as its virtual keys instead (`VK_VOLUME_UP`...), with the scancode along for
the hooks of other programs: Windows acts on those, and some keyboards report
no scancode for these keys at all, so capturing on Windows looks at the
virtual key first (`windows_virtual_key`, `linux_key_of_windows_virtual_key`).
Linux keys without a virtual key of their own go out as the closest one: the
media player key of Logitech keyboards (`KEY_CONFIG`) as
`VK_LAUNCH_MEDIA_SELECT`, `KEY_WWW` as the home page of the browser. "Flip"
(`KEY_SCALE`, show all windows) becomes Windows+Tab, the task view. Holding a
key repeats it on Windows, except the keys that start a program or the task
view; the volume keys repeat.

## The Windows service

Installed by the installer (see below), the service "RustInput"
(`rustinput windows-service`, `src/windows_supervisor.rs`) starts with Windows
as LocalSystem and keeps `rustinput daemon` running with administrator rights,
so that programs run as administrator are in reach (see above), for the
hooks and for the input the daemon emulates (`SendInput` is held to the same
rule).

A service runs in session 0, which has no keyboard, mouse or screen, so the
service captures and emulates nothing itself. Once a second, and whenever
Windows reports a session change, it looks at the session at the screen
(`WTSGetActiveConsoleSessionId`) and, with a user logged on there, starts the
daemon in it (`CreateProcessAsUserW` on `winsta0\default`) with the token of
that user (`WTSQueryUserToken`). User Account Control gives the programs of an
administrator a limited token linked to a full one: the daemon gets the full
one (`TokenLinkedToken`), what "Run as administrator" would give, without
asking. The environment is that of the user (`CreateEnvironmentBlock`), so the
daemon reads the configuration and writes the logs of the user, as before.

The daemon runs in a job of the service that ends its processes when the
service ends (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), so no daemon is left
behind holding the port of the window; programs it starts stay out of the
job. When the daemon ends, the service starts it again, at once after a long
run, waiting longer each time otherwise (up to a minute). When another user
comes to the screen, the daemon of the previous one ends and one starts for
the new one. The window, finding the service running, waits for its daemon
instead of starting one of its own, which would have no administrator rights
and take the port first (`rustinput_ipc::windows_service_runs`).

The service logs to `%SystemRoot%\Logs\RustInput\service.log`, a folder
every user may read and only administrators may write: a service writing
where a user may write could be made to overwrite other files through a link.
For the same reason RustInput is installed in `C:\Program Files\RustInput`:
a program started with administrator rights from a folder its user may write
would let any program of that user swap it and get those rights.

### The lock screen and the screen to log on (0.31.0)

The lock screen, the screen to log on and the prompts of User Account Control
are another desktop of Windows (`Winlogon`), which only SYSTEM may open: as
any other user, `OpenInputDesktop`, `GetCursorPos` and `SendInput` fail there
with "access denied". So for an administrator the service starts the daemon
as SYSTEM instead (its own token, `DuplicateTokenEx`, with the session of the
screen set, `TokenSessionId`), with the environment of that user, so the
daemon still reads and writes the folders of that user (`LOCALAPPDATA`: the
configuration, the certificate, the logs, the received files). The threads
that touch the input follow it to the desktop that gets it
(`SetThreadDesktop`, which only works for a thread without windows and
hooks):

- the emulation hands every input to a thread of its own
  (`input-emulation/src/windows.rs`), which moves to the input desktop when
  `SendInput` or `SetCursorPos` fail, and tries again;
- the capture thread looks four times a second whether another desktop gets
  the input; if so it gives the input back (capturing ends), removes its
  window, timer and hooks, moves there and sets them up again, logging
  "following the input to the desktop Winlogon of Windows".

From that desktop the keyboard and the mouse of Windows itself do not go to
another computer: a `Begin` for a client (`CaptureType::Default`) is released
at once while `lock::secure_desktop` (`OpenInputDesktop` is not `Default`, or
can not be opened). The `EnterOnly` capture of the computer controlling this
one still gives it its pointer back. The 0.30.0 refusal of `Enter` on a
locked Windows (`lock::input_refused`) only applies when the daemon does not
run as SYSTEM.

The service looks at who is at the screen once a second while no daemon
runs, every 5 s otherwise, and at once when Windows reports a session change:

- an administrator (the full token of the user is elevated) with
  `login_screen` not `false` in their configuration: SYSTEM with their
  environment. Their `LOCALAPPDATA` is remembered in
  `HKLM\SOFTWARE\RustInput` (`LoginScreenLocalAppData`), where only
  administrators may write;
- nobody logged on, and an administrator remembered whose configuration is
  still there: SYSTEM with the environment of the system and that
  `LOCALAPPDATA`, for the screen to log on. When the same administrator logs
  on, that daemon stays (nothing is interrupted while typing the password);
  another user gets a daemon of their own;
- a user who is no administrator, or `login_screen = false`: the daemon runs
  as the user, as before (and the administrator is forgotten).

As SYSTEM the daemon runs none of the commands of the configuration
(`enter_hook`, `leave_hook`). The uninstaller removes `HKLM\SOFTWARE\RustInput`.
An experiment on a runner of GitHub (PsExec as SYSTEM in the session at the
screen) showed what SYSTEM can do there: lock it, open `Winlogon`, move to
it, read and place the pointer, `SendInput`, low level hooks; the user of
the session got "access denied" for all of it while locked.
`windows-install-test.ps1`
(stages 7a and 7b) checks the daemon runs as SYSTEM, as the user with
`login_screen = false`, and follows the input once the runner is locked
(`LockWorkStation`).

### The boundaries of the daemon (0.32.1)

A review of security (`/security-review` and two read-only reviews of the code, network and
local) found that the daemon, which runs as SYSTEM or with administrator rights, trusted
whatever reached it on this computer. 0.32.1 closes that:

- **The window and the daemon** talk on a named pipe of the session,
  `\\.\pipe\rustinput-<session>` (`rustinput-ipc/src/windows_pipe.rs`), no longer on TCP
  `127.0.0.1:5252`, which every user, every session, services and even web pages (a `POST`
  whose body lines are requests) could reach, to send `AuthorizeKey`, `SendFiles` or hooks.
  - The pipe: `PIPE_REJECT_REMOTE_CLIENTS`, the first instance created with
    `FILE_FLAG_FIRST_PIPE_INSTANCE`, the DACL `D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;IU)` and the
    label `S:(ML;;NWNR;;;ME)` (nothing below medium integrity reads or writes it).
  - Every client is checked before it reads or sends anything: impersonating it at
    identification level (`ImpersonateNamedPipeClient`, `OpenThreadToken`; the process id of a
    client can be faked, its token not), its user must be the one the daemon runs as, the one
    logged on in the session of the daemon (`WTSQueryUserToken`, as SYSTEM) or SYSTEM; its
    session that of the daemon, its integrity at least medium, and no app container. Refused:
    "refused a connection: …" in `daemon.log`.
  - The windows open the pipe at identification level (the default of Tokio), so a fake daemon
    cannot act as them, and refuse a pipe whose owner is not SYSTEM, the administrators or
    themselves (created first by another user).
  - A connection that sends a line that is no request is closed. On Linux and macOS the socket
    gets mode 0600 and the daemon refuses a peer of another user (`SO_PEERCRED`).
  - `is_service_running` and the supervisor look whether the pipe exists (`WaitNamedPipeW`),
    without taking the instance waiting for a window; `update-rustinput.ps1` lists the pipes
    (and still looks at TCP 5252 for older versions).
- **SYSTEM in the folders of the user** (`src/windows_system.rs`): a program of the user
  without administrator rights could replace `%LOCALAPPDATA%\rustinput\received` by a junction
  to `C:\ProgramData` and have SYSTEM delete the folders there at the next start.
  - Redirection Guard (`ProcessRedirectionTrustPolicy`, Windows 11, Server 2022), turned on
    before the log file is opened: no junction made by a user who is not an administrator is
    followed. On older Windows a warning in `daemon.log`.
  - The cleanup and new transfers refuse a `received` folder (or the folder it is in) that is
    a link, and links among the transfers are skipped (`files/store.rs`).
  - The files to send are listed and opened as the user logged on (`as_session_user`:
    `ImpersonateLoggedOnUser` on the token of the session around the blocking call), so nothing
    the user may not read is sent; with nobody logged on nothing is.
  - `config.toml` (on Windows) is written to `config.toml.new` and renamed over it, the
    certificate is created with `create_new`, `daemon.log` is always a new file: none follows a
    hard link planted in their place.
  - `cert_path` of `config.toml` is ignored as SYSTEM (it would create a file anywhere).
- **The environment of the daemon as SYSTEM** is that of the system plus `LOCALAPPDATA` from
  the profile of the user (`GetUserProfileDirectoryW`, kept by Windows in a place only
  administrators change) and the languages: the variables of the user (`HKCU\Environment`,
  `Volatile Environment`) could point `LOCALAPPDATA` at a folder any user writes, which the
  service also remembers for the screen to log on, or `PATH` at DLLs.
- **Hooks** (`enter_hook`, `leave_hook`) run no longer with administrator rights at all, not
  only as SYSTEM: any program of the user can change the configuration.
- **The updater** downloads into a new folder in `%SystemRoot%\Temp` created with a DACL of
  SYSTEM and administrators only (in `%TEMP%` a program of the user could swap the file between
  the check of its SHA-256 and its run as administrator), and refuses a file whose SHA-256
  GitHub does not list.
- **Received file names** lose the characters that turn the direction of the text
  ("foto\u{202e}gpj.exe"), and `CON .txt`, `COM¹`, `CONIN$`, `CONOUT$` are no devices.

`windows-install-test.ps1` checks on a runner (stages 7d and 7e): nothing listens on TCP 5252,
the pipe of the session exists, the user at the screen gets the state of the daemon on it, a
process of another local user in the same session gets nothing, and a junction from `received`
to another folder leaves that folder as it was.

The review also found problems on the network side, for 0.33.0: the side that sends the input
does not check the certificate of the one receiving it (inherited from Lan Mouse), the code of
pairing can be guessed by trying, the clipboard can be pulled with `Leave`, and more.

### The network side (0.33.0)

The same review found on the network side:

- **The connecting side checks the certificate of the one it sends input to**
  (`connect.rs`). Lan Mouse connects with `insecure_skip_verify` and checked nothing: whoever
  answered at the address of a client (a computer that took the address of one that is off,
  ARP or name poisoning, one in between) got every key typed for it, also the password of a
  lock screen. Now the fingerprint of the certificate the client answered with must be in
  `authorized_fingerprints`; if not, the connection is closed, nothing is sent (the edge acts
  like an unreachable client) and the window shows `FrontendEvent::ServerNotAuthorized`: the
  fingerprint, to authorize (`AuthorizationWindow::for_server`) or pair with a code; at most
  once a minute per client. A Lan Mouse device needs its fingerprint authorized here too.
- **Pairing codes** (`pairing.rs`): a wrong code gets a new one after three tries, and anyone
  gets a code by trying to connect with a new certificate, so six digits could be guessed in
  some hours. A device now takes at most ten tries in ten minutes from all devices together
  (counted before their outcome, so many at once count too), then refuses with "too many
  codes"; at most 32 codes wait for devices.
- **No crash from the network**: the verifier of the DTLS listener asserted one certificate;
  a client sending two ended the daemon (`panic = "abort"`). Now it is refused. The connection
  attempts of strangers kept for the window are the latest 16.
- **The clipboard goes back on `Leave` only from a device that entered** (`listen.rs`): any
  authorized device could pull every new copy by sending `Leave`. And `Input` is emulated only
  for a device that entered (`emulation.rs`).
- **Describe, Lock, Identify, Arrange**: a description is taken only from an authorized
  certificate (`ArrangeResult::Described`): the fingerprint becomes the one the later messages
  are pinned to. The revision of the arrangement no longer wraps (`saturating_add`).
- **The window asks about one computer at a time**: a new request about another computer waits
  for the open one instead of replacing it, so someone trying to connect while the user
  authorizes a computer cannot swap the fingerprint under the user's eyes.
- **Received files**: on Windows they get the mark of the web (`Zone.Identifier`, zone 3), so
  SmartScreen and Office warn before they run or open; on Linux and macOS their folder is
  private (0700).

Not changed: an authorized device can still offer clipboard contents at any time (it is
trusted to control the computer, which is more); pasted HTML is not cleaned of `file:` and UNC
links.

`clipboard-noauth.sh` (end to end) checks the first: without authorizing B, A sends B nothing,
logs it and its window asks with the fingerprint of B; authorized, the mouse goes through.

### The dependencies (0.33.1)

`cargo audit` (RustSec) found 9 vulnerabilities in `Cargo.lock`; 8 had a fix in a compatible
version: rustls 0.23.46 and rustls-webpki 0.103.17 (TLS of the pairing, the arrangement and the
check for new versions), tokio 1.54.1, rustix 1.1.6, and libz-sys 1.1.33 and url 2.5.9, which only
libgit2 of `shadow-rs` uses while building. tokio 1.54 marks `AsyncFd::new` unsound, for taking a
bare descriptor without making sure it stays open: the capture on X11 and on Wayland
(`layer_shell.rs`) now calls `AsyncFd::register`, which says so (`unsafe`, with the reason
next to it). `rustinput-proto` no longer needs `paste`, which is unmaintained.

Accepted, in `.cargo/audit.toml`: crypto-bigint 0.5 (RUSTSEC-2026-0387, operations not
constant in time) comes with p256 and p384 of `webrtc-dtls` 0.12.0, the latest version, which
pins them. In DTLS it computes only the ephemeral ECDHE key, a new one in every handshake, so
its timing cannot be measured over many uses; the certificates sign and check with `ring`.
Remove the line when `webrtc-dtls` moves to crypto-bigint 0.7. Also accepted (0.54.1): curve25519-dalek
4.1.3 (RUSTSEC-2026-0620, a wrong scalar multiplication in its AVX-512 backend), which comes with
spake2 0.4 of the pairing and x25519-dalek 2 of `webrtc-dtls`; the fix is 5.1, which neither takes
yet. Its build script builds the AVX-512 code only with a nightly compiler (`cfg(nightly)`), and
RustInput is built with stable, so that code is not in the binary at all. The warnings left (unmaintained
crates of `webrtc-dtls`, `zbus` and `ab_glyph`; git2, unsound only in blame and in listing
remotes, which `shadow-rs` does not do) have no fixed version and do not fail the check.

`.github/workflows/audit.yml` runs `cargo audit` every Monday and on every change of the
dependencies, so a new advisory fails a run instead of waiting for someone to look.

### Only AES-GCM in DTLS (0.54.0)

The defaults of `webrtc-dtls` offer two suites: ECDHE-ECDSA with AES-128-GCM, and with
AES-256-CBC and SHA-1 (plus their RSA twins, which it cannot use: it takes only ECDSA and
Ed25519 keys). Both sides put AES-GCM first and the Finished messages cover that choice, so CBC
was never negotiated; still, MAC-then-encrypt with SHA-1 is one suite less to trust. Both
configurations, `connect::dtls_config` and `listen::dtls_config`, now name
`crypto::DTLS_CIPHER_SUITES`, AES-GCM alone. Lan Mouse and RustInput before 0.54.0 keep the
defaults, which offer it, so they still connect either way. `listen::tests::only_aes_gcm_is_taken`
does real handshakes on 127.0.0.1: RustInput with RustInput, with the defaults both ways, and a
peer offering only CBC refused both ways (while the defaults take it, so the refusal is ours).

### Limits on the network (0.59.0)

What a stranger on the network, with no certificate authorized, could do to
the daemon, from the security audit:

- **Keep everyone out of DTLS.** `webrtc_dtls::listener` made one handshake
  at a time (each held for up to 2 s by the workaround in `listen.rs`), so a
  ClientHello every 2 s, never answered, kept the devices out; and the UDP
  demultiplexer under it never forgot an address that sent one, each with a
  buffer without limit. `dtls_listen::DtlsListener` takes its place: each
  handshake in a task of its own for at most 5 s; handshakes under way
  limited from one address (4) and in all (64), a new one dropping the
  oldest under way rather than being refused (the source of a datagram can
  be forged: refusing would let someone fill the place of a device); at most
  256 connections through; 256 datagrams waiting each; a connection
  forgotten as it closes or after 30 s without a datagram.
  `a_stranger_that_never_finishes_keeps_nobody_out` connects while twenty
  handshakes hang from the same address.

  Since 0.66.1 a forgotten connection only waits, and never returns an
  error again: the reader task of `webrtc_dtls` (`conn/mod.rs`) reads again
  at once after any error but a fatal alert, so the `ErrTimeout` /
  `ErrClosedListener` of every read kept a core at 100% for as long as the
  device that had connected stayed asleep or off (7 h 35 min of CPU in one
  night on the Linux machine). `listen::read_loop` now closes a connection
  that sent nothing for 10 s (`SILENT`; a connected device pings twice a
  second), which ends that task, and removes only its own entry
  (`Arc::ptr_eq`), not a newer connection from the same address.
  `e2e-tests/peer-silent.sh` freezes the controlling instance with SIGSTOP:
  100% before, 0% after.

  The other side too (0.70.0): the connections this computer opens
  (`connect.rs`) are kept by address, and the end of an old one took the
  newer one to the same address with it (`disconnect` removed whatever was
  kept there and reset the client), while a failed `send` left the old
  connection, its ping and its receive loop running. Now a failed `send`
  closes its connection and returns the error (the capture lets go, as for
  any error of sending), and `disconnect` acts only when the connection
  kept there is the one that ended (`forget`, `Arc::ptr_eq`). The
  emulation lets a device go after 3 s without a datagram, not 1 s
  (`silent_peers`), and discovery sleeps 100 ms after an error of its
  socket and opens its sockets again after 20 in a row.
- **One connection per device.** A new DTLS connection with a certificate
  closes the older one of the same certificate: it is dead, or a way to hold
  one clipboard transfer (64 MiB) per connection.
- **Fill the list of discovery.** At most 64 computers are listed
  (`MAX_SEEN`): a datagram with a new fingerprint each was kept 3 minutes,
  and sorted and sent to the window with all the others, on the thread that
  also carries the input.
- **Hold the arrangement channel.** A stranger's question is read only up
  to 64 KiB and for 2 s before the refusal (1 MiB and 10 s before); it is
  read rather than left, as closing with it unread resets the connection
  and the asker would not see why.
- **Grow maps.** The strangers whose certificate was refused are kept for
  the window at most 256 at once, and at most 8 introductions wait for the
  user.

### The Windows side again (0.60.0)

From the security audit, a program of a user without administrator rights,
or another user of the computer:

- **An administrator's daemon as the user.** With `login_screen = false` the
  supervisor started the daemon as the user with the full token of an
  administrator (`user_token`), and the protections of SYSTEM (Redirection
  Guard, `as_session_user`, the variables of the system, no `cert_path`) are
  for SYSTEM only: any program of the user could write `login_screen = false`
  into the configuration and then have the daemon read or write anything
  through the pipe, as administrator. That daemon now gets the token the
  programs of the user get (`session_token`): windows of programs run as
  administrator are out of its reach, as for any program of the user; with
  the screens to log on (the default) the daemon is SYSTEM and reaches them.
- **Another user's pipe.** Every interactive user may make instances of a
  pipe name (the DACL gives them full access, which the windows need, as
  `GENERIC_WRITE` holds `FILE_CREATE_PIPE_INSTANCE`), so a user in another
  session could make instances of `rustinput-<session>` and get the
  requests of the windows there. `check_server` also refuses a pipe served
  by a process of another session (`GetNamedPipeServerProcessId`); only
  when it surely is one, so an error of Windows never keeps a window out.
- **SYSTEM in the folders of the user.** `transfers.log`, the marker of the
  muted speakers (0.52.0) and the cleaning up and removing of received files
  were done as SYSTEM in `%LOCALAPPDATA%`, following a link a program of the
  user put there (Redirection Guard covers junctions, not the symbolic links
  of Developer Mode, and Windows 10 has none). They are done as the user
  (`as_user`, `as_session_user`; the async removal on a thread of its own,
  as impersonating holds for one thread).
- **The folder of the program.** The service runs `rustinput.exe` as SYSTEM;
  a folder chosen elsewhere than Program Files (`C:\RustInput`) inherits from
  `C:\` that any user may write in it. The installer now always installs in
  Program Files (`DisableDirPage=yes`; an installation from before stays
  where it is), and `windows-setup install` gives the folder to SYSTEM and
  the administrators alone (`protect_folder`, icacls with System32 found by
  `GetSystemDirectoryW`, not by a variable), refusing to install the service
  when that fails (`EXIT_FOLDER`). `windows-install-test.ps1` checks that no
  ACE lets Users, Authenticated Users, Everyone or Interactive write there.

### The updater of Windows (0.61.0)

From the security audit, `scripts/update-rustinput.ps1`, which runs as
administrator:

- **No signature.** It compared the download with the SHA-256 GitHub tells,
  which only says the file is the one GitHub has, also after someone replaced
  the files of a release. `release.yml` now puts the Windows files (the zip,
  the installer, the script) into the signed `SHA256SUMS` while SignPath is
  off (it would replace them after the job), and `Test-Signature` has the
  installed RustInput check them: `rustinput verify-release <SHA256SUMS>
  <SHA256SUMS.sig> <file> <name>` (`self_update::verify_release`, the key
  built in; Windows PowerShell 5.1 has no Ed25519), run with
  `Start-Process -Wait` as rustinput.exe is a program of the windows. A
  release from 0.61.0 on without the signature, or whose signature does not
  match, is not installed; without a RustInput 0.61.0 or newer installed,
  nothing checks it (as before); an older version asked for with `-Version`
  is installed with a warning.
- **The variables of the user.** As administrator it took Program Files,
  `%SystemRoot%` and `%LOCALAPPDATA%` from the environment, which a program
  of the user may change (`HKCU\Environment`): the service could have been
  installed into a folder of that program, and the logs written, or folders
  removed, where it chose. They come from Windows now: System32 from
  `[Environment]::SystemDirectory`, Program Files and the profile from the
  64-bit registry of the machine (`ProfileList`), expanded with those alone.
  The script's own logs, as administrator, go to the logs of Windows, and
  the shortcut "Update RustInput" of all users runs the PowerShell of
  System32.
- **Junctions.** `Remove-Item -Recurse` of Windows PowerShell 5.1 goes into
  junctions: `Remove-Folder` (`Remove-Tree`) removes a junction or link
  itself, never what it leads to. `windows-install-test.ps1` checks both:
  `verify-release` refuses a forged signature (7f), and `-Uninstall` with a
  junction in the old folder of the user leaves what it led to (8).

### The review of 0.72.0

A security review of the whole program before 1.0.0, four reviewers (the
file channel, the window, input and updates, the network), each finding
checked in the code before it was fixed:

- **What a peer sends is bounded where it is read.** An offer with a
  modification time past the year 9999 (`wire::MAX_MODIFIED`; `SystemTime`
  plus a larger one panics, and the release build aborts) or with no
  entries is refused; `store::time` adds with `checked_add`. A `Skip` is
  taken once per file and `left_out` stays at `MAX_LEFT_OUT`, its texts
  through `text()`. A transfer folder is made with `create_dir`, `-1`, `-2`
  after its name when it is there already. An `Arrange` has at most 32
  machines, 4 addresses each, coordinates within a million and sizes within
  100,000 (`Layout::check_bounds`, the geometry saturating); it adds
  clients only for authorized fingerprints and never at loopback,
  unspecified, multicast or broadcast addresses, and a revision more than a
  million ahead is ignored (one at `u64::MAX` kept every later one out).
  `InputEmulation::consume` drops a button state or an axis other than 0
  and 1, keys above `KEY_MAX` (0x2ff) and what is not finite, and clamps a
  scroll to 100 notches, for every backend; X11 also refuses a key whose
  keycode would not fit in 8 bits (Xlib's own handler of the `BadValue`
  ends the process), and wlroots logs an event it cannot convert instead of
  panicking.
- **Markup.** The rows of libadwaita read their titles and subtitles as
  Pango markup: a name or version from the network put a link in the
  window. What others wrote goes through `plain` (`markup_escape_text`),
  and a peer's `Refused` reason through `plain_text(.., 200)`.
- **Only to a known certificate.** `arrange`, `identify`, `lock` and
  `introduce` need the pinned fingerprint of an authorized computer; without
  one (a client that never described itself) they are refused without
  connecting, so whoever answers at that address learns nothing and cannot
  say the screen locked.
- **Strangers.** New DTLS handshakes start at most 50 a second, 5 a second
  from one address, checked before anything is allocated
  (`dtls_listen::demux`). The lines about strangers are logged at info once
  per address every 10 s (`ratelog`). The log of the Windows service
  starts again at 10 MB, the one before kept as `.old.log`. A pairing try
  counts only against a code that exists: 10 per device and 20 in all in 10
  minutes, and with 32 codes waiting new strangers get none instead of
  pushing out the oldest. The refused fingerprint travels with its failed
  handshake instead of a queue matched by order. Discovery honours a `Bye`
  and an address change only from where the entry was heard (or after it
  expired), keeps 4 entries per address and reports at most twice a second.
- **Windows.** A release (key or button up) refused by Windows in the 250 ms
  after it refused input is kept, at most 64, and sent first next time; a
  key that does not translate does not repeat. `update-rustinput.ps1`
  protects the folder before installing the service, wherever it is
  (`Protect-InstallFolder`, the same as `protect_folder`), and passes
  `--release-version` to `verify-release`, which then wants the line of
  `rustinput_<version>_amd64.deb` in the signed sums: an older release
  signed for real can no longer be served as a new one. The self-update
  refuses a chunk over 16 MiB or the size expected, and gives up after 30
  minutes (3 for the sums).
- **Sound.** A sender remembers every stream it sent under, not only the
  last, and a stream it goes back to starts at the number kept for it; the
  number is taken in the lock in which the stream changes, so no number is
  sealed twice under a key.
- **MCP.** `send_files` refuses a path with a hidden component (`.ssh`,
  `.gnupg`, `.config`): a prompt read by an agent should not send keys.

What stays as it is, on purpose:

- On Windows the window talks to the daemon over the pipe of the session,
  open to the user (medium integrity). With the service, the daemon runs as
  SYSTEM and controls the secure desktop: a program of the user can
  authorize a computer, which then also types into the windows of the
  administrator and the prompts of UAC. Restricting it would ask for the
  administrator at every authorization; it is the trust of a program that
  already runs as the user.
- "Copy here" in the Clipboards tab brings files from a computer even when
  `send_copied_files` is off there: it is asked on this computer, from one
  that shows its clipboard (`show_clipboard`) and is authorized.
- Installing a `.deb` checks the signed sums and then hands the file to
  `pkexec apt-get`: between the two the file sits in a folder of the user.
- The numbers of the sound streams are kept in memory: after its service
  starts again, a sender begins at 0, and a listener older than 0.56.0 hands
  out the same stream and key again. Update such a listener.
- The actions of GitHub itself (`actions/*`) are pinned by version; the
  others (rust-cache, rs-clippy-check, action-gh-release, SignPath) by commit.

### Builds for macOS, off for now

The runners of GitHub for macOS queue for long, and Homebrew no longer has
bottles for macOS on Intel: `brew install gtk4 libadwaita` then compiles some
50 formulae from source, for hours (the release of 1.1.1 waited six hours on
it). Until a Mac uses RustInput, the checks (`rust.yml`) and the releases
(`release.yml`) build only Linux and Windows, and a release has no zip for
macOS. The repository variable `MACOS_BUILDS` set to `on` brings both back
(`gh variable set MACOS_BUILDS --body on`); the build for Intel then gets 45
minutes, and the release goes out without it when it does not make it.

For a Mac now and then (a virtual machine on a PC is a Mac on Intel), run the
Release workflow by hand with "Also build for macOS"
(`gh workflow run release.yml -f macos=true`): it publishes a pre-release,
not the latest release, with the zips for macOS, and the build for Intel gets
5 hours.

## The pointer on Windows without a mouse (1.1.1)

Windows hides the pointer when no mouse is plugged in, and it does so also while RustInput moves it. With the mouse and the keyboard on the other computer (Linux controlling a Windows PC that has none), you could click and type on Windows but not see the pointer.

### What RustInput does

While another computer controls this one, and the pointer would be hidden, the daemon turns on **Mouse Keys**, the Windows accessibility feature. Windows counts it as a mouse, so it draws the pointer. When the control goes back, the settings are put back as they were. The code is in `input-emulation/src/windows/cursor.rs`.

* **Only while another computer controls this one**, and turned off again when it leaves.
* **Only when needed**: `GetSystemMetrics(SM_MOUSEPRESENT)` is 0, or the pointer is hidden. If the user turned on Mouse Keys already, RustInput leaves it alone and does not turn it off.
* **Nothing is saved.** `SystemParametersInfoW(SPI_SETMOUSEKEYS)` is called without `SPIF_UPDATEINIFILE`, so the user profile is not written, and nothing is broadcast. There is no icon in the notification area.

### The numeric keypad

The numeric keypad never moves the pointer. Mouse Keys is set to answer only in the Num Lock state *not* in use, and that is checked again after Num Lock is pressed and every second, so the keypad keeps typing numbers.

### The marker, after a TerminateProcess

The service ends the daemon with `TerminateProcess` (for example when someone logs on from the logon screen), so the daemon cannot put the settings back itself. A global atom `RustInput.MouseKeys.<bits>` in the window station remembers that RustInput turned Mouse Keys on, and the original bits of the user. The next daemon finds it and puts those bits back. The atom is gone at logoff.

## The screen to log on, on Linux (1.1.0)

On Windows the service runs the daemon as SYSTEM, so the lock screen and the screen to log on work (see above). On Linux the daemon is a program of the user and starts with the session, so after a reboot the other computers could not reach this one at the greeter. `rustinput login-screen enable` fixes that for **LightDM on X11** (Linux Mint, Ubuntu with LightDM, and so on). GDM and SDDM, and Wayland, are for later.

### What runs

LightDM runs two scripts as root, set in the drop-in `/etc/lightdm/lightdm.conf.d/80-rustinput.conf`:

```
[Seat:*]
greeter-setup-script=/usr/local/libexec/rustinput/login-greeter
session-setup-script=/usr/local/libexec/rustinput/login-session
```

* `login-greeter` runs when LightDM starts a greeter, with `DISPLAY` and `XAUTHORITY` of the greeter. It reads `/etc/rustinput/login-screen.conf` (root's, written by the installer: `USER=`, `EXE=` and the `PREVIOUS_*` lines below). It gives that user access to the display (`xhost +SI:localuser:<user>`), makes `/run/rustinput-login` (0700, the user's) as the `XDG_RUNTIME_DIR` of the daemon, and starts `rustinput daemon --login-screen` as the user, with a clean environment (`DISPLAY`, `HOME`, `USER`, `LOGNAME`, `PATH`, `XDG_RUNTIME_DIR`, `LANG`). The pid goes to `/run/rustinput-login.pid` and the log to `/var/log/rustinput-login.log`.
* `login-session` runs before the session starts. It stops that daemon (`TERM`, then `KILL` after 2 s; it checks that the process is a `rustinput` of that user), takes the access to the display back (`xhost -SI:localuser:<user>`) and removes the runtime folder and the pid file. The daemon of the session itself is started by the autostart entry, which `enable` also writes (the same entry the window writes for "start with the session").

Both scripts are POSIX `sh`, embedded in the program (`rustinput login-screen print-script greeter|session` prints them), and installed as root-owned 0755 files in a root-owned folder. They are separate files, not one with arguments, as LightDM's handling of arguments in these settings is not something to rely on.

**They never fail.** LightDM does not start the greeter when its setup script fails or hangs, and that would lock the user out of the computer. So the scripts have no `set -e`, guard every command, put `timeout` on what can block (`xhost`, `pgrep`, the tests of the files of the user) and exit 0. The scripts do nothing, still exiting 0, when the configuration, the user, the program or the `~/.config/rustinput/config.toml` of the user is not there (an encrypted home that is not unlocked yet), and when a daemon of that user runs already (switching user, a second greeter).

**Scripts of others.** If a `greeter-setup-script` or `session-setup-script` was already set in `[Seat:*]` (or `[SeatDefaults]`) of the files of LightDM when `enable` ran, it is written to `login-screen.conf` as `PREVIOUS_GREETER=` and `PREVIOUS_SESSION=`. Our script runs it first, as `sh -c`, and exits with its exit code, so the other script behaves as before. The files are read, not `lightdm --show-config`, which would be one more command to wait for; a file read after `80-rustinput.conf` that sets the same key still wins, and then ours does not run.

**Install and remove order.** `enable` (run through `/usr/bin/pkexec <program> login-screen install --user <name> --exe <program>`, so an administrator is asked for the password) writes the scripts and the configuration first and the drop-in last; `disable` (`... login-screen uninstall`) removes the drop-in first and then the scripts, so LightDM never points at a script that is not there. Every file is written to a temporary file and renamed. `install` and `uninstall` refuse to run unless the uid is 0, and `install` checks the user, that `--exe` is absolute, a file and named `rustinput*` (an AppImage, `RustInput-*.AppImage`, also does), and that LightDM is the display manager (`/etc/X11/default-display-manager` and `/usr/sbin/lightdm`). For an AppImage `enable` records the AppImage file, not the temporary mount that is gone after a reboot. `rustinput login-screen status` prints `enabled`, `disabled` or `unsupported`.

### The daemon of the login screen

`rustinput daemon --login-screen` is the daemon with the same configuration, certificate and authorized keys as the normal one (so the other computers see the same fingerprint), but with only the mouse and the keyboard: no clipboard, no file channel, no shared sound, no enter and leave commands, no radial menu, no update check, no change of the file manager menu. The announcement on the network follows the configuration. Its IPC socket is in the runtime folder of the login screen, not in that of the user. It ends when the X connection goes away, and `SIGTERM` ends it like Ctrl+C.

**The normal daemon ends with its X display too (X11 sessions only).** When the daemon runs in an X11 session (`XDG_SESSION_TYPE=x11`, or no `WAYLAND_DISPLAY` with `DISPLAY` set), it ends when its X connection, which worked, goes away. Without that, the daemon of a closed session lived on, kept the port, made the next greeter think a daemon runs already, and the window of the next login connected to that stale daemon. Not reaching the display at the start only logs. It is never done on Wayland, where XWayland can come and go.

**A daemon that is just ending.** If `login-greeter` finds a daemon of the user, it does not stop there and does not delay the greeter: it exits 0 at once and a background waiter looks for up to 6 s. If the daemon ended, the waiter starts the one of the login screen; if it did not (the user is logged in and switched user), it logs `a daemon of <user> runs already (a session is open), doing nothing`. `login-session` leaves a mark (`/run/rustinput-login.stop`) so that a waiter does not start a daemon after the session began.

### Security

* The user's processes can reach the greeter's display while it is up (`xhost +SI:localuser`). Anything running as that user, also from an SSH session, can read the keyboard there, which includes what other users type at the greeter. On a computer with several users only an administrator should enable it; `pkexec` already asks for an administrator.
* The daemon runs as the user, not as root, and the scripts run `rustinput` only as that user. What root runs is the two scripts, which a user cannot change (root-owned folder and files), and which read a root-owned configuration.
* The computers that may control this one are the ones in the user's `authorized_fingerprints`, as always: the other computers can type at the password prompt.

### Limits

LightDM only, X11 only. With an encrypted home (ecryptfs, an unlocked-at-login folder) the configuration of the user is not readable before login, and it does nothing. `disable` does not remove the autostart entry. After an update of RustInput that changes the scripts, turn the switch off and on again to install the new ones; they changed if `rustinput login-screen print-script greeter | cmp - /usr/local/libexec/rustinput/login-greeter` (and the same with `session` and `login-session`) says they differ. The e2e test is `e2e-tests/login-screen.sh`, which runs the embedded script without root on a Xephyr display with its test variables.

## The Windows installer

`rustinput-windows-x86_64-setup.exe`, built with Inno Setup 6 from
`build-aux/windows/rustinput.iss` by `build-aux/windows/build-setup.ps1`, holds
what the zip holds (`rustinput.exe`, the DLLs of GTK, `update-rustinput.ps1`)
and installs it per machine in `C:\Program Files\RustInput`, where
`update-rustinput.ps1` installed since 0.23.0, so it takes such an
installation over. Its `AppId` (`{8C7A4E2B-3F1D-4B6A-9E5C-2D7F1A0B6C34}`)
must never change: Windows lists the installation in Settings > Apps under
`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{AppId}_is1`, and
`update-rustinput.ps1` finds it there. It speaks the languages of RustInput
(those its Inno Setup has: all of them since 6.5) and picks the one of
Windows, asking only when Windows speaks none of them; the script is UTF-8
with a BOM, so Inno Setup reads it as such.

Before it replaces files it stops the service (`net stop`, which waits) and
ends every `rustinput.exe` (`taskkill /F`): the daemon, the windows of every
user, "Copy to RustInput". The service and the firewall are then set up by
RustInput itself, `rustinput windows-setup install [--no-service]`
(`src/windows_setup.rs`), and removed by `rustinput windows-setup uninstall`
before the uninstaller deletes the files:

- the service as `update-rustinput.ps1` made it: automatic, LocalSystem,
  started again by Windows after 5 s, 10 s and then every minute, also when it
  stops with an error of its own;
- two inbound rules of the firewall, "RustInput (UDP)" and "RustInput (TCP)",
  in the group "RustInput", for the installed `rustinput.exe` only, through
  the COM interface of the firewall (`INetFwPolicy2`). They allow the networks
  the rules of the group allowed before, else those of the rules Windows made
  for `rustinput.exe` when it asked, else private and domain networks: a user
  who allowed public networks keeps them.

`windows-setup` logs to `%SystemRoot%\Logs\RustInput\setup.log` and ends with
0, 2 (usage), 3 (service) or 4 (firewall); the installer shows a failure and
ends with 100 plus that code (Inno Setup itself uses 1 to 8). The tasks of the
installer: the service (on; off installs without it, as before 0.23.0), the
tray icon at sign-in (on, `{commonstartup}`) and a desktop shortcut (off).
Silent: `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`, `/MERGETASKS="!service"`;
an upgrade keeps the tasks chosen before. The uninstaller keeps the settings
(`%LOCALAPPDATA%\rustinput`) and removes the logs of the service unless
removing the service failed.

`update-rustinput.ps1` runs the installer of a release that has one, silently,
after keeping a copy of the installed files in `RustInput.previous`. For a
version without it (`-Version 0.23.1`), `-Zip` and `-Restore`, it first turns
the installation into one of its own (`Convert-SetupInstall`): it keeps the
files and the copy aside, runs the uninstaller, which also deletes
`RustInput.previous`, puts both back and makes the service, the rules (with
the networks the removed rules allowed) and the Start menu items itself.
`-Uninstall` runs the uninstaller. The uninstaller goes on in a copy of
itself, so the script waits until Windows no longer lists the installation
and the uninstaller is gone.

`.github/workflows/windows-install.yml` builds this version and its installer
on a Windows runner and runs `.github/windows-install-test.ps1`: 0.23.1 with
the script, the installer over it, the installer again, back to 0.23.1,
forward with `-Setup`, `-Restore`, forward again and the uninstaller, checking
the version, Settings > Apps, the service and how Windows restarts it, the
two rules and their networks, the Start menu, that the daemon runs with
administrator rights and comes back when ended, and what the uninstaller
leaves (only the settings).

## Signing the Windows files

`rustinput.exe` and the installer are meant to be signed through the free
program of SignPath Foundation for open source, by the job `windows-sign` of
`.github/workflows/release.yml`. The certificate is issued to SignPath
Foundation, which Windows then shows as the publisher. The job runs after a
release of a version (not after the pre-release of every push to `main`) and
only while the repository variable `SIGNPATH_ORGANIZATION_ID` exists:

1. it uploads `rustinput.exe` of the build and asks SignPath to sign it
   (artifact configuration `rustinput-exe`), then waits;
2. it puts the signed `rustinput.exe` in the zip and builds the installer
   again around it, then asks SignPath to sign the installer (`rustinput-setup`)
   and waits;
3. it checks both signatures and replaces the zip and the installer of the
   release (`gh release upload --clobber`), whose SHA-256 on GitHub changes
   with them; `update-rustinput.ps1` checks against the new one.

Each request waits for an approval in SignPath (3.5 and 2 hours). When none
comes in time the job fails and the release keeps its unsigned files: "Re-run
failed jobs" asks again. Only `rustinput.exe` and the installer are signed,
never the DLLs of GTK, which are not this project's.

Setting it up, once SignPath Foundation accepted the project
(https://signpath.org/apply):

- in SignPath: the project `rust-input` with the repository URL; the
  predefined trusted build system *GitHub.com* linked to it (and the SignPath
  GitHub App given access to the repository); the artifact configurations
  `rustinput-exe` and `rustinput-setup` from
  `build-aux/windows/signpath/*.xml`; the signing policy `release-signing`
  with the approval process and origin verification for the branch `main`; a
  CI user with submitter rights on that policy;
- in GitHub, Settings > Secrets and variables > Actions: the secret
  `SIGNPATH_API_TOKEN` (the API token of that CI user) and the variable
  `SIGNPATH_ORGANIZATION_ID`; `SIGNPATH_PROJECT_SLUG` and
  `SIGNPATH_SIGNING_POLICY_SLUG` only when the slugs differ from the above.

Deleting the variable `SIGNPATH_ORGANIZATION_ID` turns signing off: releases
are published unsigned again, as before, with nothing else to change.

## Priority of the daemon (1.2.0)

The daemon runs ahead of ordinary programs, so the pointer and the keys stay quick when the computer is busy.

- **Windows**: the process gets the High priority class, and is taken out of power throttling (EcoQoS), which Windows 11 applies to background programs without a window.
- **Linux**: the main thread gets nice -10. The whole input path runs on it (the daemon has a tokio runtime of one thread: capture, emulation and the network). When the user has no right to lower nice (the usual case), RustInput asks RealtimeKit (`rtkit-daemon`) on the system D-Bus, which allows it for a process in a session; RealtimeKit also sets `SCHED_RESET_ON_FORK`, so threads started later (file transfers, clipboard) keep the normal priority. With the right to lower nice, they inherit -10. At the screen to log on there is no session, so the request is refused and the daemon keeps its normal priority. The log line that starts with `priority:` tells which way it went.
- **macOS**: nothing changes.
