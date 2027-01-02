<p align="center">
  <img src="src/assets/olink.svg" width="128" alt="Olink">
</p>

<h1 align="center">Olink</h1>

<p align="center">
  <a href="https://github.com/whozdgt/Olink/actions/workflows/build.yml"><img src="https://github.com/whozdgt/Olink/actions/workflows/build.yml/badge.svg" alt="Build"></a>
  <img src="https://img.shields.io/badge/ColorOS-17%20compatible-1f8f4e" alt="ColorOS 17 compatible">
</p>

**Your OPPO, OnePlus or realme phone on Linux.** Olink speaks the phone's own
PC-connection protocol ("O+ Connect" / Device connect → PC in ColorOS), so the
phone connects **directly to Linux** over Wi-Fi: no OPPO PC app, no cloud, no
account.

**ColorOS 17 compatible** (and still works on ColorOS 16). Built and tested on
an OPPO Find X9 Ultra with Arch / CachyOS and Hyprland.

- Pair by scanning a QR code, then allow the phone on the PC; afterwards the
  phone reconnects by itself.
- Clipboard both ways (password-manager copies are never sent).
- Files and folders both ways: **Send files…**, **Send folder…**, drag and
  drop, or share to the PC from the phone.
- Phone notifications as desktop pop-ups, battery level.
- The phone screen in a window you control with mouse, trackpad and keyboard,
  or just one app while the phone stays free to use.
- On phones that support native cast text input, focus a text field in the
  cast window and use your desktop input method (e.g. Fcitx or IBus).
  Confirmed text goes directly to the phone over Wi-Fi, not via the clipboard.
- Runs in the tray and starts with your login, using ~35 MB in the
  background: the window (a web view) only exists while it's open.

<p align="center">
  <img src="docs/screenshots/midnight.png" width="49%" alt="Olink in the Midnight theme: black, with every word in green">
  <img src="docs/screenshots/classic.png" width="49%" alt="Olink in the Classic theme: light, with square corners">
</p>

## Install

### Arch / CachyOS

```bash
git clone https://github.com/whozdgt/Olink && cd Olink/packaging/arch
makepkg -si
```

Uninstall with `sudo pacman -R olink`.

### Ubuntu 26.04 (amd64)

In GitHub Actions, open a successful **Build** run and download the
`olink-ubuntu-26.04-amd64` artifact. Extract it, then install the package
with `sudo apt install ./olink_<version>_amd64.deb` (replace `<version>` with
the version in the filename). A SHA-256 checksum is included.

### AppImage (any distribution)

Download `Olink-<version>-x86_64.AppImage` from
[Releases](https://github.com/whozdgt/Olink/releases), make it executable and
run it. Or build it yourself:

```bash
npm install
scripts/build-appimage.sh
# → dist/Olink-<version>-x86_64.AppImage  (needs patchelf)
```

The script keeps your home path (and so your username) out of the binary.

Runtime needs: WebKitGTK 4.1, GTK 3, libayatana-appindicator, GStreamer with
the good/bad plugins, libnice and gst-libav (phone screen), wl-clipboard and
xclip, libnotify, xdg-desktop-portal.

An AppImage can't install these for you. Clipboard sharing needs both
clipboard tools:

```bash
sudo apt install wl-clipboard xclip      # Debian, Ubuntu, Mint, Pop!_OS
sudo dnf install wl-clipboard xclip      # Fedora
sudo pacman -S wl-clipboard xclip        # Arch, CachyOS, Manjaro
sudo zypper install wl-clipboard xclip   # openSUSE
```

GNOME, and KDE Plasma 6.5+ with most distributions' wl-clipboard, don't let
apps watch the Wayland clipboard, so there Olink notices what you copy through
xclip. If clipboard sharing can't work, Olink says what's missing in a
notification.

### Firewall

The phone connects in to TCP 10150-10152, 46888, 46890 and 46892, and the
phone screen uses UDP 46900-46999 ([what each port is for](ARCHITECTURE.md#ports)).
With ufw (the package installs a profile):

```bash
sudo ufw allow Olink
```

## Using it

Open **Olink**, then on the phone go to **Settings → Device connect → PC**
and scan the QR code. Olink asks whether to allow the phone; only allow it if
you just scanned the code.

Saved phones are shown even before the network is ready. The pairing QR code
appears once Olink has a local network address; it does not wait for Bluetooth.

Closing the window keeps Olink in the tray (the phone stays connected);
**Quit** in the tray menu ends it. **Settings**, in the bar at the
bottom: theme and background, screen quality, swipe or scroll for the
touchpad, notifications, clipboard sharing, start on login.

Under **Settings → Phone screen**, **Cast audio gain** boosts only cast
audio, from 100% to 200%, with peak compression. It applies to the next cast.
The cast window initially fits the video without stretching or cropping.

## Themes

Olink follows your desktop's light or dark setting, using the two themes of
its sister app [Streamline](https://github.com/whozdgt/streamline):
**Midnight** when dark (black, every word in the accent green, rounded
shapes) and **Classic** when light (square corners, black text). Settings
can keep one theme all the time, and switches the background between
**Liquid glass** and **Plain**.

## Security

The QR code carries no secret, so pairing always needs your OK on the PC.
After that the link uses the phone's own encryption (UKey2 pairing, AES-GCM),
replays are refused, and nothing the phone sends is ever run or shown as
HTML. See the security notes in [PROGRESS.md](PROGRESS.md) for what was
reviewed, what was fixed and the protocol's own limits.

## Development

```bash
npm install
npm run tauri dev                  # run from source
cd src-tauri && cargo test         # unit tests
cargo test -- --ignored live_      # rogue-pairing test against the running app
OPLUS_DEBUG=1 npm run tauri dev    # also log raw protocol dumps
```

`olink net-probe pair` runs the phone server in a terminal (the QR is written
to `$XDG_RUNTIME_DIR/olink/pairing-qr.svg`). UI work: see [UI.md](UI.md).

## Docs

- **[ARCHITECTURE.md](ARCHITECTURE.md)**: how a connection comes up, the code map, the ports.
- **[PROGRESS.md](PROGRESS.md)**: what works, how, and the security review.
- **[SCP.md](SCP.md)** and **[CRYPTO.md](CRYPTO.md)**: pairing, the secure channel and its crypto.
- **[CAST.md](CAST.md)**: the phone screen (ODMF signalling, WebRTC, UIBC input).
- **[PROTOCOL.md](PROTOCOL.md)**: file transfer.
- **[PAIRING.md](PAIRING.md)**: the research log, from the Windows app's logs to the phone's own code.
- **[UI.md](UI.md)**: the window's page, commands and events.

## Licence

MIT, see [LICENSE](LICENSE).

The phone's name is set in TeX Gyre Heros Bold ([GUST Font License](src/fonts/TeXGyreHeros-LICENSE.txt)).
The phone pictures are Olink's own renders of generic phones, not of real models.
Click the phone in the app to change its colour or use your own picture.

## Legal

Reverse-engineering for interoperability is broadly permitted (EU Software
Directive; UK CDPA s.50B; US DMCA §1201(f)). This is a clean-room re-implementation
from observed behaviour and public standards. Do not redistribute OPPO's binaries,
code, bundled certificate, or trademarks/assets. Olink implements Google's open
UKey2 protocol itself, in Rust; it doesn't include Google's code. Not legal advice.

OPPO, OnePlus, realme, ColorOS and O+ Connect are trademarks of their owners.
Olink is an independent project and isn't affiliated with or endorsed by them.

### Desktop shortcuts and drag and drop

Use `olink send` to open the native file picker, or pass local paths with
`olink send "/path/to/a file" /path/to/folder`. The background service must
be running and a phone connected. Use `olink cast` for the phone control window
and `olink status` for the current connection and transfer state.

[Omarchy bar integration](integrations/omarchy/README.md) adds a drop target,
battery and transfer progress, and shortcuts to the picker and phone controls.
