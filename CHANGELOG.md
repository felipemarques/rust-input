# What's new in RustInput

What changed for you in each version, newest first. RustInput shows the part of its own version once, the first time
its window opens after an update.

Writing an entry: a `- ` line per change people will notice, in plain words, under the version it comes with; code
between backticks. Each change is translated like the texts of the program: `cargo run -p rustinput-i18n --example
update-po` puts it in `po/` (context `changelog`), and the window shows it in the language of the windows.

## 1.2.0

- Mouse and keyboard stay quick when the computer is busy: RustInput now runs with high priority on Windows and Linux.

## 1.1.1

- Windows without a mouse plugged in: the pointer now shows while another computer controls it. RustInput turns on Mouse Keys for that time, which Windows counts as a mouse, and puts it back as it was afterwards.

## 1.1.0

- Linux with LightDM, such as Linux Mint: RustInput can now work at the screen to log on. Turn on "Also at the login screen" in Preferences, which asks for the administrator password once: after a restart, the other computers move the pointer and type the password here before anyone logs on. There only the mouse and the keyboard are shared, and your own RustInput takes over when you log on.
- Linux on X11: RustInput now ends with the session, so logging on again, or the screen to log on, starts it afresh instead of finding the old one still running.

## 1.0.0

- RustInput 1.0.0, the first stable version: the whole program was reviewed for bugs, performance and security, and fixed in versions 0.67.0 to 0.72.0.

## 0.72.0

- Security review: a file offered with an impossible date no longer stops the service; what a transfer left out is limited and shown as plain text; an empty offer is refused; and two transfers that arrive at the same moment with the same number get folders of their own.
- Names, versions and messages that come from other computers, including those listed under "On this network", are shown as plain text and can no longer put links or formatting in the window.
- A key, a button or a scroll out of range sent by another computer is ignored instead of stopping the service on Wayland or X11; very large scrolls are limited.
- Windows: a key let go right after Windows refused the input (as when a window of the administrator opens) is no longer lost, and an unknown key no longer fills the log.
- An arrangement received from another computer has at most 32 computers and adds only computers already authorized here; locking, identifying and arranging go only to a computer whose certificate is known.
- A flood of connection attempts from strangers no longer slows the mouse and the keyboard nor fills the log; on Windows the log of the service starts a new file at 10 MB.
- Strangers can no longer use up the pairing code attempts of everyone, nor take over or hide a computer listed under "On this network".
- Updating on Windows protects the folder of the program before installing the service and checks that the signature is of the version being installed; the self-update refuses oversized answers and gives up after 30 minutes.
- The `send_files` tool of the MCP server refuses hidden files and folders, such as `.ssh`.

## 0.71.0

- Scrolling from Windows into Linux follows the touchpad and the wheel: a light touchpad scroll no longer jumps a whole notch at every move, and a fast spin of the wheel scrolls as far as it should.
- Scrolling with a touchpad from a Mac or from Wayland into Windows goes as far as it should; it went about 8 times too little.
- Windows: a key or a button let go while many movements are coming at once is no longer lost, which left it held on the other computer.
- `rustinput status --waybar` no longer prints without end when the service is newer than the command.
- The configuration file is written in one step, so whoever reads it at that moment never finds it empty, and a change saved by an editor that replaces the file is noticed too.
- Less processor while the mouse moves: on Linux the raw movements are read only while the pointer can leave for another computer, and on Windows the movements of the other computer are injected together.

## 0.70.0

- When sending to another computer fails and a new connection to it is made right away, the end of the old connection no longer closes the new one, which made the mouse come back and the connection start over.
- A short stall of the network, up to 3 seconds, no longer lets go of the keys held and drops the other computer; before, 1 second was enough.
- Finding the computers on the network no longer keeps a processor core busy after an error of the network.
- An event that arrives late for a computer just removed from the list no longer stops the RustInput service.
- The monitors of this computer are read at most every 5 seconds, and when the window shows the arrangement, instead of at every question of another computer.

## 0.69.0

- When the RustInput service does not start, the window gives up after 10 seconds; before, an invisible RustInput could stay waiting forever, and opening RustInput again showed nothing.
- The window keeps working when the service sends something it does not know (right after an update, say); before, it closed.
- Quitting RustInput no longer hangs on a service that does not stop: after 5 seconds it is ended.
- The switches "The whole edge" of the arrangement are no longer rebuilt under the pointer while they are clicked.
- The window uses less processor while it is hidden or minimized, and the clipboard history shows its images without decoding them again at every change.

## 0.68.0

- Files: deleting a large received folder, or canceling a transfer, no longer holds up the mouse and the keyboard while the files are removed.
- Files: with nothing being transferred, RustInput no longer goes through the list of past transfers four times a second, which used processor with a long list.
- Files: sending more than a million items stops right away with the same message, instead of after going through all of them.
- Clipboard: what was copied is read again only after a new copy, not every 2 seconds for the Clipboards tab and for each other computer; an image too large for the history is no longer converted just to be left out.
- Clipboard: when the last confirmation of a copy is lost on the way, the other computer no longer reports a failure after 5 seconds.

## 0.67.0

- Sound: when the speakers or the microphone of the computer that listens stop working, RustInput tries them again every 10 seconds instead of hundreds of times a second, and the message about it goes away once the sound plays again.
- Sound: when another program holds the port for listening, RustInput tries again every 10 seconds; before, it gave up until it was restarted.
- Sound: the sending goes on when the address of the computer that listens changes between IPv4 and IPv6.
- Sound: listening uses less processor while nothing plays.
- "Identify monitors" works again after a failure while showing the numbers; before, it did nothing until RustInput was restarted.

## 0.66.1

- When the other computer goes to sleep or is switched off, RustInput no longer keeps a processor core busy until it comes back; the connection is closed after 10 seconds.

## 0.66.0

- Windows: the windows of RustInput open centered on the screen with the mouse pointer, as on Linux; before, they opened near the top left corner of the main screen.

## 0.65.1

- Linux: the first time a window of RustInput opens it is centered too; with 0.65.0 it could open off center, toward the bottom right of the screen.

## 0.65.0

- Linux: the windows of RustInput open centered on the screen with the mouse pointer; with Cinnamon, a window shown again from the system tray no longer opens with its title bar under a panel.

## 0.64.0

- Shared sound: the computer that sends can send its microphone too (Preferences > Sound > Send my microphone too), mixed with its sound: with the other computer putting the sound into a microphone, an AI, a call or a recording there hears the sound and the voice of this computer. Off by default.

## 0.63.0

- Shared sound: the computer that listens can put the sound of the others into a microphone of its own instead of its speakers (Preferences > Sound > Put their sound into a microphone here), for calls, streams and recordings in other programs, and the computers that send keep playing it. Linux makes the microphone "RustInput" by itself; Windows needs the free virtual audio cable VB-CABLE, whose "CABLE Output" is then the microphone.

## 0.62.0

- The icon in the system tray can be hidden (Preferences > Appearance > Show the icon in the system tray): RustInput keeps running, closing its window only hides it, and opening RustInput again from the applications menu or the Start menu shows the window.

## 0.61.0

- Windows: "Update now" installs only files whose signature the installed RustInput checked, as on Linux; before, it trusted the checksum that GitHub tells, which does not show files replaced in a release.

## 0.60.0

- Windows: with `login_screen = false` in the configuration, RustInput runs for an administrator without administrator rights, like the other programs of the user, so windows of programs run as administrator are out of its reach then (by default, working at the lock screen, they are not).
- Windows: the installer always installs into Program Files, and the folder of RustInput can only be changed by the administrators (the service runs what is in it).

## 0.59.0

- Someone on the network without authorization can no longer keep your computers from connecting by starting connections and never finishing them, nor fill the memory of RustInput or the list of computers found on the network.

## 0.58.0

- Files: an offer whose sizes do not add up, or of more than a million items, is refused; before, one could get past the check of the free space and fill the disk, or freeze RustInput for hours.
- Files: inside a folder you send, a link to a file outside that folder is left out (and said so); a link you pick yourself is still sent.
- Files: a transfer kept to go on with, put aside by a new one, shows up as interrupted, so you can remove it.

## 0.57.0

- A computer switched off in the list can no longer switch itself back on by sending an arrangement, nor look at or take the clipboard of this one, lock its screen or show the numbers of its monitors.
- Removing the authorization of a computer now ends its connections at once: before, the connections it already had went on (mouse, keyboard, clipboard and files) until it disconnected by itself.

## 0.56.0

- Shared sound: the computer with the headphones hands out a new key every few seconds, so a computer that starts sending again never reuses one. Before, someone capturing the network could decode or forge parts of the sound in that case; a sound recorded on the way can no longer be played again either.

## 0.55.0

- Linux: "Update now" installs only the signed files of the version it announces, newer than the running one: the signed files of an older version can no longer be put in their place to bring that version back.
- Linux: RustInput started from the terminal of another AppImage no longer takes that AppImage for its own (an update could have replaced it).

## 0.54.0

- The connection for mouse, keyboard and clipboard now takes only its modern encryption (AES-GCM): an older and weaker kind it still allowed, never used in practice, is refused. Lan Mouse and older versions of RustInput still connect.

## 0.53.0

- A computer switched off in the list of connections can no longer control this one either (it could before): switched off, neither controls the other, and it does not fill the clipboard of this one or get its sound. Its window says that this computer switched it off.

## 0.52.0

- The sound of every computer in the headphones of one: switch on "Hear the other computers here" in Preferences on the computer with the headphones. The others send it their sound, encrypted, with their speakers silent meanwhile; each one has its volume and mute there.

## 0.51.0

- Linux: "Update now" downloads the new version, checks the signature of its release and installs it in place of this one; it runs after "Restart now". AI agents can do it too (apply_update).

## 0.50.0

- An AI agent (Claude Code, Claude Desktop or any MCP client) can see where the mouse and keyboard are, move them, send files and look for a new version: `claude mcp add rustinput -- rustinput mcp`. It can never authorize a computer, type or read a clipboard.

## 0.49.0

- Português (Portugal): the windows, the menus, what is new and the installer for Windows also speak the Portuguese of Portugal.

## 0.48.0

- After an update, the window shows what is new, once.
- The list of computers shows the version of RustInput each one runs, and says when one is older than this one.

## 0.47.0

- Linux: "Start RustInput with the session" in Preferences starts it without its window when you log in.

## 0.46.0

- `rustinput status`, `rustinput go <computer>` and `rustinput home` from a terminal, and `rustinput status --waybar`
  for a module of Waybar.

## 0.45.0

- Search the copies: above the cards of the Clipboards tab, it looks into the history of every computer at once.

## 0.44.0

- The clipboard only when you ask: switch off "Bring the clipboard along with the pointer" in Preferences, then
  AltGr + right Shift + C takes it to the computer the pointer is on, or brings the one of the computer it came from.

## 0.43.0

- The tray icon shows where the mouse and keyboard are (a blue sign while they are on another computer), and its menu
  moves them to any computer.

## 0.42.0

- Keyboard shortcuts: AltGr + right Shift + 1 … 9 goes to that computer, + 0 back here; the right Shift held for
  3 seconds always brings the pointer back. They are in Preferences.

## 0.41.0

- A computer paired with one of yours is offered to the others, which ask once whether to authorize it too.
- Names of other computers can no longer hide characters that turn the text around.

## 0.40.0

- On this network: the Computers tab finds the other computers running RustInput nearby and adds them with one click.
  Off until you switch on "Show this computer to the others", on each computer.

## 0.39.0

- The transfers window says what did not go or come, and why: links to folders, files that changed or went away while
  they were sent (the rest goes on), names not allowed on the other system.

## 0.38.0

- Large copies that come along with the pointer ask first (over 1 GB, in Preferences).
- A transfer that does not fit on the other computer is refused before it starts, with the sizes.

## 0.37.0

- A transfer cut off by the network, a restart or a computer turned off goes on from the byte where it stopped.

## 0.36.0

- "Clipboards" in the radial menu opens the Clipboards tab.

## 0.35.0

- The history of the clipboard of every computer, in memory only: bring back any copy of any computer.

## 0.34.0

- The Clipboards tab shows what every computer copied, and "Copy here" brings it.
