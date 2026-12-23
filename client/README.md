# TailRemote Viewer for Linux

A small native app for viewing and controlling computers that run TailRemote. It is written in Rust, draws its own interface with OpenGL, and is one file of about 4 MB. The hosts need no changes.

<p align="center">
<img src="assets/docs/hub.webp" width="49%" alt="The list of computers, with a picture of the last session" />
<img src="assets/docs/session.webp" width="49%" alt="A remote desktop in a window" />
</p>

## Features

- Finds computers on your tailnet and on the local network by itself. Addresses and TailRemote links also work.
- H.264 and HEVC video, decoded by the graphics card through VA-API when possible.
- Sound, and shared text clipboard.
- Optionally sends Super, Alt+Tab and other system shortcuts to the remote. In full screen it always does.
- Switches between displays. Virtual displays are matched to your screen.
- Reconnects after network trouble.
- Runs on Wayland and X11, in English and Swedish.

File transfer, HDR, touch gestures and adding virtual displays are not supported yet. The browser viewer can do those.

## Install

### Ubuntu 24.04, Debian 13 and later

```sh
make deb                 # Needs the packages listed below
sudo apt install ./target/deb/tailremote-viewer_*.deb
```

`apt` brings in everything the viewer needs, and `sudo apt remove tailremote-viewer` removes it. The [Build Linux Viewer](../../../actions/workflows/build-client.yml) workflow also builds the package.

### From source

Building takes Rust 1.89 or later and OpenSSL's development files:

```sh
sudo apt install libssl-dev pkg-config        # Debian, Ubuntu
sudo pacman -S --needed openssl pkgconf       # Arch
sudo dnf install openssl-devel pkgconf        # Fedora

cd client
make
sudo make install        # PREFIX=/usr/local by default
```

When it runs, the viewer uses these libraries from the system:

| Library | For | Without it |
| --- | --- | --- |
| FFmpeg 5 to 8 (`libavcodec`) | Video and sound | Sessions cannot start |
| `libEGL` with OpenGL ES 3 | Drawing | The app does not start |
| `libva` and a driver for your graphics card | Hardware decoding | The processor decodes |
| `libpulse-simple` (PulseAudio or PipeWire) | Playing sound | No sound |
| `tailscale` | Finding computers on the tailnet | Enter addresses by hand |

## Use

```sh
tailremote-viewer                                        # The list of computers
tailremote-viewer my-mac.tail1234.ts.net                 # Connect right away
tailremote-viewer "http://192.168.1.20:7442/?token=…"    # LAN / VPN mode, with the link from the host
```

| While connected | |
| --- | --- |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>Shift</kbd> <kbd>F</kbd> | Full screen. Move the pointer to the top edge for the controls. |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>Shift</kbd> <kbd>M</kbd> | Sound on or off |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>Shift</kbd> <kbd>D</kbd> | Statistics |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>Shift</kbd> <kbd>Q</kbd> | Disconnect |

For Macs there is also a button that makes Ctrl act as ⌘.

Linux hosts do not announce when something is copied. The viewer therefore looks at their clipboard after Ctrl+C and Ctrl+X, and when you leave its window.

Settings and recent computers, including their access tokens, are kept in `~/.config/tailremote-viewer/state.json`, readable only by you. Set `TAILREMOTE_SOFTWARE_DECODE=1` if hardware decoding misbehaves.

## Code

| File | Contents |
| --- | --- |
| `session.rs` | A remote session: signaling, WebRTC (through [str0m](https://github.com/algesten/str0m)), reconnects, input format |
| `media.rs` | FFmpeg, VA-API and PulseAudio, loaded at run time |
| `discover.rs`, `net.rs` | Finding computers, and the host's HTTP API |
| `app.rs`, `remote.rs` | The two views: the list of computers and the remote desktop |
| `ui.rs`, `gfx.rs` | Widgets and icons, and the OpenGL drawing below them |
| `grab.rs`, `store.rs` | System shortcuts, and saved settings |

`cargo test` runs the tests. The interface font is a subset of [Inter](https://rsms.me/inter/), under the [SIL Open Font License](assets/OFL.txt).
