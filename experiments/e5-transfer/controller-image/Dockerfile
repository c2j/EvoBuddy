FROM evoremote-rust:bookworm

ENV PATH=/usr/local/cargo/bin:$PATH \
    CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup

WORKDIR /src
COPY e2-controller /src

RUN cargo build --release -p evoremote-controller --bin e5-controller-daemon

EXPOSE 18443
CMD ["/src/target/release/e5-controller-daemon"]
