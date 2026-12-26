# Toolchain of the server program. Debian 11 is the oldest system it has to run on: a program built
# here needs glibc 2.30 (Debian 11, Ubuntu 20.04 and newer). Its packages come from the snapshot
# archive, because the release is no longer on the mirrors.
FROM python:3.13-slim-bullseye@sha256:e98b521460ee75bca92175c16247bdf7275637a8faaeb2bcfa19d879ae5c4b9a
RUN sed -i -e 's/^deb /# deb /' -e 's/^# deb http:\/\/snapshot/deb [check-valid-until=no] http:\/\/snapshot/' /etc/apt/sources.list \
    && apt-get update && apt-get install -y --no-install-recommends \
        build-essential cmake curl make git libclang-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --default-toolchain 1.95 --profile minimal -y
ENV PATH=/root/.cargo/bin:/usr/local/bin:/usr/local/sbin:/usr/sbin:/usr/bin:/sbin:/bin
