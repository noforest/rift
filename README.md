<div align="center">

# rift
  <p>rift is a tiling window manager for macOS that focuses on performance and usability. </p>
  <img src="assets/demo.gif" alt="Rift demo" />

  <p>
    <a href="https://github.com/acsandmann/rift/actions/workflows/rust.yml">
      <img src="https://img.shields.io/github/actions/workflow/status/acsandmann/rift/rust.yml?style=flat-square" alt="Rust CI Status" />
    </a>
    <a href="https://github.com/acsandmann/rift/commits/main">
      <img src="https://img.shields.io/github/last-commit/acsandmann/rift?style=flat-square" alt="Last Commit" />
    </a>
    <a href="https://github.com/acsandmann/rift/issues">
      <img src="https://img.shields.io/github/issues/acsandmann/rift?style=flat-square" alt="Open Issues" />
    </a>
    <a href="https://github.com/acsandmann/rift/stargazers">
      <img src="https://img.shields.io/github/stars/acsandmann/rift?style=flat-square" alt="GitHub stars" />
    </a>
    <a href="https://matrix.to/#/%23rift:matrix.org">
      <img src="https://img.shields.io/matrix/rift%3Amatrix.org?style=flat-square" alt="Matrix" />
    </a>
  </p>
</div>

## features
- multiple layout styles
  - tiling (i3/sway-like)
  - scrolling columns (niri-style)
  - binary space partitioning (bspwm-like)
  - stack (accordion)
  - master-stack (dwm-like)
  - floating (independent window frames with optional stacks)
- menubar icon that opens a menu for switching workspaces, changing layouts, and accessing quick rift controls <details> <summary><sup>click to see the menu bar icon</sup></summary><img src="assets/menu_menu.png" alt="Rift menu bar icon" /></details>
- save and restore layouts from the menu bar or CLI, with reusable layouts listed from a configurable folder <details> <summary><sup>click to see the menu</sup></summary><img src="assets/menu_layouts.png" alt="Rift menu for restoring layouts" /></details>
- niri-style mission control for viewing workspaces and dragging windows between them <details><summary><sup>click to see mission control</sup></summary><img src="assets/mission_control_demo.gif" alt="Rift Mission Control view" /></details>
- focus follows the mouse with auto raise
<!-- - drag windows over one another to swap positions -->
- does **not** require disabling SIP
- handles native macOS tabs (in Finder, Terminal, etc.)
- performant animations <sup>(as seen in the [demo](#rift))</sup>
- trackpad gestures for switching workspaces<sup>(just like native macOS)</sup> and resizing/moving windows
- hot reloadable configuration
- mach port based IPC for communicating with rift from <a href="https://rift.software/ecosystem/plugins/">third-party programs</a> (sketchybar, etc)
- works with "Displays have separate Spaces" enabled (unlike all other major WMs)

## install this version

This branch is Rift 0.9.4 with fixes that are not in the original: no flash when the workspace changes or an app opens, floating windows stay above the tiles, and the programs Rift starts do not get its permissions. It installs as its own app, RiftPatched. Only tested on an Apple Silicon Mac.

**1. Prepare**

```sh
xcode-select --install   # Apple's tools, if you do not have them
brew install rust        # or https://rustup.rs
```

Only one Rift can run. If you have the original, stop it with `rift service stop`. Quit any other tiling window manager too.

**2. Optional: make a certificate**, so that macOS keeps the permissions when you build again. In Keychain Access > Certificate Assistant > Create a Certificate: name `RiftPatched`, type Code Signing. Skip this if you only want to try.

**3. Build and install**

```sh
git clone -b patched-0.9.4 https://github.com/noforest/rift.git
cd rift
cargo build --release --locked --package rift-wm --bin rift --bin rift-cli

cert=-   # with the certificate of step 2: cert=RiftPatched
app=/Applications/RiftPatched.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS"
cp target/release/rift target/release/rift-cli "$app/Contents/MacOS/"
sed 's/@VERSION@/0.9.4/' assets/Info.plist > "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c 'Set :CFBundleIdentifier git.acsandmann.rift.patched' -c 'Set :CFBundleName RiftPatched' "$app/Contents/Info.plist"
codesign --force --options runtime --sign "$cert" "$app/Contents/MacOS/rift-cli"
codesign --force --options runtime --sign "$cert" "$app"
```

Keep `--options runtime`: it stops other programs from loading code into Rift.

**4. Add a config**, if you have none. Read its shortcuts, at `[keys]`, before you start:

```sh
mkdir -p ~/.config/rift
cp -n rift.default.toml ~/.config/rift/config.toml
```

**5. Start it**, now and at each login:

```sh
/Applications/RiftPatched.app/Contents/MacOS/rift service start
```

**6. Give the permissions** in System Settings > Privacy & Security, then restart Rift with `service restart` in place of `service start`:

- Accessibility: RiftPatched. Rift cannot move windows without it.
- Screen & System Audio Recording: RiftPatched. Without it, some flashes come back when the workspace changes.

Also keep Desktop & Dock > "Displays have separate Spaces" on.

**7. If you made a certificate, protect its key.** A program that can use it can pass for Rift. In Keychain Access > login > Keys, open the private key `RiftPatched` > Access Control, choose "Confirm before allowing access" and empty the list below. When you build, answer Allow, never Always Allow. If macOS asks at any other time, answer Deny.

**If something goes wrong**

- Windows do not move: remove RiftPatched from Accessibility, add it again, and restart it. This is needed after each build without a certificate.
- To update: `git pull`, then steps 3 and 5 with `service restart`.
- To remove it: `service stop`, then `service uninstall`, delete the app, and remove it from the two permission lists.

**With my own shortcuts and rules**: they are in [my dotfiles](https://github.com/noforest/dotfiles/blob/main/docs/install-macos.md), which build the same version with `riftpatched --build --start`. They expect a French AZERTY keyboard.

## quick start
Get up and running via the docs:
<br>

[<kbd><br>config<br></kbd>][config_link]

[<kbd><br>quick start<br></kbd>][quick_start]
<br>

## community

Join [#rift:matrix.org](https://matrix.to/#/#rift:matrix.org) for discussion, support, and development.

## support

If rift is part of your daily workflow, consider [sponsoring its development](https://github.com/sponsors/acsandmann).

## motivation
Aerospace worked well for me, but I missed animations and the ability to use fullscreen on one display while working on the other. I also prefer leveraging private/undocumented APIs as they tend to be more reliable (due to the OS being built on them and all the public APIs) and performant.
<sup><sup>for more on why rift exists and what rift strives to do, see the [manifesto](manifesto.md)</sup></sup>

<!---------------------------------------------------------------------------->

[config_link]: https://rift.software/reference/configuration/
[quick_start]: https://rift.software/quick-start/
