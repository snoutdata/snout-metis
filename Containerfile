# snout-metis's image, for a dedicated project that runs its own Metis: one
# member on each of its three servers, run by the host agent (`snoutpod/src/host/hostMetis.ts`). Our
# own members run the same binary as a service of their host, not from this image.
#
#   docker buildx build -f metis/Containerfile --platform linux/arm64 -t snout-metis .
#
# The context is the stack workspace root, for its lockfile.
FROM docker.io/library/rust:1.98.1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --locked --release -p snout-metis \
	&& cp target/release/snout-metis /snout-metis

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /snout-metis /snout-metis
# 1000, as the other servers run: a Cloud pod's user namespace maps container uids 0-1023 only.
USER 1000:1000
WORKDIR /
LABEL com.snoutdata.stack="1" com.snoutdata.component="metis"
ENTRYPOINT ["/snout-metis"]
CMD ["member", "--config", "/etc/metis/member.json"]
