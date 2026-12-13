# syntax=docker/dockerfile:1

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p relayirc-server \
    && mkdir /data

# No shell or package manager, only what the server links to.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /src/target/release/relayirc-server /usr/bin/
COPY --from=build --chown=nonroot:nonroot /data /data
# The container's own network decides who can connect.
ENV RELAYIRC_BIND=0.0.0.0:6667 \
    RELAYIRC_TLS_BIND=0.0.0.0:6697 \
    RELAYIRC_DB=/data/irc.db
VOLUME /data
EXPOSE 6667 6697
ENTRYPOINT ["/usr/bin/relayirc-server"]
