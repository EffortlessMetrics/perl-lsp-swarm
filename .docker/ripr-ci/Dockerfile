# CI only. Build with an empty context: docker build - < Dockerfile
FROM rust@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS tools
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    perl-modules-5.36=5.36.0-7+deb12u4 \
    libgdbm6=1.23-3 \
    libgdbm-compat4=1.23-3 \
    libperl5.36=5.36.0-7+deb12u4 \
    perl=5.36.0-7+deb12u4 \
    bzip2=1.0.8-5+b1 \
    xz-utils=5.4.1-1+deb12u2 \
    libstdc++-12-dev=12.2.0-14+deb12u1 \
    g++-12=12.2.0-14+deb12u1 \
    g++=4:12.2.0-3 \
    make=4.3-4.1 \
    libdpkg-perl=1.21.23 \
    patch=2.7.6-7+deb12u1 \
    dpkg-dev=1.21.23 \
    build-essential=12.9 \
    libbrotli1=1.0.9-2+deb12u1 \
    libsasl2-modules-db=2.1.28+dfsg-10+deb12u1 \
    libsasl2-2=2.1.28+dfsg-10+deb12u1 \
    libldap-2.5-0=2.5.13+dfsg-5 \
    libnghttp2-14=1.52.0-1+deb12u3 \
    libpsl5=0.21.2-1 \
    librtmp1=2.4+20151223.gitfa8646d.1-2+b2 \
    libssh2-1=1.10.0-3+deb12u1 \
    libcurl4=7.88.1-10+deb12u15 \
    curl=7.88.1-10+deb12u15 \
    libcurl3-gnutls=7.88.1-10+deb12u15 \
    libexpat1=2.5.0-1+deb12u5 \
    liberror-perl=0.17029-2 \
    git-man=1:2.39.5-0+deb12u3 \
    git=1:2.39.5-0+deb12u3 \
    libonig5=6.9.8-1 \
    libjq1=1.6-2.1+deb12u3 \
    jq=1.6-2.1+deb12u3 \
    libpkgconf3=1.8.1-1 \
    libssl-dev=3.0.22-1~deb12u2 \
    pkgconf-bin=1.8.1-1 \
    pkgconf=1.8.1-1 \
    pkg-config=1.8.1-1 \
    time=1.9-0.2 \
    && rm -rf /var/lib/apt/lists/*
RUN rustup toolchain install 1.100.0 --profile minimal --component rustfmt,clippy \
    && rustup default 1.100.0

FROM tools AS builder
RUN cargo install ripr --git https://github.com/EffortlessMetrics/ripr-swarm.git \
    --rev 9b9143798615bbf1a14c2dbd23a2359a29942078 --locked --root /tool \
    && jq -e '.installs["ripr 0.11.0 (git+https://github.com/EffortlessMetrics/ripr-swarm.git?rev=9b9143798615bbf1a14c2dbd23a2359a29942078#9b9143798615bbf1a14c2dbd23a2359a29942078)"] | .target == "x86_64-unknown-linux-gnu" and .profile == "release" and .bins == ["ripr"] and .features == [] and .all_features == false and .no_default_features == false' /tool/.crates2.json

FROM tools
COPY --from=builder /tool/bin/ripr /usr/local/cargo/bin/ripr
COPY --from=builder /tool/.crates2.json /opt/ripr-install.json
RUN ripr --version && rustc --version && cargo --version
