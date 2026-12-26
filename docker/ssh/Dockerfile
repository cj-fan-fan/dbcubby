# Throw-away SSH server for the tunnel tests (docker-compose.ssh-tls.yml).
# User `tunnel`, password `tunnelpw`, plus the public keys from docker/secrets/ssh.
FROM alpine:3.20
RUN apk add --no-cache openssh-server \
 && adduser -D -s /bin/sh tunnel \
 && echo 'tunnel:tunnelpw' | chpasswd
COPY sshd_config /etc/ssh/sshd_config
COPY entrypoint.sh /entrypoint.sh
EXPOSE 22
ENTRYPOINT ["sh", "/entrypoint.sh"]
