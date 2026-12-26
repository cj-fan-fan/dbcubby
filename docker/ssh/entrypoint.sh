#!/bin/sh
# $HOST_KEYS: directory with this server's host keys; /secrets/ssh/authorized_keys: client keys.
set -e
mkdir -p /etc/ssh/keys
for t in ed25519 ecdsa rsa; do
  install -m 600 "$HOST_KEYS/ssh_host_${t}_key" "/etc/ssh/keys/ssh_host_${t}_key"
done
install -d -o tunnel -g tunnel -m 700 /home/tunnel/.ssh
install -o tunnel -g tunnel -m 600 /secrets/ssh/authorized_keys /home/tunnel/.ssh/authorized_keys
exec /usr/sbin/sshd -D -e
