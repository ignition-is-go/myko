#!/usr/bin/env bash
# Starts laptop, phone, home-box, gpu-box and tv nodes on one machine, sharing one mesh directory.
#   mesh.sh            build once, then open a tmux session with every node visible at once
#                      (or print the commands when tmux is missing)
#   mesh.sh --windows  the same, with one full-size window per node instead
#   mesh.sh --lan      the same, with nodes reachable from other machines and phones
#   mesh.sh --reset  delete the mesh directory (every node's identity and data)
#   mesh.sh --stop   stop the tmux session and its nodes
#
# PHOTOS_MESH_DIR and PHOTOS_TMUX_SESSION override the mesh directory and the session name, so a
# second mesh (a test run, say) never touches the first.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
mesh="${PHOTOS_MESH_DIR:-$here/.mesh}"
session="${PHOTOS_TMUX_SESSION:-photos}"

running() { command -v tmux >/dev/null 2>&1 && tmux has-session -t "=$session" 2>/dev/null; }

case "${1:-}" in
  --reset)
    # Deleting the directory under running nodes leaves them writing to files that no longer exist.
    if running; then
      echo "tmux session '$session' is still running; stop it first with: $0 --stop" >&2
      exit 1
    fi
    if [[ -d "$mesh" ]]; then
      echo "deleting $mesh:"
      ls -1 "$mesh" | sed 's/^/  /'
      rm -rf "$mesh"
    else
      echo "nothing to delete: $mesh does not exist"
    fi
    exit 0
    ;;
  --stop)
    if running; then
      tmux kill-session -t "=$session"
      echo "stopped tmux session '$session'"
    else
      echo "tmux session '$session' is not running"
    fi
    exit 0
    ;;
  "") layout=panes ;;
  --windows) layout=windows ;;
  --lan) layout=panes network=lan ;;
  *)
    echo "usage: $0 [--windows|--lan|--reset|--stop]" >&2
    exit 2
    ;;
esac

# A release build: decoding photos and hashing originals are many times slower unoptimized.
(cd "$repo" && cargo build --release -p myko-photos)
bin="$(cd "$repo" && cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')/release/photos"
mkdir -p "$mesh"

cmd() { echo "$bin run --device $1 --mesh-dir $mesh --photos-dir $here/photos --network ${network:-loopback}"; }
devices=(laptop phone home-box gpu-box tv)

if ! command -v tmux >/dev/null 2>&1; then
  echo "tmux not found; run each of these in its own terminal:"
  for device in "${devices[@]}"; do echo "  $(cmd "$device")"; done
  exit 0
fi

if running; then
  echo "tmux session '$session' is already running; attaching"
elif [[ "$layout" == windows ]]; then
  tmux new-session -d -s "$session" -n "${devices[0]}" "$(cmd "${devices[0]}")"
  for i in "${!devices[@]}"; do
    [[ "$i" == 0 ]] && continue
    tmux new-window -d -t "=$session" -n "${devices[$i]}" "$(cmd "${devices[$i]}")"
  done
  echo "started '$session': switch nodes with Ctrl-b then 0-4 (or Ctrl-b n / p)"
else
  # Every node visible at once: laptop, phone and home-box across the top, gpu-box and tv below.
  # Tiling five panes evenly would leave each only a few rows tall.
  tmux new-session -d -s "$session" -x 240 -y 60 -n mesh "$(cmd laptop)"
  top="$(tmux display-message -p -t "=$session:mesh" '#{pane_id}')"
  bottom="$(tmux split-window -v -l 50% -t "$top" -P -F '#{pane_id}' "$(cmd gpu-box)")"
  middle="$(tmux split-window -h -l 66% -t "$top" -P -F '#{pane_id}' "$(cmd phone)")"
  tmux split-window -h -l 50% -t "$middle" "$(cmd home-box)"
  tmux split-window -h -l 50% -t "$bottom" "$(cmd tv)"
  tmux select-pane -t "$top"
  echo "started '$session': move between nodes with Ctrl-b then an arrow key; Ctrl-b z zooms one"
fi
echo "every node starts acting for nobody: press m on one to say who you are, j on another of yours to ask to"
echo "join, then link it (l) and press y on the first with it selected. Share (s) is for someone else's node."

# PHOTOS_NO_ATTACH leaves the session detached, for scripts and tests.
if [[ -n "${PHOTOS_NO_ATTACH:-}" ]]; then
  exit 0
fi
if [[ -n "${TMUX:-}" ]]; then tmux switch-client -t "=$session"; else tmux attach -t "=$session"; fi
