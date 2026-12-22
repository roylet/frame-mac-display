# Frame Display

Your Mac's screens in the **Steam Frame**, like Vision Pro's Mac Virtual Display. It mirrors the
Mac's own display and adds up to six extra *virtual* monitors that macOS treats as real displays.
You can place each screen anywhere in the room and it stays there.

There are two parts, both written in Rust: a menu bar app on the Mac (`mac/`) and a SteamVR overlay
app on the headset (`frame/`), sharing a wire protocol (`crates/proto`).

> Frame Display is an independent project. It is not made by, endorsed by or affiliated with
> Valve or Apple. Steam, SteamVR and Steam Frame are trademarks of Valve; Mac and macOS are
> trademarks of Apple.

## Install

The Mac app comes from the [latest release](../../releases/latest); the headset app installs with
one command. Keep both on the same release.

### Mac (macOS 14 or later, Apple Silicon or Intel)

**With Homebrew (easiest):** this builds the app on your Mac, so macOS doesn't block it.

```bash
brew tap roylet/tap && brew trust --tap roylet/tap
brew install frame-display
ln -sfn "$(brew --prefix)/opt/frame-display/Frame Display.app" /Applications/
```

Then carry on from step 3 below. After `brew upgrade frame-display`, macOS forgets the app's
permissions. Clear them with `tccutil reset ScreenCapture io.github.roylet.frame-display` (and the
same with `Accessibility`) and allow them again.

**Or from the release download:**

1. Open `Frame-Display-…-mac.dmg` and drag **Frame Display** to Applications.
2. The app isn't notarized, so clear the download flag once:
   `xattr -dr com.apple.quarantine "/Applications/Frame Display.app"`
3. Open it. A screen icon appears in the menu bar.
4. Allow the permissions macOS asks for:
   - **Screen Recording:** to stream your screens.
   - **Local Network:** so the headset can find the Mac.
   - **Accessibility:** for clicks from the headset. Use the menu's *Allow Clicks from the
     Headset…* item.

   After updating the app, macOS may ask for these permissions again.

### Steam Frame

On the headset, open a terminal (**Konsole**, in desktop mode), paste this line and press Enter:

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/roylet/frame-mac-display/main/packaging/frame/get.sh)
```

That's it. It downloads the latest release, checks it against GitHub's checksum and installs
it. Everything goes into your home folder; the system isn't touched. At the end it offers to
add **Frame Display** to your Steam library (with artwork). That restarts Steam, so VR goes away
for about a minute.

[`get.sh`](packaging/frame/get.sh) is short: read it first if you like. If you'd rather not run
a script from the internet, download `Frame-Display-…-steam-frame-installer.sh` from the
[latest release](../../releases/latest) and run `bash` on it instead.

**Updates:** the app checks for a new release every few hours. When there is one, the menu's
**Settings** row turns green; open it and tap **Update to …**. The app installs the update and
restarts by itself (tap **Connect** again afterwards). Update the Mac app from the same release
too. Running the one-line command again also updates.

**Opening it:** open the SteamVR dashboard, click **+**, then **Frame Display**: it starts and
shows its menu (while it runs, the same brings its menu in front of you). To have it start by
itself whenever SteamVR starts, turn on **Settings → Start with SteamVR** (off for a new
install; the installer's `--autostart` turns it on too, and updates keep the setting). On the
Mac, tick **Open at Login** in the menu so its side is always there too. To close Frame Display,
tap the × next to Connect in its menu.

- **Steam library entry later:** run the command again with `--steam-library` at the end.
- **Uninstall:** run the command with `--uninstall` at the end (`--uninstall --purge` also
  forgets the screen layout). Remove the library entry in Steam (Manage → Remove non-Steam game).

## Security: use it on a network you trust

The connection between the headset and the Mac is encrypted, but **it isn't paired or
authenticated yet**. Any device on the same network that runs the headset app can find your Mac
and connect to it. It would then see the screens you share, and if you allowed Accessibility, it
could also click and type on them. Until pairing exists:

- Use Frame Display only on a network you trust (your home network, not a café, hotel, office or
  dorm network).
- On other networks, use **Turn Off** in the Mac's menu (the Mac then stops advertising itself and
  refuses connections), or quit the app.

The headset app also asks GitHub (api.github.com) for the latest release every few hours, to
offer updates. Nothing about you or your screens is sent.

Both devices need to be on the same network. For the smoothest picture, connect the Mac by
Ethernet and keep the headset on 5 or 6 GHz Wi-Fi.

## Using it

**The menu in VR** opens in front of you when the app starts; once you connect, it moves to
where you left it in that session. Drag its header (the grip dots)
to move it; the × next to Connect turns the app off (start it again from the dashboard's + menu).
It opens while you point at it and folds down to one line
when you point away, and fades while the laser is elsewhere (**Settings → Menus** keeps it
solid); folded, it shows the headset's battery (+ while charging). Lost it? Dashboard → **+** → **Frame Display** brings it in front of you.
Everything is done with the laser: the controller buttons on their own (pointing at nothing)
don't reach the app.
- **Computer:** the Macs found on your network.
- **Session:** a saved setup: where every screen goes, plus how many virtual displays the Mac
  has and which are portrait (and where the menu goes: it goes back there whenever the session
  starts). The main page shows the one picked; tap it for **Sessions**, the
  whole list (this play space's first, then the unlinked ones, then other spaces'). Pick one, or
  **New session**, then **Connect**. Tapping another session while connected switches to it.
  The pencil renames a session; × deletes it (tap twice, or confirm if it belongs to a play
  space).
- **★ Play spaces:** star a session to link it to the SteamVR play space you're standing in.
  Whenever you enter that space, the session opens by itself with everything where it was in
  the real room, also after the headset slept or restarted. Star another session in another
  space, and walking between them switches. Point at a star to see what tapping it does.
  - Starring needs a play space you're inside (unstarring works anywhere).
  - One session per space: starring another one there asks before it takes the star over.
  - SteamVR needs a moment to recognise a space (look around), and only knows ones you've set
    up. It has no names for them, so the menu numbers them.
  - Opening a linked session somewhere else arranges it around you, without changing how it's
    arranged in its own space.
  - If you set a space up again (draw a new boundary), SteamVR makes it a new space; its
    session moves to it by itself (SteamVR's tracker log says which space the new one
    replaced). If the screens aren't where you want them, arrange them once.
  - After you disconnect by hand, entering a space only picks its session: tap **Connect**.
- **Full immersion:** switches it on and off. While it's on, its panel hangs under the menu with
  the looks (drawn ones, built-in photos, and photos to download, by tab), **+ Zone**,
  **Manage** and **Exit**, **Turn the view**, and **Peek zones** for their settings.
  - **Turn the view:** the screens, peek zones and menu hide so you see the whole view. Point
    at it, hold the trigger and drag it round you, or push the thumbstick left or right; then
    **Done**. Each look keeps its own turn (**Reset** puts it back to opening with its best
    view ahead of you).
- **Bring to me:** every screen comes back in front of you, if any got lost.
- **Move all:** hold it and drag: the screens, peek zones and the menu move together, like the
  move-all button under a screen.
- **Presets:** Wrap around, Flat wall, Two rows, Side stacks, Overhead. Each adapts to how many
  screens you have, with the Mac's display in the middle. While a preset is on, adding or
  removing a screen re-arranges them; moving one yourself switches back to arranging by hand.
- **Settings:**
  - *Mac:* show the Mac's own display, the number of virtual displays, resolution and quality.
  - *Headset:* control bars fading or always shown, menus fading (on by default) or always
    shown, theme, starting with SteamVR (off by default), **Play areas** (below), and **Off
    when taken off** (on by default): take the headset off for 10 seconds and it disconnects,
    so the virtual displays go away, their windows move back to the Mac's screens, and the
    Mac's own screens come back on. Put it back on and it reconnects to the same Mac and
    session. A quick lift of under 10 seconds changes nothing.
  - *App:* the version, and **Update to …** when a new release is out.
- **Play areas** (Settings): SteamVR keeps more than one play area on this Frame, but Steam has no
  way to remove one. This page lists them (by their session's play space, or when they were set
  up, with their size) and × removes one after asking. Not the one you're in. It backs up
  SteamVR's file first, and **Put back the last one removed** undoes it (the session starred
  there gets its star back too). SteamVR takes up to a minute to let go of a removed one.
- **Theme:** *Auto* follows the Mac's light or dark mode while connected, otherwise the
  headset's own preference, otherwise the time of day (dark from 7 pm to 7 am). Or pick
  *Light* or *Dark*.

**Peek zones** (Full immersion panel → **Peek zones**): see your real keyboard and mouse without taking the
headset off. Add a zone and place it over your keyboard (or mouse). Point the laser at a zone to
work on it: four curved handles appear at its corners and a × below it.
- **Move it:** hold the trigger on the zone and it moves and turns with your hand, like holding a
  tablet; let go to drop it at that angle. While you hold it, the thumbstick pushes it further
  away or pulls it closer. Without holding, the thumbstick slides it (on a zone lying on the
  desk, up moves it away from you).
- **Resize it:** pull a corner handle; the opposite corner stays put.
- **Remove it:** tap × twice.

Look at a zone for a moment and Room View comes on, so you see the room; look away and it goes
off again (only if a zone turned it on). While Room View is on, each zone shows a faint outline
(the **Outlines** setting turns it off). Zones are saved with each session, and **Bring zones to
me** puts lost ones back in front of you.
Room View is switched by pressing the dashboard's Room View button through Steam's local debug
port (127.0.0.1:8080, open on the Frame). Test it with `frame-display peek` (shows the state) or
`frame-display peek on|off`; `frame-display peek gaze` prints where you're looking relative to
each zone for 30 s.

**Leaving your play space:** step over its boundary and the screens, the peek zones and Full
immersion's surround all hide, so you see the real room. The menu hides too, and comes to Steam
every time you open it, wherever that is: under Steam's bar (beside a Steam desktop window), with
the restore icon next to it (also after you've brought the screens out with you). Step back in and everything is where it was. To have the screens with you out there,
tap the icon (or **Bring to me**); to be immersed out there, switch immersion off and
on again. `frame-display steamwin` prints which Steam windows are open and where (read-only).

**Headset only:** while **Show Mac Display in Headset** is on and the headset is connected,
the Mac's own screens go dark: external monitors and Sidecar are disconnected as if unplugged,
and the built-in screen is blacked out (it's the one you see in the headset). The menu bar shows
"Headset only". Everything comes back when the headset disconnects, the option is turned off,
or the app quits.

**Mac menu bar:**
- **Session:** switch the headset to another of its saved sessions, or start a new one (while
  connected).
- **Turn Off / Turn On:** while off, the Mac doesn't show up on the network and the headset
  can't connect (the menu bar icon is dimmed). It stays off until you turn it back on.
- **Show Mac Display in Headset:** mirrors the Mac's own screen.
- **Virtual Displays:** sets how many extra monitors there are (0–6).
- **Resolution and Quality:** set the picture size and the stream's quality.
- **Open at Login, Show Log.**

**In VR,** point the laser at a screen to use it as a mouse (trigger clicks, the thumbstick
scrolls). Under each screen is its control bar, faded almost to nothing until you point at it. Point at a button to see what it does; under that, a hint shows the thumbstick on the bar: up/down resizes, left/right curves. Its buttons, from left to right:

| Button | What it does |
| --- | --- |
| **− / +** | Standard sizes (24″, 27″, 32″, 43″, 55″…), so screens are easy to match. The thumbstick on the bar resizes one inch at a time; the size shows while you resize. |
| **Grip** (long lavender bar) | Hold and move the screen. It turns with your controller. |
| **Turn** (aqua) | Hold to turn the screen in place. |
| **Stick move** (sage) | Hold the trigger on it, then push the thumbstick: left/right slides the screen around you, up/down raises or lowers it. |
| **Reset** (orchid, a 2×2 grid) | Lays every screen out again with the preset that's set, or the last one you picked (Wrap around if none). |
| **Move all** (sky) | Hold to move every screen and peek zone together. Tap twice to lay them out in a neat row. **Re-align:** hold it without moving your hand and push the thumbstick to nudge everything a few millimetres at a time (left/right: sideways; up/down: further/nearer). Use it when the headset's tracking has shifted things a little after it wakes. |
| **Tuck away** (lavender) | Every screen hides; a small icon stays where the button was. Tap the icon to bring them back exactly where they were; hold and drag it to move it. |
| **Rotate** (peach) | Portrait / landscape (virtual displays). |
| **Add** (mint) | Adds a virtual display next to this one. |
| **×** (pink) | Removes this virtual display (tap twice). |

- **Numbers:** while you move screens, each shows its number.
- **Mouse between screens:** the Mac arranges its displays the way the screens sit around you, so
  the mouse crosses from one screen to the next where they meet.
- **Saved placement:** the layout is saved per Mac. Recentering (holding the Steam button) never
  moves your screens. The Frame's tracking can still shift everything by a few centimetres when
  it re-finds its place in the room (after it wakes, say); its SteamVR runtime has no spatial
  anchors to pin things to the room, so use Move all's re-align to put them back.

## How it works

```
Mac (frame-display-mac)                          Steam Frame (frame-display)
 CGVirtualDisplay ×N + main display              SteamVR overlays (OpenVR), one per display
 ScreenCaptureKit → VideoToolbox HEVC     ─QUIC─►  iris hardware decoder (V4L2) → DMABUF
 input injection (CGEvent), arrangement  ◄───────   → Vulkan → SetOverlayTexture
 Bonjour (_framedisplay._udp)                       laser → mouse events
```

- **Video:** low-latency HEVC in unreliable QUIC datagrams. A lost frame is dropped and the
  headset asks for a keyframe; it never waits for a retransmit.
- **Slow connections:** the Mac watches how much video is waiting to be sent, lowers the bitrate
  and skips frames before they pile up, and raises it again when the link is clear. Meanwhile the
  screen you look at (eye tracking, or head direction without it) gets most of the bandwidth and
  the others drop to 15 fps. Only which screen you look at is sent to the Mac. On a good
  connection every screen has full quality.
- **Measured on the Frame (1080p HEVC):** hardware decode ~1.5 ms, zero-copy Vulkan NV12→RGBA
  ~0.7 ms, a steady 90 fps per overlay.

## Development

```bash
cargo test -p proto -p frame-display                      # on the Frame (or any aarch64 Linux)
cargo test -p proto -p frame-display-mac                  # on a Mac
./packaging/frame/install.sh                              # build from source and install (Frame)
packaging/mac/bundle.sh                                   # build "target/Frame Display.app"
cargo run -p frame-display -- selftest --gpu              # Frame video pipeline, no VR needed
```

Logs:
- **Mac:** `~/Library/Logs/Frame Display.log`
- **Frame:** `journalctl --user -u frame-display`

**Releases are automatic:** every push to `main` builds the `.dmg` and the Frame installer and
publishes them as a GitHub release. The version is the one in `Cargo.toml` if it hasn't been
released yet, otherwise the next patch number (0.4.0, 0.4.1, …); set a new version there to
start a new series. Put `[skip release]` in a commit's first line to push without releasing.

## License

MIT (see `LICENSE`). Bundled third-party files keep their own licences:
- `frame/openvr/`: Valve's OpenVR C header (BSD-3-Clause, see its LICENSE).
- `frame/assets/NotoSans-Bold.ttf`: Noto Sans (SIL Open Font License, see
  `NotoSans-LICENSE.txt`).
- `frame/v4l2-headers/`: Linux kernel UAPI headers (GPL-2.0 WITH Linux-syscall-note, see its
  README).
- `frame/camgrab/vendor/`: code from Frametop and FrameEyeCameraFeed (MIT, see the LICENSE
  files there).
