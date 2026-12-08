# syntax=docker/dockerfile:1

FROM golang:1.24-alpine AS builder
WORKDIR /src

COPY go.mod go.sum ./
RUN go mod download

COPY . .
RUN CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/pod-org-host ./cmd/pod-org-host && \
    CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/pod-bridge-mcp ./cmd/pod-bridge-mcp

FROM alpine:3.21
RUN apk add --no-cache ca-certificates wget && \
    addgroup -S podorg && adduser -S -G podorg -h /data podorg && \
    mkdir -p /data && chown -R podorg:podorg /data

COPY --from=builder /out/pod-org-host /usr/local/bin/pod-org-host
COPY --from=builder /out/pod-bridge-mcp /usr/local/bin/pod-bridge-mcp

USER podorg
WORKDIR /data
VOLUME ["/data"]
EXPOSE 8443

HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
  CMD wget -q -O - http://127.0.0.1:8443/healthz || exit 1

ENTRYPOINT ["/usr/local/bin/pod-org-host"]
CMD ["serve", "--data", "/data", "--listen", "0.0.0.0:8443"]
