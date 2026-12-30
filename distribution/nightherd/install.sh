#!/bin/bash
# Installs Nightherd from an unpacked release archive: the desktop app and
# the bots' daemon (nightherd-botd) together, for the current user. Run it
# from the folder it came in:
#
#   tar -xzf nightherd-<version>-<os>-<arch>.tar.gz && nightherd/install.sh
#
# Linux: nightherd and nightherd-botd go to ~/.local/bin, with a launcher
# entry and the icon. macOS: Nightherd.app goes to ~/Applications, and
# ~/.local/bin gets nightherd and nightherd-botd pointing into it. Both are
# where the app looks for the daemon, so nothing else has to be installed.
#
#   NIGHTHERD_PREFIX   instead of ~/.local
#   NIGHTHERD_APPS     instead of ~/Applications (macOS)
#
# Running it again replaces an older install. A running Nightherd and a
# running daemon go on until they are restarted: quit and reopen the app,
# then `nightherd-botd core ensure --restart`.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
prefix=${NIGHTHERD_PREFIX:-$HOME/.local}
bin="$prefix/bin"

# Puts a file in place in one step, so a running program keeps its old one.
place() {
  cp "$1" "$2.new"
  chmod +x "$2.new"
  mv -f "$2.new" "$2"
}

case "$(uname -s)" in
  Linux)
    for program in nightherd nightherd-botd; do
      [[ -f $here/bin/$program ]] || { echo "install: $here/bin/$program is missing; is this the Linux archive?" >&2; exit 1; }
    done
    data=${XDG_DATA_HOME:-$HOME/.local/share}
    mkdir -p "$bin" "$data/applications" "$data/icons/hicolor/scalable/apps"
    place "$here/bin/nightherd" "$bin/nightherd"
    place "$here/bin/nightherd-botd" "$bin/nightherd-botd"
    cp "$here/nightherd.svg" "$data/icons/hicolor/scalable/apps/nightherd.svg"
    cat > "$data/applications/nightherd.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Nightherd
Comment=Terminals and coding agents that keep running
Exec=$bin/nightherd
Icon=nightherd
Terminal=false
Categories=Development;
StartupWMClass=nightherd
DESKTOP
    update-desktop-database "$data/applications" 2>/dev/null || true
    # A stale icon cache hides new icons until it's rebuilt.
    [[ -f $data/icons/hicolor/icon-theme.cache ]] && gtk-update-icon-cache -f -t "$data/icons/hicolor" >/dev/null 2>&1 || true
    ;;
  Darwin)
    [[ -d $here/Nightherd.app ]] || { echo "install: $here/Nightherd.app is missing; is this the macOS archive?" >&2; exit 1; }
    apps=${NIGHTHERD_APPS:-$HOME/Applications}
    app="$apps/Nightherd.app"
    mkdir -p "$apps" "$bin"
    # Beside the old one first, then swapped: an interrupted copy leaves the old app.
    rm -rf "$app.new"
    cp -R "$here/Nightherd.app" "$app.new"
    # A download from a browser is quarantined, and this build is not notarized.
    xattr -dr com.apple.quarantine "$app.new" 2>/dev/null || true
    # Finder does not inherit a login shell's PATH; hc and the daemon must still be found.
    /usr/libexec/PlistBuddy -c "Delete :LSEnvironment:PATH" "$app.new/Contents/Info.plist" 2>/dev/null || true
    /usr/libexec/PlistBuddy -c "Add :LSEnvironment:PATH string $bin:/opt/homebrew/bin:$PATH" "$app.new/Contents/Info.plist"
    # The plist changed: the signature is made anew, ad hoc.
    codesign --force --sign - "$app.new/Contents/MacOS/nightherd-botd"
    codesign --force --sign - "$app.new"
    rm -rf "$app.old"
    [[ -d $app ]] && mv "$app" "$app.old"
    mv "$app.new" "$app"
    rm -rf "$app.old"
    ln -sfn "$app/Contents/MacOS/Nightherd" "$bin/nightherd"
    ln -sfn "$app/Contents/MacOS/nightherd-botd" "$bin/nightherd-botd"
    /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$app" || true
    ;;
  *)
    echo "install: this installer is for Linux and macOS; on Windows run install.ps1" >&2
    exit 1
    ;;
esac

echo "Installed Nightherd to $bin: the app (nightherd) and the bots' daemon (nightherd-botd)."
case ":$PATH:" in
  *":$bin:"*) ;;
  *) echo "Add $bin to your PATH to run nightherd and nightherd-botd from a shell." ;;
esac
echo "Check the setup at any time with: nightherd-botd doctor"
