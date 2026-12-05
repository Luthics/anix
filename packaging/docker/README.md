# Anix Runtime Container (`packaging/docker`)

Multi-architecture OCI runtime image (`linux/amd64`, `linux/arm64`) packaging the static musl Layer 2 `anix` binaries as non-root UID/GID `10001`.

## Run One-Shot

Replace `vX.Y.Z` with a published release tag (e.g. `v0.0.14`). Set `OPENAI_API_KEY` and `ANIX_MODEL` (as `<provider>/<model>`):

```sh
image=ghcr.io/luthics/anix-runtime:v0.0.14
config=/usr/share/anix/examples/config.toml
agent=/usr/share/anix/examples/bash.agent

printf '%s\n' 'Reply with a short greeting.' | docker run --rm -i \
  -e OPENAI_API_KEY \
  -e ANIX_MODEL=openai-responses/gpt-5.4 \
  "$image" --config "$config" --shell none "$agent"
```

## Run as a Resident Maildir Worker

Mount a persistent volume at `/data` so the Tree WAL, branch references, and Maildir survive container restarts:

```sh
docker run --rm -d --name anix-worker \
  --mount type=volume,src=anix-data,dst=/data \
  -e OPENAI_API_KEY \
  -e ANIX_MODEL=openai-responses/gpt-5.4 \
  "$image" --config "$config" --shell none \
  -c /data/session.ctx.jsonl --inbox /data/inbox --idle-timeout 0 "$agent"

docker exec anix-worker anix send /data/inbox --wait --timeout 60 'Reply with a short greeting.'
docker stop anix-worker
```

Pass your own `.agent` or `--config` bind-mounted readable by UID/GID `10001`. For synchronous RPC (`anix send --wait`), run `anix send` inside the worker container so both processes share the temporary reply Maildir.

## Build & Smoke-Test Locally

Place the matching `anix-<version>-<target>.tar.gz` release archive in `artifacts/`, then build and run the offline Mock Provider smoke test:

```sh
version=v0.0.14
docker buildx build -f packaging/docker/Dockerfile --load \
  --build-arg "ANIX_VERSION=$version" -t anix-runtime:local .
bash packaging/docker/smoke.sh anix-runtime:local
```

> **GHCR note**: Newly published GHCR packages default to private until made public. For private packages, authenticate with `docker login ghcr.io` using a token with `read:packages`.
