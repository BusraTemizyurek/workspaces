# Default box image: Copilot CLI, Claude Code, git, GitHub CLI (`gh`) plus the Workspaces agent host.
# Build with `pnpm image:build` (the context holds the static musl `<arch>/agent-host` binary,
# picked by TARGETARCH; CI builds amd64 and arm64).
# Node stays: Copilot CLI runs on it.
FROM node:24-slim

ARG GH_VERSION=2.108.0
ARG TARGETARCH

# git, and the GitHub CLI's pinned release package, checked against the
# release's checksums. Release assets stay published; cli.github.com's apt repo
# keeps only the latest version, which broke the pin on every gh release.
# No Azure CLI: extend this image if a workload needs it (see README).
RUN apt-get update \
  && apt-get install -y --no-install-recommends git ca-certificates curl \
  && cd /tmp \
  && deb="gh_${GH_VERSION}_linux_${TARGETARCH}.deb" \
  && curl -fsSLO "https://github.com/cli/cli/releases/download/v${GH_VERSION}/$deb" \
  && curl -fsSL "https://github.com/cli/cli/releases/download/v${GH_VERSION}/gh_${GH_VERSION}_checksums.txt" | grep " $deb\$" | sha256sum -c - \
  && apt-get install -y --no-install-recommends "./$deb" \
  && rm "$deb" \
  && apt-get purge -y --auto-remove curl \
  && rm -rf /var/lib/apt/lists/*

RUN npm i -g @github/copilot@1.0.122 @anthropic-ai/claude-code@2.1.347 && npm cache clean --force

# Egress may go through a TLS-inspecting proxy (ACA sandboxes) whose CA is in
# the system store, so point tools with their own bundles at it: Node (Copilot
# CLI) via NODE_USE_SYSTEM_CA/NODE_EXTRA_CA_CERTS, OpenSSL-based tools via
# SSL_CERT_FILE, Python (requests/certifi) via REQUESTS_CA_BUNDLE. git, curl and gh already use the system store; the agent
# host reads it at startup (rustls native roots).
# Copilot's and Claude Code's config and session logs live in the agent user's
# home, out of /work (the user's checkout), on the same container filesystem so
# they survive hibernate. The host's own state is /var/lib/workspaces.
ENV COPILOT_HOME=/home/agent/.copilot \
  COPILOT_AUTO_UPDATE=false \
  CLAUDE_CONFIG_DIR=/home/agent/.claude \
  DISABLE_AUTOUPDATER=1 \
  SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
  NODE_USE_SYSTEM_CA=1 \
  NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt \
  REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt

# The agent host runs as root and runs every turn as this non-root user, which
# can't read the host's box token.
RUN useradd --create-home --shell /bin/bash agent

WORKDIR /work
ARG TARGETARCH
COPY --chmod=755 ${TARGETARCH}/agent-host /opt/workspaces/agent-host
CMD ["/opt/workspaces/agent-host"]
