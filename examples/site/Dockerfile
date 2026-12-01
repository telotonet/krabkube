FROM rust:alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml ./
COPY src ./src
RUN cargo build --release
FROM scratch
COPY --from=build /src/target/release/krab-demo /krab-demo
ENTRYPOINT ["/krab-demo"]
