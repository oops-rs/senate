#!/usr/bin/env bash
# Packs Senate.app into the installer DMG: the app beside an Applications
# link over a drawn background (make-dmg-background.swift), laid out by
# Finder in a 640 × 400 icon-view window, the app's icon on the volume,
# compressed UDZO.
#
#   scripts/make-dmg.sh <Senate.app> <volume name> <out.dmg>
#
# Finder lays the window out through Apple Events. Where Finder can't be
# driven (no GUI session, an automation prompt nobody answers, a timeout)
# the layout is skipped with a note: the DMG is still whole, it only opens
# in Finder's default view.
set -euo pipefail

[[ $# == 3 ]] || { echo "usage: make-dmg.sh <Senate.app> <volume name> <out.dmg>" >&2; exit 2; }
app="$1" volname="$2" dmg="$3"
scripts="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
[[ -d "$app" ]] || { echo "make-dmg.sh: no app at $app" >&2; exit 1; }

note() { printf 'make-dmg.sh: %s\n' "$*"; }
work="$(mktemp -d)"
dev=""
trap '[[ -n "$dev" ]] && hdiutil detach -force "$dev" >/dev/null 2>&1; rm -rf "$work"' EXIT

stage="$work/stage"
mkdir -p "$stage/.background"
ditto "$app" "$stage/Senate.app"
ln -s /Applications "$stage/Applications"
"$scripts/make-dmg-background.swift" "$stage/.background/background.tiff" >/dev/null

# Read-write first, with room for Finder's .DS_Store and the volume icon.
rw="$work/Senate-rw.dmg"
size_mb=$(( $(du -sm "$stage" | awk '{print $1}') + 32 ))
hdiutil create -quiet -volname "$volname" -srcfolder "$stage" -fs HFS+ -format UDRW \
  -size "${size_mb}m" "$rw"

# Finder names disks by volume name, so a volume of this name already
# mounted would take the layout.
if [[ -e "/Volumes/$volname" ]]; then
  note "a volume named \"$volname\" is already mounted; skipping the Finder layout"
else
  attach="$(hdiutil attach -readwrite -noverify -noautoopen "$rw")"
  dev="$(awk -F'\t' '/Apple_HFS/ { sub(/[ \t]+$/, "", $1); print $1 }' <<<"$attach")"
  mnt="$(awk -F'\t' '/Apple_HFS/ { print $NF }' <<<"$attach")"
  [[ -n "$dev" && -d "$mnt" ]] || { echo "make-dmg.sh: could not mount $rw" >&2; exit 1; }

  # Bounds are the window's frame: 400 pt of content under a 28 pt title bar.
  osascript - "$(basename "$mnt")" >/dev/null <<'APPLESCRIPT' &
on run argv
  with timeout of 60 seconds
    tell application "Finder"
      tell disk (item 1 of argv)
        open
        set win to container window
        set current view of win to icon view
        set toolbar visible of win to false
        set statusbar visible of win to false
        set bounds of win to {200, 120, 840, 548}
        set opts to icon view options of win
        set arrangement of opts to not arranged
        set icon size of opts to 128
        set text size of opts to 13
        set label position of opts to bottom
        set shows item info of opts to false
        set shows icon preview of opts to false
        set background picture of opts to file ".background:background.tiff"
        set position of item "Senate.app" to {170, 210}
        set position of item "Applications" to {470, 210}
        close
        open
        update without registering applications
        delay 1
        close
      end tell
    end tell
  end timeout
end run
APPLESCRIPT
  finder=$!
  for _ in $(seq 90); do kill -0 "$finder" 2>/dev/null || break; sleep 1; done
  kill "$finder" 2>/dev/null || true
  if wait "$finder"; then
    # Finder writes .DS_Store on its own time.
    for _ in $(seq 20); do [[ -f "$mnt/.DS_Store" ]] && break; sleep 0.5; done
    if [[ -f "$mnt/.DS_Store" ]]; then
      note "Finder laid out the window"
    else
      note "Finder wrote no .DS_Store; the DMG opens in Finder's default view"
    fi
  else
    note "Finder could not lay out the window (no GUI session, automation refused or timed out); the DMG opens in Finder's default view"
  fi
  # The volume's icon: the app's, flagged with kHasCustomIcon in the root's
  # Finder info (what `SetFile -a C` sets). After the layout: Finder's pass
  # deletes a .VolumeIcon.icns placed before it.
  icns="$mnt/Senate.app/Contents/Resources/AppIcon.icns"
  if [[ -f "$icns" ]]; then
    cp "$icns" "$mnt/.VolumeIcon.icns"
    xattr -wx com.apple.FinderInfo \
      0000000000000000040000000000000000000000000000000000000000000000 "$mnt"
  fi
  rm -rf "$mnt/.fseventsd" "$mnt/.Trashes"
  sync
  hdiutil detach -quiet "$dev" || { sleep 2; hdiutil detach -quiet -force "$dev"; }
  dev=""
fi

rm -f "$dmg"
hdiutil convert -quiet "$rw" -format UDZO -imagekey zlib-level=9 -o "$dmg"
note "wrote $dmg"
