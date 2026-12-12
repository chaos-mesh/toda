FROM golang:1.27.2-bookworm AS build

WORKDIR /src
COPY example.go .
RUN --mount=type=cache,target=/root/.cache/go-build CGO_ENABLED=0 go build -o /workload example.go

FROM chaos-mesh/toda
COPY --from=build /workload /workload
CMD ["/workload"]
