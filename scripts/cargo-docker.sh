#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

DOCKER_ARGS=(
  --rm
  --network host
  -v "${REPO_ROOT}:/workspace"
  -v "grid-cargo-registry:/usr/local/cargo/registry"
  -v "grid-cargo-git:/usr/local/cargo/git"
  -v "grid-target:/workspace/target"
  -w /workspace
)

if [ -n "${GRID_TEST_DATABASE_URL:-}" ]; then
  DOCKER_ARGS+=(-e "GRID_TEST_DATABASE_URL=${GRID_TEST_DATABASE_URL}")
fi

if [ -n "${GRID_DATABASE_URL:-}" ]; then
  DOCKER_ARGS+=(-e "GRID_DATABASE_URL=${GRID_DATABASE_URL}")
fi

exec docker run "${DOCKER_ARGS[@]}" rust:bookworm cargo "$@"
