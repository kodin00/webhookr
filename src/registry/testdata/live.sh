#!/usr/bin/env bash
# Run `registry::live` in a throwaway "server": a privileged container with its
# own Docker, sudo and ufw, plus Pebble as the certificate authority.
#
#   live.sh            build, then run as each kind of service user
#   live.sh clean      remove everything this created
#
# Uses only containers, volumes and images named whr-reg-*.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../../.." && pwd)"
# `new` was added to the docker group after its process started, as in setup.
users="${WHR_LIVE_USERS:-new grouped root}"

if [ "${1:-}" = clean ]; then
  for user in new grouped root; do
    docker rm -f "whr-reg-vps-$user" >/dev/null 2>&1 || true
    docker volume rm -f "whr-reg-docker-$user" >/dev/null
  done
  docker volume rm -f whr-reg-target whr-reg-cargo >/dev/null
  docker image rm -f whr-reg-vps:latest >/dev/null 2>&1 || true
  exit 0
fi

docker build -q -t whr-reg-vps:latest - >/dev/null <<'DOCKERFILE'
FROM rust:1.97-bookworm
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl iptables ufw sudo python3 \
 && curl -fsSL https://download.docker.com/linux/debian/gpg -o /etc/apt/keyrings/docker.asc \
 && echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/debian bookworm stable" > /etc/apt/sources.list.d/docker.list \
 && apt-get update \
 && apt-get install -y --no-install-recommends docker-ce docker-ce-cli containerd.io docker-compose-plugin docker-buildx-plugin \
 && useradd -m -G docker new && useradd -m -G docker grouped \
 && printf 'new ALL=(ALL) NOPASSWD:ALL\ngrouped ALL=(ALL) NOPASSWD:ALL\n' > /etc/sudoers.d/lab
DOCKERFILE

docker run --rm -v whr-reg-target:/target -v whr-reg-cargo:/usr/local/cargo/registry \
  -v "$repo:/src:ro" -w /src -e CARGO_TARGET_DIR=/target whr-reg-vps:latest bash -euo pipefail -c '
    cargo test --no-run 2>&1 | grep -E "^error|-->|Executable" | tee /tmp/built
    cp "$(sed -n "s/.*(\(.*\))/\1/p" /tmp/built)" /target/live'

# One "server" per user, so they can run side by side.
server() {
  user="$1" vps="whr-reg-vps-$1"
  run() { docker exec "$vps" bash -euo pipefail -c "$1"; }
  docker rm -f "$vps" >/dev/null 2>&1 || true
  docker run -d --name "$vps" --privileged -v "whr-reg-docker-$user:/var/lib/docker" \
    -v whr-reg-target:/target:ro -v "$repo:/src:ro" whr-reg-vps:latest \
    sh -c 'umount /etc/hosts; printf "127.0.0.1 localhost $(hostname)\n" > /etc/hosts
           exec dockerd >/var/log/dockerd.log 2>&1' >/dev/null
  run 'for i in $(seq 60); do docker info >/dev/null 2>&1 && exit 0; sleep 0.5; done
       tail /var/log/dockerd.log; exit 1'
  # Pebble makes a new root certificate on every start.
  run 'docker rm -f pebble dns webhookr-registry whr-reg-app >/dev/null 2>&1 || true
    docker run -d --name dns --network host ghcr.io/letsencrypt/pebble-challtestsrv:latest \
      -defaultIPv6 "" -defaultIPv4 127.0.0.1 >/dev/null
    docker run -d --name pebble --network host -e PEBBLE_VA_NOSLEEP=1 ghcr.io/letsencrypt/pebble:latest \
      -config test/config/pebble-config.json -dnsserver 127.0.0.1:8053 >/dev/null
    mkdir -p /lab
    for i in $(seq 60); do
      curl -fsk https://127.0.0.1:15000/roots/0 -o /lab/pebble-root.pem && break; sleep 0.5
    done
    for name in registry.whr.test:5443 images.whr.test:5444; do
      mkdir -p "/etc/docker/certs.d/$name"
      cp /lab/pebble-root.pem "/etc/docker/certs.d/$name/ca.crt"
    done
    ufw --force enable >/dev/null' 2>/dev/null
  docker exec -d "$vps" python3 /src/src/registry/testdata/mock_cloudflare.py 18080
  run "install -d -o $user /tmp/live
       drop=--init-groups; [ $user != new ] || drop=--clear-groups
       setpriv --reuid=$user --regid=$user \$drop env HOME=\$(eval echo ~$user) \\
         WHR_LIVE_ROOT=/tmp/live /target/live --ignored --nocapture registry::live"
}

failed=0 jobs=""
for user in $users; do
  server "$user" > "${TMPDIR:-/tmp}/whr-reg-$user.log" 2>&1 &
  jobs="$jobs $!:$user"
done
for job in $jobs; do
  if wait "${job%%:*}"; then
    echo "${job#*:}: passed"
  else
    failed=1
    echo "${job#*:}: FAILED"
    tail -n 40 "${TMPDIR:-/tmp}/whr-reg-${job#*:}.log"
  fi
done
exit "$failed"
