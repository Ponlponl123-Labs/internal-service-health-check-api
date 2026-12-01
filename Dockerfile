FROM rust:alpine AS builder
WORKDIR /app
RUN apk add --no-cache musl-dev
COPY . .
RUN cargo build --release --locked
RUN cp ./target/release/internal-service-health-check-api /usr/local/bin/app

FROM scratch AS runtime
WORKDIR /app
COPY --from=builder /usr/local/bin/app /usr/local/bin/app
USER 65534:65534
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/app"]
