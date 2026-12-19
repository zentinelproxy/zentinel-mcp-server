#!/bin/sh
# Start the PostgreSQL of a Debian or Ubuntu CI runner with TLS, for the tests.
# Prints the environment they need. Certificates go to the directory given.
#
# Not for a machine you keep: it changes the cluster's settings and password.
set -eu
tls=$1
{
    # Not every runner image has it.
    if ! command -v pg_lsclusters; then
        sudo apt-get update -q
        sudo apt-get install -yq postgresql
    fi
    mkdir -p "$tls"
    "$(dirname "$0")/postgres-certificate.sh" "$tls"
    for f in server.pem server.key; do
        sudo install -o postgres -g postgres -m 600 "$tls/$f" "/var/lib/postgresql/$f"
    done
    sudo systemctl start postgresql
    pg_isready -h localhost -t 30
    for q in \
        "ALTER USER postgres PASSWORD 'test'" \
        "ALTER SYSTEM SET ssl_cert_file = '/var/lib/postgresql/server.pem'" \
        "ALTER SYSTEM SET ssl_key_file = '/var/lib/postgresql/server.key'" \
        "ALTER SYSTEM SET ssl = on" \
        "SELECT pg_reload_conf()"; do
        (cd / && sudo -u postgres psql -v ON_ERROR_STOP=1 -qtc "$q")
    done
} >&2
echo "TEST_POSTGRES_URL=postgres://postgres:test@localhost/postgres"
echo "TEST_POSTGRES_CA=$tls/ca.pem"
