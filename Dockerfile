FROM rust:1.93.1-bookworm AS build
ARG TARGETARCH
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,id=spotquote-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=spotquote-build-${TARGETARCH},target=/build/target \
    cargo build --release --locked && cp target/release/spotquote /spotquote

FROM python:3.13-slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir nebius==0.6.22 boto3==1.38.13 \
    && groupadd --gid 10001 catalog && useradd --uid 10001 --gid catalog --no-create-home catalog \
    && mkdir -p /var/lib/scc && chown catalog:catalog /var/lib/scc
COPY --from=build /spotquote /usr/local/bin/spotquote
COPY --chmod=755 deploy/aws-credentials.py /usr/local/bin/scc-aws-credentials
COPY --chmod=755 deploy/nebius-token.py /usr/local/bin/scc-nebius-token
COPY deploy/host-bootstrap.py /opt/scc/host-bootstrap.py
USER 10001:10001
ENV HOME=/tmp
EXPOSE 8080
ENTRYPOINT ["spotquote"]
CMD ["serve", "--service-config", "/run/catalog/service.json"]
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s \
  CMD python -c "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8080/healthz', timeout=3)"
