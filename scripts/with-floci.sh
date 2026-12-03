#!/usr/bin/env bash
# Run a command against a disposable broker on a host with a local Linux Docker engine.
set -euo pipefail

if (( $# == 0 )); then
    echo "Usage: bash scripts/with-floci.sh command [args...]" >&2
    exit 2
fi

dind_image=docker:29.8.1-dind
floci_image=floci/floci-az:0.18.0
artemis_image=apache/artemis:2.57.0
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)

# Floci 0.18.0 can reap orphaned Artemis containers across its resource
# namespaces. Keep the fixture and all sidecars on a disposable Docker engine.
fixture=$(docker create --privileged --label io.sift.fixture=floci \
    --publish 127.0.0.1::4577 \
    --publish 127.0.0.1::5673 \
    --health-cmd 'docker info >/dev/null 2>&1' \
    --health-interval 1s --health-retries 60 \
    "$dind_image" --storage-driver=vfs)

cleanup() {
    local status=$?
    local cleanup_status=0
    if (( status != 0 )); then
        docker exec "$fixture" docker logs floci >&2 || docker logs "$fixture" >&2 || true
    fi
    docker rm --force --volumes "$fixture" >/dev/null || cleanup_status=$?
    if (( cleanup_status != 0 )); then
        echo "Could not remove the disposable Floci fixture: $fixture" >&2
    fi
    if (( status != 0 )); then
        exit "$status"
    fi
    exit "$cleanup_status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

docker start "$fixture" >/dev/null
exec {health_fd}< <(timeout 60 docker events --since "$started" \
    --filter "container=$fixture" --filter 'event=health_status: healthy' --format '{{.Action}}')
health_pid=$!
read -r -t 60 -u "$health_fd" health_status || true
kill "$health_pid" 2>/dev/null || true
wait "$health_pid" 2>/dev/null || true
exec {health_fd}<&-
if [[ ${health_status:-} != 'health_status: healthy' ]]; then
    echo 'The disposable Docker engine did not become healthy.' >&2
    exit 1
fi

timeout 240 docker exec "$fixture" docker pull "$floci_image"
timeout 240 docker exec "$fixture" docker pull "$artemis_image"
timeout 90 docker exec "$fixture" docker run --pull never --detach --name floci \
    --network host --volume /var/run/docker.sock:/var/run/docker.sock \
    --env FLOCI_AZ_DOCKER_ENDPOINT_MODE=published \
    --env FLOCI_AZ_SERVICES_SERVICE_BUS_MOCKED=false \
    --env FLOCI_AZ_SERVICES_SERVICE_BUS_START_ON_BOOT=true \
    --env "FLOCI_AZ_SERVICES_SERVICE_BUS_ARTEMIS_IMAGE=$artemis_image" \
    "$floci_image" >/dev/null

http=$(docker port "$fixture" 4577/tcp)
amqp=$(docker port "$fixture" 5673/tcp)
curl --noproxy '*' --fail --silent --show-error --retry 20 --retry-all-errors --retry-max-time 90 \
    --max-time 5 "http://$http/ready" >/dev/null

export SIFT_TEST_FLOCI_MANAGEMENT_URL="http://$http/devstoreaccount1-servicebus/"
export SIFT_TEST_FLOCI_CONNECTION_STRING="Endpoint=sb://$amqp;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=devkey;UseDevelopmentEmulator=true;ManagementEndpoint=$SIFT_TEST_FLOCI_MANAGEMENT_URL"
"$@"
