FROM golang:1.25-alpine AS build
WORKDIR /src
COPY go.mod ./
COPY *.go ./
RUN CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o /llm-guard .

FROM gcr.io/distroless/static:nonroot
COPY --from=build /llm-guard /llm-guard
USER 65532:65532
ENTRYPOINT ["/llm-guard"]
