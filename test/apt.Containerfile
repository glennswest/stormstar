FROM debian:trixie-slim
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends python3 gnupg ca-certificates && rm -rf /var/lib/apt/lists/*
COPY test/out/stormstar /usr/local/bin/stormstar
COPY test/out/debs /debs
COPY test/test_apt.py /test
