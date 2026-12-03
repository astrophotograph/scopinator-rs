# indiserver and the INDI simulator drivers, for tools/indi-sim.sh on a
# machine that has no indiserver of its own. Debian 13 has INDI 1.9.9.
FROM debian:trixie-20261123-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends indi-bin \
    && rm -rf /var/lib/apt/lists/*
# A home with nothing in it: the drivers keep their settings in ~/.indi.
ENV HOME=/tmp/indi-home
RUN mkdir -p "$HOME"
EXPOSE 7624
CMD ["indiserver", "-p", "7624", \
     "indi_simulator_telescope", "indi_simulator_ccd", \
     "indi_simulator_focus", "indi_simulator_wheel"]
