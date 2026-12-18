Your Mac's screens in the Steam Frame: the Mac's own display plus up to six virtual monitors,
placed anywhere in your room.

**Downloads**
- `Frame-Display-…-mac.dmg`: the Mac menu bar app (macOS 14+, Apple Silicon and Intel). It isn't
  notarized: after copying it to Applications, run
  `xattr -dr com.apple.quarantine "/Applications/Frame Display.app"` once.
- `Frame-Display-…-steam-frame-installer.sh`: the headset app. Download it on the Frame, then
  in a terminal run `bash ~/Downloads/Frame-Display-v*-steam-frame-installer.sh`. It can add
  Frame Display to your Steam library too. Open it from the SteamVR dashboard's **+** menu; to
  have it start with SteamVR, turn on Settings → Start with SteamVR in its menu.
- `frame-display-…-steam-frame.tar.gz`: the same headset files, to unpack by hand.

Install both from the same release. See the README for setup and the controls.
