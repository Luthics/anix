# syntax=docker/dockerfile:1
ARG DEBIAN_IMAGE=debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
FROM --platform=$BUILDPLATFORM ${DEBIAN_IMAGE} AS unpack
ARG TARGETARCH
ARG ANIX_VERSION
COPY artifacts/anix-*-unknown-linux-musl.tar.gz /archives/
# Keep the archive creator's UID out of StrictModes checks in the runtime image.
RUN set -eu; \
    case "$TARGETARCH" in \
        amd64) target=x86_64-unknown-linux-musl ;; \
        arm64) target=aarch64-unknown-linux-musl ;; \
        *) echo "Unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    mkdir -p /runtime; \
    tar -xzf "/archives/anix-${ANIX_VERSION:?Set ANIX_VERSION}-${target}.tar.gz" \
        -C /runtime --strip-components=1 --no-same-owner

FROM ${DEBIAN_IMAGE}
ARG ANIX_VERSION
ARG ANIX_SOURCE=https://github.com/Luthics/anix
LABEL org.opencontainers.image.title="Anix Runtime" \
    org.opencontainers.image.version="$ANIX_VERSION" \
    org.opencontainers.image.source="$ANIX_SOURCE" \
    org.opencontainers.image.licenses="Apache-2.0"

ENV HOME=/home/anix
ENV PATH="/home/anix/.local/bin:$PATH" \
    ANIX_HOOKS_DIR=/home/anix/.config/anix/hooks

RUN set -eu; \
    apt-get update; \
    apt-get install -y --no-install-recommends ca-certificates poppler-utils; \
    rm -rf /var/lib/apt/lists/*; \
    groupadd --gid 10001 anix; \
    useradd --uid 10001 --gid anix --create-home --home-dir "$HOME" --shell /bin/sh anix; \
    install -d -o anix -g anix -m 0700 /data "$HOME/.local/share" "$HOME/.local/state"; \
    install -d -m 0755 "$ANIX_HOOKS_DIR/pre-context.d"; \
    for hook in 10-agents-md 15-memory 20-skills 30-tips; do \
        ln -s "$HOME/.local/libexec/anix/anix-hook" "$ANIX_HOOKS_DIR/pre-context.d/$hook"; \
    done

COPY --from=unpack /runtime/bin/ /home/anix/.local/bin/
COPY --from=unpack /runtime/libexec/ /home/anix/.local/libexec/
COPY --from=unpack /runtime/examples/ /usr/share/anix/examples/
COPY --from=unpack /runtime/LICENSE /usr/share/anix/LICENSE
COPY examples/container.config.toml /usr/share/anix/examples/config.toml

USER anix
WORKDIR /data
ENTRYPOINT ["/home/anix/.local/bin/anix"]
CMD ["--help"]
