#!/bin/sh
# Generates the throw-away keys and certificates of the SSH / TLS test environment
# (docker-compose.ssh-tls.yml) into docker/secrets/, which is git-ignored.
#
#   scripts/gen-test-secrets.sh          # once, before the first `docker compose ... up`
#   scripts/gen-test-secrets.sh --force  # start over (restart the containers afterwards)
#
# Everything is generated inside an alpine container (OpenSSL 3, OpenSSH), so the result does
# not depend on the tools installed on this Mac. Nothing here is a real credential, and none
# of it may be committed: the directory is in .gitignore.
#
# Layout:
#   ca/ca.crt, ca/ca.key                 test CA that signs every certificate below
#   ca/other-ca.crt                      an unrelated CA ("wrong CA" tests)
#   <service>/server.crt, server.key     postgres, mysql, mongodb, redis; SAN = localhost and
#                                        the compose service name, but NOT 127.0.0.1
#   mongodb/server.pem                   certificate + key in one file (mongod wants that)
#   client/certuser.{crt,key}            client certificate, CN=certuser (mTLS user)
#   client/certuser-enc.key              same key, encrypted PKCS#8, passphrase "keypass"
#   client/certuser.pem, certuser-enc.pem  certificate + key in one file (MongoDB form)
#   ssh/{bastion,internal}/ssh_host_*    host keys of the two SSH servers
#   ssh/client_*                         client keys: ed25519, ed25519 with passphrase
#                                        "sshpass", RSA (PEM) with and without passphrase,
#                                        ECDSA (OpenSSH and PEM)
#   ssh/authorized_keys                  every client public key
#   ssh/known_hosts                      host keys of both servers under the names tests use
#   ssh/config                           sample ~/.ssh/config with test aliases (screenshots)
set -eu

cd "$(dirname "$0")/.."
ROOT=$(pwd)
OUT="$ROOT/docker/secrets"

if [ "${1:-}" = "--force" ]; then
  rm -rf "$OUT"
elif [ -f "$OUT/ca/ca.crt" ]; then
  echo "docker/secrets already exists (use --force to regenerate)"
  exit 0
fi
mkdir -p "$OUT"
chmod 700 "$OUT"

docker run --rm -i -v "$OUT":/out -w /out alpine:3.20 sh -s <<'INNER'
set -eu
apk add --no-cache openssl openssh-keygen >/dev/null

mkdir -p ca postgres mysql mongodb redis client ssh/bastion ssh/internal

# --- CAs -------------------------------------------------------------------------------
ca() {
  openssl req -x509 -newkey rsa:2048 -nodes -keyout "ca/$1.key" -out "ca/$1.crt" -days 3650 \
    -subj "/CN=$2" \
    -addext "basicConstraints=critical,CA:TRUE" \
    -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
}
ca ca "DB Client Test CA"
ca other-ca "Some Other CA"

# --- Server certificates ---------------------------------------------------------------
server() {
  svc=$1
  cat > /tmp/ext <<EOF
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=DNS:localhost,DNS:$svc
EOF
  openssl req -newkey rsa:2048 -nodes -keyout "$svc/server.key" -out /tmp/server.csr \
    -subj "/CN=$svc" 2>/dev/null
  openssl x509 -req -in /tmp/server.csr -CA ca/ca.crt -CAkey ca/ca.key -CAcreateserial \
    -out "$svc/server.crt" -days 825 -extfile /tmp/ext 2>/dev/null
}
for svc in postgres mysql mongodb redis; do server "$svc"; done
cat mongodb/server.crt mongodb/server.key > mongodb/server.pem

# --- Client certificate (mTLS) ---------------------------------------------------------
cat > /tmp/ext <<EOF
basicConstraints=CA:FALSE
keyUsage=critical,digitalSignature,keyEncipherment
extendedKeyUsage=clientAuth
EOF
openssl req -newkey rsa:2048 -nodes -keyout client/certuser.key -out /tmp/client.csr \
  -subj "/CN=certuser" 2>/dev/null
openssl x509 -req -in /tmp/client.csr -CA ca/ca.crt -CAkey ca/ca.key -CAcreateserial \
  -out client/certuser.crt -days 825 -extfile /tmp/ext 2>/dev/null
openssl pkcs8 -topk8 -in client/certuser.key -out client/certuser-enc.key \
  -v2 aes-256-cbc -passout pass:keypass
cat client/certuser.crt client/certuser.key > client/certuser.pem
cat client/certuser.crt client/certuser-enc.key > client/certuser-enc.pem

# --- SSH -------------------------------------------------------------------------------
for host in bastion internal; do
  for t in ed25519 ecdsa rsa; do
    ssh-keygen -q -t "$t" -N "" -C "$host-host" -f "ssh/$host/ssh_host_${t}_key"
  done
done
ssh-keygen -q -t ed25519 -N "" -C test-ed25519 -f ssh/client_ed25519
ssh-keygen -q -t ed25519 -N sshpass -C test-ed25519-pass -f ssh/client_ed25519_pass
ssh-keygen -q -t rsa -b 3072 -m PEM -N "" -C test-rsa -f ssh/client_rsa.pem
ssh-keygen -q -t rsa -b 3072 -m PEM -N sshpass -C test-rsa-pass -f ssh/client_rsa_pass.pem
ssh-keygen -q -t ecdsa -b 256 -N "" -C test-ecdsa -f ssh/client_ecdsa
ssh-keygen -q -t ecdsa -b 384 -m PEM -N "" -C test-ecdsa-pem -f ssh/client_ecdsa.pem
# A key no server uses: the "host key changed" test records it as the server's key.
ssh-keygen -q -t ed25519 -N "" -C impostor -f ssh/impostor_host_ed25519_key
cat ssh/client_ed25519.pub ssh/client_ed25519_pass.pub ssh/client_rsa.pem.pub \
  ssh/client_rsa_pass.pem.pub ssh/client_ecdsa.pub ssh/client_ecdsa.pem.pub > ssh/authorized_keys

key() { cut -d' ' -f1,2 "ssh/$1/ssh_host_ed25519_key.pub"; }
{
  echo "[localhost]:2222 $(key bastion)"
  echo "[localhost]:2223 $(key internal)"
  echo "ssh-internal $(key internal)"
} > ssh/known_hosts

rm -f ca/*.srl
find . -name '*.key' -o -name '*_key' -o -name 'client_*' ! -name '*.pub' | xargs chmod 600
chmod 600 mongodb/server.pem client/*.pem
INNER

KEYS="$OUT/ssh"
cat > "$OUT/ssh/config" <<EOF
# Test aliases for the DB Client SSH tab (DB_CLIENT_SSH_CONFIG=$OUT/ssh/config).
# Generated by scripts/gen-test-secrets.sh; uses only the throw-away test keys.

Host staging-bastion
    HostName localhost
    Port 2222
    User tunnel
    IdentityFile $KEYS/client_ed25519

Host staging-db-gw
    HostName ssh-internal
    User tunnel
    ProxyJump staging-bastion
    IdentityFile $KEYS/client_ed25519

Host analytics-gw
    HostName localhost
    Port 2223
    User tunnel
    IdentityFile $KEYS/client_ed25519_pass

Host legacy-rsa
    HostName localhost
    Port 2223
    User tunnel
    IdentityFile $KEYS/client_rsa.pem

Host *.internal
    User tunnel
EOF

echo "Generated test keys and certificates in docker/secrets/"
