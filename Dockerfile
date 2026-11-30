FROM alpine:3.22 AS pick
ARG TARGETARCH
ARG TARGETVARIANT
COPY dist/ /dist/
RUN case "${TARGETARCH:-amd64}${TARGETVARIANT:+/$TARGETVARIANT}" in \
      amd64) cp /dist/kirolb-linux-x64 /kirolb ;; \
      arm64|arm64/*) cp /dist/kirolb-linux-arm64 /kirolb ;; \
      arm/v7) cp /dist/kirolb-linux-armv7 /kirolb ;; \
      arm/v6) cp /dist/kirolb-linux-armv6 /kirolb ;; \
      *) echo "unsupported target: $TARGETARCH $TARGETVARIANT" >&2; exit 1 ;; \
    esac && chmod 0755 /kirolb

FROM alpine:3.22
RUN apk add --no-cache ca-certificates wget && adduser -D -u 1000 kirolb && mkdir -p /app/data /app/debug_logs && chown -R kirolb /app
WORKDIR /app
COPY --from=pick /kirolb /usr/local/bin/kirolb
USER kirolb
ENV SERVER_HOST=0.0.0.0 SERVER_PORT=8000 KIRO_LB_CONTAINER=1
EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD wget -q -O /dev/null http://127.0.0.1:8000/health || exit 1
ENTRYPOINT ["/usr/local/bin/kirolb"]
