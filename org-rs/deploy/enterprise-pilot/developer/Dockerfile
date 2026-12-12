# Public dependencies only. The operator mounts a matching Host and shim at runtime.
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl git libstdc++6 python3 ripgrep \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 pod \
    && useradd --no-log-init --uid 10001 --gid 10001 --no-create-home \
        --home-dir /home/pod --shell /bin/bash pod \
    && install -d -m 0700 -o pod -g pod /home/pod

COPY versions.json install_tools.py /usr/local/lib/pod/
ARG OMIT_TOOLS=""
RUN python3 -I /usr/local/lib/pod/install_tools.py "$OMIT_TOOLS" \
    && chmod 0644 /usr/local/lib/pod/*.json

COPY check-tools start-host /usr/local/bin/
RUN chmod 0755 /usr/local/bin/check-tools /usr/local/bin/start-host

ENV HOME=/home/pod \
    XDG_CONFIG_HOME=/home/pod/.config \
    XDG_DATA_HOME=/home/pod/.local/share \
    XDG_STATE_HOME=/home/pod/.local/state \
    XDG_CACHE_HOME=/home/pod/.cache \
    PATH=/usr/local/bin:/usr/bin:/bin \
    DISABLE_AUTOUPDATER=1 \
    OPENCODE_DISABLE_AUTOUPDATE=true \
    AGY_ACP_FORCE_FILE_STORAGE=1
WORKDIR /home/pod
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/start-host"]
