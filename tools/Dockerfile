# The tools image: the PR gate (.tekton/pr.yaml) runs in it. The build context is the repo root:
#   docker build --platform linux/arm64 -f tools/Dockerfile -t tools .
# arm64 builds only on arm64: under QEMU the aspire-managed server does not see its parent process
# and shuts itself down, restore fails (checked on amd64). To check on amd64: --platform linux/amd64.
# Inside is everything .tools/aspire and tools/chart.sh call, and what the gate checks the services with:
# node and npm, pnpm, cargo with rustfmt and clippy (version from services/rust-toolchain.toml), yq, helm, git. No .NET SDK.
# bwrap is not needed: the image has no system dotnet, and the .tools/aspire wrapper does not call it in that case.
# There is no "# syntax=" line on purpose: it pulls docker/dockerfile by a floating tag, and the built-in
# BuildKit 0.26 frontend is enough.
FROM docker.io/library/node:26.15.1-trixie-slim@sha256:a74d637856659a6f5bb7e8e815a0c9c0be1901711ae0d0279c1e8a53e8d0c27e AS node

# The same Rust image as in services/Dockerfile: cargo and the linker are already inside.
FROM docker.io/library/rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819
ARG TARGETARCH
# git for the diff in the gate; libicu is needed by the .NET runtime embedded in the Aspire CLI.
# shortcut: apt package versions are not pinned, only the base image digest and the BuildKit cache hold them.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl git libicu76 openssh-client perl \
    && rm -rf /var/lib/apt/lists/*
# rustfmt and clippy for the rust-lint part of tools/check.sh: the slim Rust image lacks them. Same version
# as the image toolchain (services/rust-toolchain.toml); rustup cannot install them as uid 1000.
RUN rustup component add rustfmt clippy
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx \
    && npm install --global pnpm@12.20.0 \
    && npm cache clean --force
# yq and helm: release files verified by sha256. curl and
# sha256sum rather than ADD --checksum: Dagger (dagger/src/index.ts) builds this file too and refuses ADD of a URL
# with a checksum. amd64 is for CI on GitHub runners and for checking the image on a developer machine.
RUN set -eu; \
    case "$TARGETARCH" in \
      arm64) yq=69d0349df0e6b6bcedc7261d4672c09169505fbbbce277e4a20dcec8ee7580e9 \
             helm=4df87b2eb63600185b960efb3eb16524e4cc50a0165555943639fae4ca462637 ;; \
      amd64) yq=6e92be74575f4a03255b0aff9f7fcba37071a26c955387d4f62ca21ed4e190e9 \
             helm=6cdf79e68da335e67f615c89c9ff090ff4733dbfef5ee8fd5f93ffbdd7460656 ;; \
      *) echo "unsupported TARGETARCH $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    d="$(mktemp -d)"; \
    curl -fsSLo "$d/yq" "https://github.com/mikefarah/yq/releases/download/v4.55.1/yq_linux_${TARGETARCH}"; \
    curl -fsSLo "$d/helm.tar.gz" "https://get.helm.sh/helm-v4.3.3-linux-${TARGETARCH}.tar.gz"; \
    printf '%s  %s\n' "$yq" "$d/yq" "$helm" "$d/helm.tar.gz" | sha256sum -c -; \
    install -m 0755 "$d/yq" /usr/local/bin/yq; \
    tar -xzf "$d/helm.tar.gz" -C /usr/local/bin --strip-components=1 "linux-${TARGETARCH}/helm"; \
    rm -rf "$d"

# Not root; numeric so that the kubelet can check runAsNonRoot. git and .NET need the passwd entry.
RUN useradd --uid 1000 --user-group --create-home ci
USER 1000:1000
# tools/chart.sh takes yq from here rather than via mise; .tools/aspire keeps the Aspire home here, not in .tools/home.
ENV YQ=yq \
    ASPIRE_HOME_DIR=/home/ci/aspire

# The Aspire home is filled at image build time: the CLI bundle (about 340 MB) and the NuGet packages (about 470 MB)
# are not downloaded in the gate. Only the version pins come from the repo, the image has no sources: the warm-up
# directory is removed in the same layer. The apphost.mts stub lets restore find the AppHost via
# aspire.config.json. If a PR changes the Aspire versions, the gate downloads the difference itself; a person then
# writes the new tools digest. safe.directory: git does not argue about the directory owner
# when the repo is mounted into the container from outside.
RUN --mount=type=bind,source=.tools/package.json,target=/in/.tools/package.json \
    --mount=type=bind,source=.tools/package-lock.json,target=/in/.tools/package-lock.json \
    --mount=type=bind,source=.tools/aspire,target=/in/.tools/aspire \
    --mount=type=bind,source=aspire.config.json,target=/in/aspire.config.json \
    --mount=type=bind,source=apphost/package.json,target=/in/apphost/package.json \
    --mount=type=bind,source=apphost/package-lock.json,target=/in/apphost/package-lock.json \
    --mount=type=bind,source=apphost/tsconfig.apphost.json,target=/in/apphost/tsconfig.apphost.json \
    cp -r /in /tmp/warm && cd /tmp/warm \
    && npm ci --prefix .tools && (cd apphost && npm ci) \
    && : > apphost/apphost.mts \
    && .tools/aspire restore --non-interactive \
    && cd / && rm -rf /tmp/warm /tmp/NuGetScratch* \
    && git config --global --add safe.directory '*'
WORKDIR /workspace
COPY tools/meeting-sync.mjs tools/meeting-enrich.mjs tools/meeting-worker.mjs /opt/factory/
COPY tools/delivery-worker.mjs /opt/factory/
