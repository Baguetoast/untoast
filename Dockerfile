FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p untoast

FROM scratch
COPY --from=build /src/target/release/untoast /untoast
ENTRYPOINT ["/untoast"]
