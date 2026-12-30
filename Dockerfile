FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY studio studio
COPY migrations migrations
RUN cargo build --release --locked

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/pyoutreach /usr/local/bin/pyoutreach
USER nobody
ENV PYOUTREACH_BIND=0.0.0.0:8088
EXPOSE 8088
CMD ["pyoutreach", "serve"]
