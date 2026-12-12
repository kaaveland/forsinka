FROM ubuntu:latest

ARG TARGETARCH

# reqwest uses the OS trust store (rustls-platform-verifier) for TLS to Entur
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY ./static ./static
COPY ./forsinka-${TARGETARCH} /usr/local/bin/forsinka

RUN chmod +x /usr/local/bin/forsinka

ENTRYPOINT ["/usr/local/bin/forsinka"]