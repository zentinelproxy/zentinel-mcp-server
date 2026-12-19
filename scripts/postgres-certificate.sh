#!/bin/sh
# Write a throwaway certificate authority and a certificate for localhost
# signed by it, for the tests' PostgreSQL: ca.pem, server.pem and server.key in
# the directory given.
set -eu
cd "$1"
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=test CA" \
    -keyout ca.key -out ca.pem 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj "/CN=localhost" \
    -keyout server.key -out server.csr 2>/dev/null
printf 'subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n' > server.ext
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
    -days 30 -extfile server.ext -out server.pem 2>/dev/null
chmod 600 server.key ca.key
