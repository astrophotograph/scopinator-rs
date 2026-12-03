#!/usr/bin/env bash
# Run scopinator's INDI backend against real INDI drivers: `indiserver` with
# the telescope, CCD, focuser and filter wheel simulators.
#
#   tools/indi-sim.sh            start, run the tests, stop
#   tools/indi-sim.sh start      start the server and leave it running
#   tools/indi-sim.sh stop       stop a server left running by `start`
#   tools/indi-sim.sh test       run the tests against a running server
#   tools/indi-sim.sh run CMD..  run CMD where the running server can be reached
#
# `indiserver` cannot be told which address to listen on: it listens on all
# of them, and INDI has no authentication. So it is never started on this
# machine's network. One of two ways is used, and the script says which:
#
#   namespace  an installed `indiserver` (Debian: the `indi-bin` package),
#              in a private network namespace that has only a loopback
#              interface. The tests run inside the same namespace. Needs
#              unprivileged user namespaces (`unshare -rn`).
#   docker     a container built from tools/indi-sim/Dockerfile (a pinned
#              Debian with `indi-bin`), its port published on 127.0.0.1 only.
#
# The drivers get an empty home directory each time, so every run starts
# from their default state and nothing is read from or written to your own
# ~/.indi.
#
# Environment:
#   INDI_SIM_PORT   port to use (default 7624)
#   INDI_SIM_MODE   `namespace` or `docker`, instead of choosing
#   INDI_SIM_CACHE  where the run directory is kept (default ~/.cache/scopinator/indi-sim)
set -euo pipefail

PORT="${INDI_SIM_PORT:-7624}"
CACHE="${INDI_SIM_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/scopinator/indi-sim}"
URL="indi://127.0.0.1:${PORT}"
DRIVERS=(indi_simulator_telescope indi_simulator_ccd indi_simulator_focus indi_simulator_wheel)
RUN="$CACHE/run"
PIDFILE="$RUN/sim.pid"
MODEFILE="$RUN/mode"
LOG="$RUN/sim.log"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="scopinator-indi-sim:trixie-20261123"
CONTAINER="scopinator-indi-sim-${PORT}"

can_namespace() {
  command -v indiserver >/dev/null \
    && command -v nsenter >/dev/null \
    && command -v ip >/dev/null \
    && unshare -rn true 2>/dev/null
}

can_docker() {
  command -v docker >/dev/null && docker info >/dev/null 2>&1
}

choose_mode() {
  case "${INDI_SIM_MODE:-}" in
    namespace | docker) echo "$INDI_SIM_MODE" ;;
    "")
      if can_namespace; then
        echo namespace
      elif can_docker; then
        echo docker
      else
        echo "indi-sim: need either an installed indiserver with unprivileged user" >&2
        echo "indi-sim: namespaces (Debian: apt install indi-bin), or docker" >&2
        exit 2
      fi
      ;;
    *)
      echo "indi-sim: INDI_SIM_MODE is \`$INDI_SIM_MODE\`; use namespace or docker" >&2
      exit 2
      ;;
  esac
}

# The mode of the server that is running, if one is.
mode() {
  [[ -f "$MODEFILE" ]] && cat "$MODEFILE"
}

running() {
  case "$(mode || true)" in
    namespace) [[ -f "$PIDFILE" ]] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null ;;
    docker) [[ -n "$(docker ps -q --filter "name=^${CONTAINER}\$" 2>/dev/null)" ]] ;;
    *) return 1 ;;
  esac
}

# Run a command where the server's port can be reached: inside its network
# namespace, or here.
inside() {
  case "$(mode)" in
    namespace) nsenter --preserve-credentials -U -n -t "$(cat "$PIDFILE")" "$@" ;;
    docker) "$@" ;;
  esac
}

answers() {
  inside bash -c "exec 3<>/dev/tcp/127.0.0.1/${PORT}" 2>/dev/null
}

start() {
  if running; then
    echo "indi-sim: already running ($(mode)) at $URL"
    return
  fi
  local chosen
  chosen="$(choose_mode)"
  rm -rf "$RUN"
  mkdir -p "$RUN/home"
  echo "$chosen" >"$MODEFILE"
  case "$chosen" in
    namespace)
      # `setsid` so that the server and its drivers can be stopped together.
      HOME="$RUN/home" setsid unshare -rn bash -c \
        'ip link set lo up && exec indiserver -p "$0" "$@"' \
        "$PORT" "${DRIVERS[@]}" >"$LOG" 2>&1 &
      echo $! >"$PIDFILE"
      ;;
    docker)
      if ! (exec 3<>"/dev/tcp/127.0.0.1/${PORT}") 2>/dev/null; then
        :
      else
        echo "indi-sim: something else is already answering on 127.0.0.1:${PORT}" >&2
        rm -rf "$RUN"
        exit 1
      fi
      docker build -q -t "$IMAGE" "$ROOT/tools/indi-sim" >/dev/null
      docker run -d --rm --name "$CONTAINER" -p "127.0.0.1:${PORT}:7624" "$IMAGE" \
        >"$PIDFILE"
      ;;
  esac
  for _ in $(seq 1 120); do
    if answers; then
      echo "indi-sim: indiserver with ${#DRIVERS[@]} simulators is up at $URL ($chosen)"
      return
    fi
    if ! running; then
      echo "indi-sim: the server exited while starting" >&2
      [[ -f "$LOG" ]] && tail -20 "$LOG" >&2
      rm -f "$PIDFILE" "$MODEFILE"
      exit 1
    fi
    sleep 0.5
  done
  echo "indi-sim: the server did not answer at $URL within 60 s" >&2
  stop
  exit 1
}

stop() {
  case "$(mode || true)" in
    namespace)
      if running; then
        local pid
        pid="$(cat "$PIDFILE")"
        # The whole session: the server and the drivers it started.
        kill -- "-$pid" 2>/dev/null || kill "$pid" 2>/dev/null || true
        for _ in $(seq 1 20); do
          kill -0 "$pid" 2>/dev/null || break
          sleep 0.25
        done
        kill -9 -- "-$pid" 2>/dev/null || true
        echo "indi-sim: stopped (pid $pid)"
      fi
      ;;
    docker)
      if running; then
        docker logs "$CONTAINER" >"$LOG" 2>&1 || true
        docker stop -t 5 "$CONTAINER" >/dev/null 2>&1 || true
        echo "indi-sim: stopped (container $CONTAINER)"
      fi
      ;;
  esac
  rm -f "$PIDFILE" "$MODEFILE"
}

run_tests() {
  if ! running; then
    echo "indi-sim: no server is running; use \`$0 start\` or \`$0\` alone" >&2
    exit 1
  fi
  cd "$ROOT"
  # Built here, where the network is: inside the namespace there is none.
  cargo test -p scopinator --features indi --test indi_sim --no-run
  # One test at a time: they share one simulated observatory.
  inside env INDI_SIM_URL="$URL" cargo test -p scopinator --features indi \
    --offline --test indi_sim -- --ignored --test-threads=1 "$@"
}

case "${1:-all}" in
  start) start ;;
  stop) stop ;;
  test) shift; run_tests "$@" ;;
  run)
    shift
    running || { echo "indi-sim: no server is running" >&2; exit 1; }
    inside env INDI_SIM_URL="$URL" "$@"
    ;;
  all)
    start
    trap stop EXIT
    run_tests
    ;;
  *)
    echo "usage: $0 [start|stop|test|run CMD...|all]" >&2
    exit 2
    ;;
esac
