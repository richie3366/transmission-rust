FROM rust:1-trixie
RUN rustup toolchain install 1.101.0 --profile minimal --component clippy,rustfmt \
    && rustup default 1.101.0 \
    && cargo install --locked cargo-nextest --version 0.9.154
WORKDIR /src
