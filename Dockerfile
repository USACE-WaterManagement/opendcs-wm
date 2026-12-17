ARG VERSION="main-nightly"
ARG MARKER="a"

# Intermediate container here to build the appstarter supervisor
# this needs to be build per-platform
FROM rust:1.100-alpine AS appstarter_builder
WORKDIR /usr/src/app
COPY appstarter/ ./
# Cargo.lock is checked in, --locked keeps the image build reproducible.
RUN cargo build --release --locked && cp target/release/appstarter ./appstarter

# Intermediate container here to build district computations
# this only needs to be build once
FROM --platform=$BUILDPLATFORM gradle:8.14-jdk AS algo_builder
COPY algorithms /home/gradle/project
WORKDIR /home/gradle/project
RUN ./gradlew installDist --info

FROM ghcr.io/opendcs/compproc:${VERSION} AS apps
ARG VERSION
ARG MARKER
USER root
RUN apk upgrade --no-cache
USER opendcs
# Add add in the custom algos
COPY --from=algo_builder /home/gradle/project/distribution/build/install/district-algorithms/ /dcs_user_dir/dep/
#HEALTHCHECK --interval=2m --timeout=30s --start-period=60s --retries=3 CMD [ "/appstarter", "--check" ]
COPY --chmod=0555 --from=appstarter_builder /usr/src/app/appstarter /
COPY scripts/logfilter.txt /dcs_user_dir/
ENV IMAGE_MARKER=${MARKER}
ENTRYPOINT ["/appstarter"]

FROM ghcr.io/opendcs/lrgs:${VERSION} AS lrgs
ARG VERSION
ARG MARKER
USER root
RUN apk upgrade --no-cache
USER opendcs
ENV IMAGE_MARKER=${MARKER}
COPY --chmod=0555 scripts/lrgs-cwbi.sh /
COPY --chmod=0750  --chown=opendcs:opendcs data/netlists /lrgs_home/netlist/
CMD ["/lrgs-cwbi.sh"]

FROM ghcr.io/opendcs/migration:${VERSION} AS migration
ARG VERSION
ARG MARKER
USER root
RUN apk add --no-cache util-linux
RUN apk upgrade --no-cache
USER opendcs
ENV IMAGE_MARKER=${MARKER}
COPY --chmod=0555 scripts/cwbi-migrate.sh /
USER opendcs:opendcs
WORKDIR /dcs_user_dir
CMD ["/cwbi-migrate.sh"]

FROM ghcr.io/opendcs/web-api:${VERSION} AS web-api
ARG VERSION
ARG MARKER
COPY --chmod=0555 scripts/web.sh /
HEALTHCHECK  --interval=1m30s --timeout=30s --retries=5 --start-period=30s \
    CMD curl http://localhost:7000/odcsapi/health/live" || exit 1

ENTRYPOINT ["/web.sh"]
