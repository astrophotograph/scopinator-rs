# Run with `just <recipe>` (https://github.com/casey/just).

set shell := ["bash", "-cu"]

# Default: list recipes.
default:
    @just --list

# --- Fast checks (run on every commit; mirror CI fast tier). ---

fmt:
    cargo fmt --all

fmt-check:
    cargo fmt --all -- --check

lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

test:
    cargo test --workspace --all-features

doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features

# Run fmt-check + clippy + test + doc + the parity gate in one shot. What CI
# (.github/workflows/ci.yml) runs.
ci: fmt-check lint test doc parity-golden

# --- Model checking (loom). Not part of `ci`. ---

# Every interleaving of the Seestar request lifecycle: the real `Registry`
# under a model of the control connection's tasks. Built into its own target
# directory, since the cfg rebuilds everything.
loom:
    RUSTFLAGS="--cfg scopinator_loom" cargo test -p scopinator-seestar --lib --release --target-dir target/loom loom_model

# --- Alpaca backend against the ASCOM simulators. ---

# Download a pinned ASCOM Alpaca Omni Simulators release (checksum verified),
# start it on 127.0.0.1 with a fresh state, run the Alpaca backend's
# simulator tests against it, and stop it. See docs/alpaca.md.
alpaca-sim-test:
    tools/alpaca-sim.sh

# Start the simulator and leave it running (stop with `just alpaca-sim-stop`).
alpaca-sim-start:
    tools/alpaca-sim.sh start

alpaca-sim-stop:
    tools/alpaca-sim.sh stop

# --- INDI backend against the INDI simulators. ---

# Start `indiserver` with the simulator drivers where nothing else can reach
# it (a private network namespace, or a container published on 127.0.0.1),
# run the INDI backend's simulator tests against it, and stop it. See
# docs/indi.md.
indi-sim-test:
    tools/indi-sim.sh

# Start the server and leave it running (stop with `just indi-sim-stop`).
indi-sim-start:
    tools/indi-sim.sh start

indi-sim-stop:
    tools/indi-sim.sh stop

# --- Session corpus / conformance / cross-language parity. ---

# Analyze the raw captures (firmware/command/event matrix + drift detection).
# Defaults to ../seestar-proxy; pass a dir to override.
analyze dir="":
    python3 tools/analyze_sessions.py {{dir}}

# List secrets in a capture directory (must be empty for the committed corpus).
analyze-pii dir="conformance/sessions":
    python3 tools/analyze_sessions.py --pii {{dir}}

# Sanitize a raw seestar-proxy capture into the committable corpus.
# `just sanitize ../seestar-proxy/session_XXXX conformance/sessions/s50_fw670_x`
sanitize src dst:
    python3 tools/sanitize_session.py {{src}} {{dst}}

# Replay the corpus through scopinator-rs (session + IO/concurrency tests).
replay:
    cargo test -p scopinator-seestar --test session_replay --test control_integration

# Cross-language parity: replay the corpus through scopinator-rs AND pyscopinator
# and diff the normalized reports. Needs cargo + pyscopinator (uv).
parity:
    python3 conformance/parity/compare.py --run

# The CI parity gate: scopinator-rs against the committed pyscopinator golden
# report. Needs cargo only.
parity-golden:
    python3 conformance/parity/compare.py --golden

# Regenerate the golden report after the corpus or pyscopinator changes.
# Needs pyscopinator (uv) at ../pyscopinator.
parity-update-golden:
    python3 conformance/parity/compare.py --update-golden

# --- Coverage (cargo-llvm-cov). ---
# Install once: `cargo install cargo-llvm-cov` and `rustup component add llvm-tools-preview`.

cov:
    cargo llvm-cov --workspace --all-features --summary-only

# The nightly coverage gate (same floor as .github/workflows/extended.yml).
cov-check:
    cargo llvm-cov --workspace --all-features --summary-only --fail-under-lines 78

cov-html:
    cargo llvm-cov --workspace --all-features --html
    @echo "open target/llvm-cov/html/index.html"

cov-lcov:
    cargo llvm-cov --workspace --all-features --lcov --output-path lcov.info

# --- Fuzzing (cargo-fuzz). Requires nightly toolchain. ---
# Install once: `cargo install cargo-fuzz`.

fuzz-list:
    cd fuzz && cargo +nightly fuzz list

# `just fuzz-run frame_parse` — runs until ctrl-c.
fuzz-run target:
    cd fuzz && cargo +nightly fuzz run {{target}}

# `just fuzz-smoke frame_parse` — 60s smoke run, like CI.
fuzz-smoke target seconds="60":
    cd fuzz && cargo +nightly fuzz run {{target}} -- -max_total_time={{seconds}}

# Reproduce a crash from a corpus file: `just fuzz-repro frame_parse fuzz/artifacts/frame_parse/crash-abc`.
fuzz-repro target input:
    cd fuzz && cargo +nightly fuzz run {{target}} {{input}}
