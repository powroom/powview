#!/bin/sh
# Starts the servers of tests/openssh.rs, copies the files the test needs into the folder in the
# first argument, and prints the environment variables the test reads:
#
#   env $(tests/fixtures/ssh/start.sh /tmp/powview-ssh) cargo test --test openssh
#   docker compose -p powview-ssh down --volumes
set -eu

mkdir -p "$1"
folder=$(cd "$1" && pwd)

compose() {
  docker compose --file "$(dirname "$0")/compose.yaml" "$@"
}

compose up --build --wait >&2
compose cp postgres:/tls/ca.crt "$folder/" >&2
compose cp sshd:/keys/client_key "$folder/" >&2

cat <<VARIABLES
POWVIEW_TEST_SSH_ADDR=$(compose port sshd 22)
POWVIEW_TEST_SSH_HOST_KEY=$(compose exec -T sshd ssh-keygen -lf /keys/host_key | cut -d ' ' -f 2)
POWVIEW_TEST_SSH_KEY=$folder/client_key
SSL_CERT_FILE=$folder/ca.crt
VARIABLES
